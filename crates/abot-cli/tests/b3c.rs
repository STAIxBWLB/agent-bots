//! Chat credential and address policy. Every address and key here is synthetic.
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const KEY: &str = "synthetic-KEY_MARKER-value";
const SPEC: &str = r#"
schema = 1
id = "brief"
name = "Synthetic brief"
enabled = true
mode = "report"
task = "Summarize"
[run]
runner = "chat"
kind = "batch"
pii = false
[skills]
use = ["synthetic"]
[access]
read_paths = ["inputs"]
write_paths = ["out"]
[limits]
max_turns = 1
timeout_sec = 5
max_runs_per_day = 50
cooldown_sec = 0
pause_after_failures = 50
"#;

struct Fixture {
    root: TempDir,
    // Holds the suite and key, so a sweep of the whole workspace is meaningful.
    private: TempDir,
    stub: TcpListener,
    other: TcpListener,
}

fn listener() -> TcpListener {
    let stub = TcpListener::bind("127.0.0.1:0").unwrap();
    stub.set_nonblocking(true).unwrap();
    stub
}

fn no_connection(stub: &TcpListener) {
    assert_eq!(stub.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

fn wait(mut child: Child) -> Output {
    // Drain both pipes during the bounded wait, including long MCP histories.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            pipe.read_to_end(&mut data).unwrap();
            data
        })
    }
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("abot did not finish");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Output {
        status: child.wait().unwrap(),
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

impl Fixture {
    fn new() -> Self {
        let f = Self {
            root: tempfile::tempdir().unwrap(),
            private: tempfile::tempdir().unwrap(),
            stub: listener(),
            other: listener(),
        };
        for dir in [".abot/bots", "inputs", "bin"] {
            fs::create_dir_all(f.root.path().join(dir)).unwrap();
        }
        fs::create_dir_all(f.private.path().join("suite/abot")).unwrap();
        f.write("inputs/item.txt", "first");
        f.write("SKILL.md", "Synthetic skill");
        f.write(
            "bin/askill",
            "#!/bin/sh\necho called >> resolver-calls\nprintf '{\"skillMd\":\"%s/SKILL.md\"}' \"$PWD\"\n",
        );
        fs::set_permissions(
            f.root.path().join("bin/askill"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        f.key(KEY.as_bytes(), 0o600);
        f.profile(&f.address(), Some(&f.key_path()));
        f.declare(false);
        f
    }

    fn write(&self, file: &str, contents: &str) {
        fs::write(self.root.path().join(file), contents).unwrap();
    }

    fn address(&self) -> String {
        self.stub.local_addr().unwrap().to_string()
    }

    fn key_path(&self) -> PathBuf {
        self.private.path().join("KEY_PATH_MARKER")
    }

    fn key(&self, contents: &[u8], mode: u32) {
        let path = self.key_path();
        let _ = fs::remove_file(&path);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn profile(&self, address: &str, key: Option<&Path>) {
        self.profile_on_prem(address, key, true);
    }

    fn profile_on_prem(&self, address: &str, key: Option<&Path>, on_prem: bool) {
        let key = key.map_or(String::new(), |key| {
            format!("key_file = '{}'", key.display())
        });
        fs::write(
            self.private.path().join("suite/abot/config.toml"),
            format!(
                "[profiles.batch]\naddress = '{address}'\nmodel = 'synthetic'\non_prem = {on_prem}\n{key}\n"
            ),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let proxy = format!("http://{}", self.other.local_addr().unwrap());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_abot"));
        cmd.current_dir(self.root.path())
            .env_clear()
            .env("PATH", self.root.path().join("bin"))
            .env("ASUITE_HOME", self.private.path().join("suite"))
            .env("http_proxy", &proxy)
            .env("ALL_PROXY", &proxy)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn declare(&self, pii: bool) {
        self.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("pii = false", &format!("pii = {pii}")),
        );
        let validate = self.command(&["validate", "brief"]).spawn().unwrap();
        let checked = self.finish(validate, 0);
        let fingerprint = checked["fingerprint"].as_str().unwrap();
        let enable = self
            .command(&["enable", "brief", "--confirm", fingerprint])
            .spawn()
            .unwrap();
        self.finish(enable, 0);
    }

    fn start(&self) -> Child {
        self.command(&["run", "brief"]).spawn().unwrap()
    }

    // Also checks that neither stream contains the key or its path.
    fn finish(&self, child: Child, code: i32) -> Value {
        let out = wait(child);
        self.clean(&out.stdout);
        self.clean(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn clean(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        for secret in ["KEY_MARKER", "KEY_PATH_MARKER"] {
            assert!(!text.contains(secret), "leaked {secret}");
        }
        assert!(!text.contains(self.private.path().to_str().unwrap()));
    }

    // Sweeps every workspace file (receipts, state, artifacts) and MCP reply.
    fn sweep(&self) {
        let mut dirs = vec![self.root.path().to_owned()];
        let mut files = 0;
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                self.clean(path.to_str().unwrap().as_bytes());
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    self.clean(&fs::read(path).unwrap());
                    files += 1;
                }
            }
        }
        assert!(files > 4);
        let runs = self.mcp("abot_runs", json!({}));
        let rows = runs["runs"].as_array().unwrap();
        assert!(!rows.is_empty());
        self.mcp("abot_logs", json!({"run_id":rows[0]["run_id"]}));
        self.mcp("abot_list", json!({}));
        self.mcp("abot_show", json!({"id":"brief"}));
    }

    fn mcp(&self, name: &str, arguments: Value) -> Value {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
        let mut child = self
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let reply = self.finish(child, 0);
        assert!(reply["result"]["isError"].is_null(), "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    fn accept(&self, child: &mut Child) -> (TcpStream, String) {
        let start = Instant::now();
        let stream = loop {
            match self.stub.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(child.try_wait().unwrap().is_none(), "exited before POST");
                    assert!(start.elapsed() < Duration::from_secs(8));
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut headers).unwrap() > 0);
        }
        let len = headers
            .to_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        self.clean(&body);
        (stream, headers)
    }

    // One request, one reply, then no further connection to either stub.
    fn exchange(&self, status: &str, body: &str, code: i32) -> (Value, String) {
        let mut child = self.start();
        let (mut stream, headers) = self.accept(&mut child);
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        drop(stream);
        let receipt = self.finish(child, code);
        no_connection(&self.stub);
        no_connection(&self.other);
        self.sweep();
        (receipt, headers)
    }

    // A refusal that must happen before any connection.
    fn refused(&self, reason: &str) {
        let receipt = self.finish(self.start(), 1);
        assert_eq!(receipt["reason"], reason, "{receipt}");
        no_connection(&self.stub);
        no_connection(&self.other);
        self.sweep();
    }

    fn resolver_calls(&self) -> usize {
        fs::read_to_string(self.root.path().join("resolver-calls"))
            .map_or(0, |calls| calls.lines().count())
    }

    fn checkpoint(&self) -> Value {
        let state = fs::read(self.root.path().join(".abot/state/brief.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["checkpoint"].clone()
    }
}

fn answer(text: &str) -> String {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
        .to_string()
}

fn authorization(headers: &str) -> Vec<&str> {
    headers
        .lines()
        .filter(|line| line.to_lowercase().starts_with("authorization:"))
        .map(|line| line.split_once(": ").unwrap().1)
        .collect()
}

#[test]
fn sends_the_key_once_and_keeps_it_private() {
    let f = Fixture::new();
    f.key(format!("\n {KEY}\r\n").as_bytes(), 0o600);
    let (receipt, headers) = f.exchange("200 OK", &answer("first"), 0);
    assert_eq!(receipt["status"], "success");
    assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert_eq!(authorization(&headers), [format!("Bearer {KEY}")]);
    assert_eq!(
        fs::read_to_string(f.root.path().join("out/brief.md")).unwrap(),
        "first"
    );

    // Loopback works without a key, as before.
    f.profile(&f.address(), None);
    f.write("inputs/item.txt", "second");
    let (_, headers) = f.exchange("200 OK", &answer("second"), 0);
    assert!(authorization(&headers).is_empty());

    // Both ends of the length limit, and a read-only mode.
    f.profile(&f.address(), Some(&f.key_path()));
    for len in [1, 4096] {
        f.key("~".repeat(len).as_bytes(), 0o400);
        f.write("inputs/item.txt", &format!("length {len}"));
        let (_, headers) = f.exchange("200 OK", &answer("third"), 0);
        assert_eq!(
            authorization(&headers),
            [format!("Bearer {}", "~".repeat(len))]
        );
    }
}

#[test]
fn failed_replies_do_not_retry_redirect_or_advance() {
    let f = Fixture::new();
    f.exchange("200 OK", &answer("first"), 0);
    let checkpoint = f.checkpoint();
    assert!(checkpoint.is_string());
    f.write("inputs/item.txt", "second");
    let echo = answer(&format!("echo {KEY}"));
    let redirect = format!(
        "302 Found\r\nLocation: http://{}/v1/chat/completions",
        f.other.local_addr().unwrap()
    );
    for (status, body, reason) in [
        ("401 Unauthorized", echo.as_str(), "chat_failed"),
        (redirect.as_str(), "", "chat_failed"),
        ("200 OK", echo.as_str(), "invalid_output"),
    ] {
        let (receipt, headers) = f.exchange(status, body, 1);
        assert_eq!(receipt["reason"], reason, "{status}");
        assert_eq!(authorization(&headers), [format!("Bearer {KEY}")]);
        assert_eq!(f.checkpoint(), checkpoint);
        assert_eq!(
            fs::read_to_string(f.root.path().join("out/brief.md")).unwrap(),
            "first"
        );
    }
}

#[test]
fn unsafe_key_files_are_refused_before_any_connection() {
    let f = Fixture::new();
    let path = f.key_path();
    let refused = || {
        let before = f.resolver_calls();
        f.refused("credential_unavailable");
        assert_eq!(f.resolver_calls(), before + 1);
    };
    for mode in [0o640, 0o620, 0o610, 0o604, 0o602, 0o601] {
        f.key(KEY.as_bytes(), mode);
        refused();
    }
    for contents in [
        b"".to_vec(),
        b" \r\n\t".to_vec(),
        vec![b'~'; 4097],
        vec![b' '; 2 * 1024 * 1024],
        b"KEY_MARKER two".to_vec(),
        b"KEY_MARKER\nInjected: x".to_vec(),
        b"KEY_MARKER\x7f".to_vec(),
        b"KEY_MARKER\0".to_vec(),
        "KEY_MARKER-\u{d0a4}".as_bytes().to_vec(),
        b"KEY_MARKER\xff".to_vec(),
    ] {
        f.key(&contents, 0o600);
        refused();
    }

    // Links are refused even when the target is a safe key file.
    f.key(KEY.as_bytes(), 0o600);
    let target = f.private.path().join("target");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    refused();
    fs::remove_file(&path).unwrap();
    refused(); // Missing.
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    refused();
    fs::remove_dir(&path).unwrap();
    // Nothing ever writes to this FIFO, so a blocking open would hang.
    assert!(
        Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    refused();

    // A relative path that would resolve from the workspace.
    f.write("relative-key", "synthetic");
    fs::set_permissions(
        f.root.path().join("relative-key"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    f.profile(&f.address(), Some(Path::new("relative-key")));
    refused();
}

#[test]
fn addresses_are_refused_before_resolution_or_connection() {
    let f = Fixture::new();
    let port = f.stub.local_addr().unwrap().port();
    // The unspecified address would reach the stub if it were dialed.
    for address in [
        format!("0.0.0.0:{port}"),
        format!("[::ffff:0.0.0.0]:{port}"),
        format!("localhost:{port}"),
        format!("203.0.113.1:{port}"),
        format!("169.254.0.1:{port}"),
        format!("[fe80::1]:{port}"),
        format!("224.0.0.1:{port}"),
    ] {
        f.profile(&address, Some(&f.key_path()));
        f.refused("invalid_profile");
    }
    let private = format!("10.0.0.10:{port}");
    f.profile(&private, None);
    f.refused("credential_unavailable");
    assert_eq!(f.resolver_calls(), 0);

    // Private input. A complete private profile would dial, so a unit test covers it.
    f.declare(true);
    for address in [&private, &format!("[::ffff:10.0.0.10]:{port}")] {
        f.profile_on_prem(address, Some(&f.key_path()), false);
        f.refused("pii_requires_on_prem");
        f.profile(address, None);
        f.refused("credential_unavailable");
    }
    f.profile(&format!("203.0.113.1:{port}"), Some(&f.key_path()));
    f.refused("invalid_profile");
    assert_eq!(f.resolver_calls(), 0);

    f.profile(&f.address(), Some(&f.key_path()));
    f.exchange("200 OK", &answer("first"), 0);
}

#[test]
fn diagnostics_name_the_next_step() {
    let f = Fixture::new();
    let next = |out: Output| {
        f.clean(&out.stderr);
        let line: Value = serde_json::from_slice(&out.stderr).unwrap();
        line["next"].as_str().unwrap().to_owned()
    };
    f.key(KEY.as_bytes(), 0o644);
    let text = next(wait(f.start()));
    for part in ["missing, unsafe or malformed", "key_file", "0600"] {
        assert!(text.contains(part), "{text}");
    }
    f.key(KEY.as_bytes(), 0o600);
    let mut child = f.start();
    let (mut stream, _) = f.accept(&mut child);
    write!(
        stream,
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    drop(stream);
    let text = next(wait(child));
    assert!(
        text.contains("credential") && !text.contains("stub"),
        "{text}"
    );
    f.declare(true);
    f.profile_on_prem(&f.address(), Some(&f.key_path()), false);
    let text = next(wait(f.start()));
    for part in ["on_prem = true", "every model behind it"] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("loopback"), "{text}");
}
