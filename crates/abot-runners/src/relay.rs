//! Count the model requests of a host that has no limit of its own.
//! The host gets a loopback address and a token for one run. Only this relay
//! knows the gateway and its key.
use abot_core::{Error as Refusal, Result};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{Builder, Scope, scope, sleep};
use std::time::Duration;

const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
// Every wait on a socket ends this often to see whether the run is over.
const TICK: Duration = Duration::from_millis(50);
// A connection attempt cannot be interrupted, so this can delay the end of a run.
const CONNECT: Duration = Duration::from_secs(2);

pub(super) struct Relay<'a> {
    listener: TcpListener,
    address: SocketAddr,
    token: String,
    gateway: SocketAddr,
    key: &'a str,
    limit: u32,
    requests: AtomicU32,
    stop: AtomicBool,
}

struct Stop<'a>(&'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl<'a> Relay<'a> {
    pub(super) fn start(gateway: SocketAddr, key: &'a str, limit: u32) -> Result<Self> {
        Self::listen((Ipv4Addr::LOCALHOST, 0).into(), gateway, key, limit)
    }

    fn listen(address: SocketAddr, gateway: SocketAddr, key: &'a str, limit: u32) -> Result<Self> {
        let open = || -> std::io::Result<_> {
            let listener = TcpListener::bind(address)?;
            listener.set_nonblocking(true)?;
            // Any local process can connect, so the token must not be guessable.
            let mut random = [0; 32];
            File::open("/dev/urandom")?.read_exact(&mut random)?;
            Ok((listener.local_addr()?, listener, random))
        };
        // The default conversion would blame the state directory.
        let (address, listener, random) = open().map_err(|_| Refusal::RelayUnavailable)?;
        Ok(Self {
            address,
            listener,
            token: random.iter().map(|byte| format!("{byte:02x}")).collect(),
            gateway,
            key,
            limit,
            requests: AtomicU32::new(0),
            stop: AtomicBool::new(false),
        })
    }

    pub(super) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn exceeded(&self) -> bool {
        self.requests.load(Ordering::SeqCst) > self.limit
    }

    /// Serve until `run` returns.
    pub(super) fn serve<T>(&self, run: impl FnOnce() -> Result<T>) -> Result<T> {
        scope(|scope| {
            let _stop = Stop(&self.stop);
            Builder::new()
                .spawn_scoped(scope, || self.accept(scope))
                .map_err(|_| Refusal::RelayUnavailable)?;
            run()
        })
    }

    fn accept<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        while !self.stop.load(Ordering::SeqCst) {
            match self.listener.accept() {
                // A failure closes the connection, which the host reports.
                Ok((mut client, _)) => {
                    let _ = Builder::new().spawn_scoped(scope, move || self.handle(&mut client));
                }
                Err(_) => sleep(Duration::from_millis(5)),
            }
        }
    }

    fn handle(&self, client: &mut TcpStream) -> std::io::Result<()> {
        prepare(client)?;
        let (head, mut body) = self.head(client, Vec::new())?;
        let request = match self.check(&head) {
            Ok(request) => request,
            Err(status) => return self.refuse(client, status),
        };
        let mut chunk = [0; 8192];
        while body.len() < request.length {
            match self.read(client, &mut chunk)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                n => body.extend_from_slice(&chunk[..n]),
            }
        }
        if body.len() > request.length {
            return self.refuse(client, "400 Bad Request");
        }
        // Count before the gateway is contacted, so that it never gets more.
        if self.requests.fetch_add(1, Ordering::SeqCst) >= self.limit {
            return self.refuse(client, "429 Too Many Requests");
        }
        let Ok((mut gateway, head, rest)) = self.forward(&request.headers, &body) else {
            return self.refuse(client, "502 Bad Gateway");
        };
        self.write(client, head.as_bytes())?;
        self.write(client, &rest)?;
        loop {
            match self.read(&mut gateway, &mut chunk)? {
                0 => return Ok(()),
                n => self.write(client, &chunk[..n])?,
            }
        }
    }

    fn check(&self, head: &str) -> std::result::Result<Request, &'static str> {
        let (line, headers) = parse(head).ok_or("400 Bad Request")?;
        let values = |name: &str| {
            headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| *value)
                .collect::<Vec<_>>()
        };
        if values("authorization") != [format!("Bearer {}", self.token)] {
            return Err("401 Unauthorized");
        }
        if line != "POST /v1/responses HTTP/1.1" {
            return Err("404 Not Found");
        }
        let lengths = values("content-length");
        let [length] = lengths.as_slice() else {
            return Err("411 Length Required");
        };
        if !values("transfer-encoding").is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
            return Err("400 Bad Request");
        }
        let length = length
            .parse()
            .ok()
            .filter(|length| *length <= MAX_BODY)
            .ok_or("413 Content Too Large")?;
        // The other headers describe the host and its session, not the request.
        let headers = headers
            .iter()
            .filter(|(key, _)| {
                [
                    "accept",
                    "accept-encoding",
                    "content-encoding",
                    "content-type",
                ]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
            })
            .map(|(key, value)| format!("{key}: {value}\r\n"))
            .collect();
        Ok(Request { headers, length })
    }

    /// Send one request and return the response head, ready for the host.
    fn forward(&self, headers: &str, body: &[u8]) -> std::io::Result<(TcpStream, String, Vec<u8>)> {
        let mut gateway = TcpStream::connect_timeout(&self.gateway, CONNECT)?;
        prepare(&gateway)?;
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.gateway,
            self.key,
            body.len()
        );
        self.write(&mut gateway, head.as_bytes())?;
        self.write(&mut gateway, body)?;
        let (mut head, mut rest) = self.head(&mut gateway, Vec::new())?;
        // Interim responses can come before the final one. 101 is not one of them.
        while matches!(status(&head), Some(100 | 102..=199)) {
            (head, rest) = self.head(&mut gateway, rest)?;
        }
        let (line, headers) = parse(&head).ok_or(ErrorKind::InvalidData)?;
        // The host could follow a redirect to an address nobody checked.
        if !status(line).is_some_and(|code| matches!(code, 200..=299 | 400..=599)) {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut head = format!("{line}\r\n");
        for (key, value) in headers {
            if !["connection", "keep-alive"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
            {
                head.push_str(&format!("{key}: {value}\r\n"));
            }
        }
        head.push_str("Connection: close\r\n\r\n");
        Ok((gateway, head, rest))
    }

    /// Read up to the end of the headers, starting with `bytes`. Return what
    /// follows them too.
    fn head(
        &self,
        stream: &mut TcpStream,
        mut bytes: Vec<u8>,
    ) -> std::io::Result<(String, Vec<u8>)> {
        let mut chunk = [0; 8192];
        let mut from = 0;
        loop {
            let end = bytes[from..].windows(4).position(|w| w == b"\r\n\r\n");
            from = end.map_or(bytes.len().saturating_sub(3), |end| from + end);
            // `from` is now the length of the head, or the least it can still be.
            if from > MAX_HEAD {
                return Err(ErrorKind::InvalidData.into());
            }
            if end.is_some() {
                let rest = bytes.split_off(from + 4);
                bytes.truncate(from);
                let head = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
                return Ok((head, rest));
            }
            match self.read(stream, &mut chunk)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                n => bytes.extend_from_slice(&chunk[..n]),
            }
        }
    }

    fn refuse(&self, client: &mut TcpStream, status: &str) -> std::io::Result<()> {
        let response =
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        self.write(client, response.as_bytes())
    }

    fn read(&self, stream: &mut TcpStream, chunk: &mut [u8]) -> std::io::Result<usize> {
        self.retry(|| stream.read(chunk))
    }

    fn write(&self, stream: &mut TcpStream, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            match self.retry(|| stream.write(bytes))? {
                0 => return Err(ErrorKind::WriteZero.into()),
                n => bytes = &bytes[n..],
            }
        }
        Ok(())
    }

    fn retry(&self, mut step: impl FnMut() -> std::io::Result<usize>) -> std::io::Result<usize> {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(Error::other("the run is over"));
            }
            match step() {
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
        }
    }
}

struct Request {
    headers: String,
    length: usize,
}

fn prepare(stream: &TcpStream) -> std::io::Result<()> {
    // On macOS an accepted socket inherits the mode of the listener.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TICK))?;
    stream.set_write_timeout(Some(TICK))
}

fn status(head: &str) -> Option<u16> {
    head.strip_prefix("HTTP/1.1 ")
        .or_else(|| head.strip_prefix("HTTP/1.0 "))?
        .get(..3)?
        .parse()
        .ok()
}

/// Split a head into its first line and headers. Refuse anything that another
/// server could read differently.
fn parse(head: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let headers = lines
        .map(|line| {
            let (key, value) = line.split_once(':')?;
            let name = !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic());
            name.then_some((key, value.trim()))
        })
        .collect::<Option<Vec<_>>>()?;
    (!head.replace("\r\n", "").contains(['\r', '\n', '\0'])).then_some((first, headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const OK: &str = "HTTP/1.1 200 OK\r\nX-Test: kept\r\nkeep-alive: timeout=5\r\nConnection: keep-alive\r\nContent-Length: 5\r\n\r\nhello";

    // Answer each connection with the next reply and return what was received.
    fn gateway(replies: Vec<String>) -> (SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 4096];
                while !bytes.ends_with(b"END") {
                    let n = stream.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                }
                seen.push(String::from_utf8(bytes).unwrap());
                stream.write_all(reply.as_bytes()).unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err(), "unexpected request");
            seen
        });
        (address, thread)
    }

    fn post(relay: &Relay<'_>, head: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(relay.address()).unwrap();
        let head = head.replace("TOKEN", relay.token());
        let request = format!("{head}\r\n\r\n{body}");
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    const HEAD: &str = "POST /v1/responses HTTP/1.1\r\nhost: relay\r\nauthorization: Bearer TOKEN\r\ncontent-type: application/json\r\nx-codex-window-id: 1\r\nsession-id: 2\r\ncontent-length: 7";

    #[test]
    fn forwards_exactly_the_limit_with_the_key_and_without_host_headers() {
        let (address, thread) = gateway(vec![OK.into(), OK.into()]);
        let relay = Relay::start(address, "REAL_KEY", 2).unwrap();
        relay
            .serve(|| {
                for _ in 0..2 {
                    let reply = post(&relay, HEAD, "bodyEND");
                    assert_eq!(
                        reply,
                        "HTTP/1.1 200 OK\r\nX-Test: kept\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                    );
                    assert!(!relay.exceeded());
                }
                assert!(post(&relay, HEAD, "bodyEND").starts_with("HTTP/1.1 429 "));
                assert!(relay.exceeded());
                Ok(())
            })
            .unwrap();
        for request in thread.join().unwrap() {
            assert_eq!(
                request,
                format!(
                    "POST /v1/responses HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer REAL_KEY\r\ncontent-type: application/json\r\nContent-Length: 7\r\nConnection: close\r\n\r\nbodyEND"
                )
            );
        }
    }

    #[test]
    fn refuses_other_requests_without_counting_or_forwarding() {
        let (address, thread) = gateway(vec![]);
        let relay = Relay::start(address, "REAL_KEY", 1).unwrap();
        let other = Relay::start(address, "REAL_KEY", 1).unwrap();
        assert_eq!(relay.token().len(), 64);
        assert_ne!(relay.token(), other.token());
        relay
            .serve(|| {
                for (from, to, status) in [
                    ("TOKEN", "REAL_KEY", "401"),
                    ("TOKEN", other.token(), "401"),
                    ("authorization: Bearer TOKEN\r\n", "", "401"),
                    ("host: relay", "authorization: Bearer TOKEN", "401"),
                    ("POST", "GET", "404"),
                    ("/v1/responses", "/v1/responses/compact", "404"),
                    ("/v1/responses", "http://203.0.113.1/v1/responses", "404"),
                    ("\r\ncontent-length: 7", "", "411"),
                    ("host: relay", "content-length: 7", "411"),
                    ("host: relay", "transfer-encoding: chunked", "400"),
                    ("length: 7", "length: +7", "400"),
                    ("length: 7", "length: 6", "400"),
                    ("length: 7", "length: 16777217", "413"),
                    ("host: relay", "host : relay", "400"),
                    ("host: relay", "host: a\nauthorization: b", "400"),
                ] {
                    assert!(HEAD.contains(from));
                    let reply = post(&relay, &HEAD.replacen(from, to, 1), "bodyEND");
                    assert!(
                        reply.starts_with(&format!("HTTP/1.1 {status} ")),
                        "{from} {to}: {reply}"
                    );
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(relay.requests.load(Ordering::SeqCst), 0);
        thread.join().unwrap();
    }

    #[test]
    fn refuses_redirects_and_unreadable_replies() {
        let replies = [
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://203.0.113.1/\r\n\r\n",
            "HTTP/1.1 101 Switching Protocols\r\n\r\n",
            "SSH-2.0-test\r\n\r\n",
            "HTTP/1.1 200 OK\r\n",
        ];
        let (address, thread) = gateway(replies.map(str::to_owned).to_vec());
        let relay = Relay::start(address, "REAL_KEY", 9).unwrap();
        relay
            .serve(|| {
                for _ in replies {
                    assert_eq!(
                        post(&relay, HEAD, "bodyEND"),
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
                Ok(())
            })
            .unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn skips_interim_replies_in_one_or_several_writes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            for pause in [0, 30] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut chunk = [0; 4096];
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"END") {
                    let n = stream.read(&mut chunk).unwrap();
                    bytes.extend_from_slice(&chunk[..n]);
                }
                let interim =
                    "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\n";
                let reply = format!("{interim}{OK}");
                if pause == 0 {
                    stream.write_all(reply.as_bytes()).unwrap();
                    continue;
                }
                for part in reply.as_bytes().chunks(40) {
                    stream.write_all(part).unwrap();
                    sleep(Duration::from_millis(pause));
                }
            }
        });
        let relay = Relay::start(address, "REAL_KEY", 2).unwrap();
        relay
            .serve(|| {
                for _ in 0..2 {
                    assert_eq!(
                        post(&relay, HEAD, "bodyEND"),
                        "HTTP/1.1 200 OK\r\nX-Test: kept\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                    );
                }
                Ok(())
            })
            .unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn the_head_limit_does_not_depend_on_how_the_reply_is_split() {
        for (size, status) in [(MAX_HEAD, "200"), (MAX_HEAD + 1, "502")] {
            let start = "HTTP/1.1 200 OK\r\nX-Long: ";
            let head = format!("{start}{}", "x".repeat(size - start.len()));
            let reply = format!("{head}\r\n\r\n");
            // Split before, inside and after the blank line that ends the head.
            for split in [size - 1, size, size + 1, size + 3, size + 4] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let relay = Relay::start(listener.local_addr().unwrap(), "REAL_KEY", 1).unwrap();
                let (first, last) = reply.as_bytes().split_at(split);
                let answer = relay
                    .serve(|| {
                        Ok(scope(|scope| {
                            scope.spawn(|| {
                                let (mut stream, _) = listener.accept().unwrap();
                                let mut bytes = Vec::new();
                                let mut chunk = [0; 4096];
                                while !bytes.ends_with(b"END") {
                                    let n = stream.read(&mut chunk).unwrap();
                                    bytes.extend_from_slice(&chunk[..n]);
                                }
                                // The relay may already have refused the first part.
                                let _ = stream.write_all(first);
                                sleep(Duration::from_millis(30));
                                let _ = stream.write_all(last);
                            });
                            post(&relay, HEAD, "bodyEND")
                        }))
                    })
                    .unwrap();
                assert!(
                    answer.starts_with(&format!("HTTP/1.1 {status} ")),
                    "{size} {split}"
                );
            }
        }
    }

    #[test]
    fn a_denied_port_is_not_a_state_error() {
        let gateway = "127.0.0.1:1".parse().unwrap();
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = occupied.local_addr().unwrap();
        let refused = Relay::listen(address, gateway, "REAL_KEY", 1).err();
        assert!(matches!(refused, Some(Refusal::RelayUnavailable)));
    }

    #[test]
    fn ends_with_the_run_even_if_the_gateway_neither_reads_nor_answers() {
        // The system accepts connections for this listener, but nothing reads them.
        let gateway = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = Relay::start(gateway.local_addr().unwrap(), "REAL_KEY", 3).unwrap();
        let big = "x".repeat(MAX_BODY);
        let big_head = HEAD
            .replace("length: 7", &format!("length: {MAX_BODY}"))
            .replace("TOKEN", relay.token());
        let head = HEAD.replace("TOKEN", relay.token());
        let (mut clients, mut ended) = (Vec::new(), Instant::now());
        relay
            .serve(|| {
                for (head, body) in [(&big_head, big.as_str()), (&head, "bodyEND"), (&head, "")] {
                    let mut client = TcpStream::connect(relay.address()).unwrap();
                    write!(client, "{head}\r\n\r\n{body}").unwrap();
                    clients.push(client);
                }
                let start = Instant::now();
                // A stalled request does not hold up the next one.
                while relay.requests.load(Ordering::SeqCst) < 2 {
                    assert!(start.elapsed() < Duration::from_secs(5));
                    sleep(Duration::from_millis(5));
                }
                ended = Instant::now();
                Ok(())
            })
            .unwrap();
        assert!(ended.elapsed() < Duration::from_secs(1));
    }
}
