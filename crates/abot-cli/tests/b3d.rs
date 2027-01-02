//! Opt-in conformance against a synthetic gateway. No provider account needed.
mod fixtures;
use abot_core::Bot;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TOOL: &str = "mcp__abot__abot_show";
// The tools codex-cli 0.180.0 always adds, then those it adds with a server.
const CODEX_ASK: &str = "message_user.request_user_input";
const CODEX_TOOLS: [&str; 5] = [
    "list_mcp_resources",
    "list_mcp_resource_templates",
    "read_mcp_resource",
    CODEX_ASK,
    "mcp__abot.abot_show",
];
const SPEC: &str = r#"
schema = 1
id = "brief"
name = "Synthetic"
enabled = true
mode = "report"
task = "Read the status"
[run]
runner = "agent"
kind = "batch"
pii = false
[skills]
use = ["synthetic"]
[access]
read_paths = ["item"]
write_paths = ["out"]
mcp_tools = ["abot_show"]
[limits]
max_turns = 2
timeout_sec = 25
max_runs_per_day = 4
cooldown_sec = 0
pause_after_failures = 2
"#;

fn request(stream: &TcpStream, codex: bool, tools: Option<&[&str]>) -> Value {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).unwrap() > 0);
    }
    assert!(headers.starts_with(if codex {
        "POST /v1/responses "
    } else {
        "POST /v1/messages"
    }));
    // The relay drops everything that describes the host or its session.
    let allowed = [
        "accept",
        "accept-encoding",
        "authorization",
        "connection",
        "content-encoding",
        "content-length",
        "content-type",
        "host",
    ];
    for line in headers.trim_end().lines().skip(1).filter(|_| codex) {
        let name = line.split(':').next().unwrap().to_ascii_lowercase();
        assert!(allowed.contains(&name.as_str()), "{line}");
    }
    assert!(
        headers
            .lines()
            .any(|h| h.eq_ignore_ascii_case("authorization: Bearer SYNTHETIC_TOKEN"))
    );
    let len: usize = headers
        .to_ascii_lowercase()
        .lines()
        .find_map(|h| h.strip_prefix("content-length: ")?.parse().ok())
        .unwrap();
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    // No tools may be sent as a missing field or an empty list, and nothing else.
    let sent = request.get("tools").map(|t| t.as_array().unwrap());
    let names = sent
        .into_iter()
        .flatten()
        .flat_map(|t| {
            let name = t["name"].as_str().unwrap().to_owned();
            match t["tools"].as_array() {
                Some(group) if codex => group
                    .iter()
                    .map(|t| format!("{name}.{}", t["name"].as_str().unwrap()))
                    .collect(),
                _ => vec![name],
            }
        })
        .collect::<Vec<_>>();
    if let Some(tools) = tools {
        assert_eq!(names, tools);
    }
    let prompt = &request[if codex { "input" } else { "messages" }];
    assert!(prompt.to_string().contains("INPUT_MARKER"));
    request
}

fn answer(mut stream: TcpStream, status: &str, content_type: &str, body: &str) {
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn respond_codex(stream: TcpStream, turn: usize, mode: &str) {
    let calls = match (mode, turn) {
        ("limit", _) | ("mix", 2) | ("compact", 1) => 1,
        ("parallel", 1) => 3,
        _ => 0,
    };
    let call = |i| {
        json!({"type":"function_call","id":format!("fc_{turn}_{i}"),"call_id":format!("call_{turn}_{i}"),
            "namespace":"mcp__abot","name":"abot_show","arguments":r#"{"id":"brief"}"#})
    };
    let items = match calls {
        0 if mode == "empty" => vec![],
        0 => vec![
            json!({"type":"message","id":format!("msg_{turn}"),"role":"assistant",
            "phase": if mode == "commentary" { "commentary" } else { "final_answer" },
            "content":[{"type":"output_text","text":"Synthetic answer"}]}),
        ],
        n => (0..n).map(call).collect(),
    };
    let last = !matches!((mode, turn), ("continued" | "empty", _) | ("mix", 1));
    // Codex summarizes a conversation of this size with a request of its own.
    let total = if (mode, turn) == ("compact", 1) {
        250_000
    } else {
        12
    };
    let id = format!("resp_{turn}");
    let usage = json!({"input_tokens":total - 4,"input_tokens_details":null,
        "output_tokens":4,"output_tokens_details":null,"total_tokens":total});
    let mut events = vec![json!({"type":"response.created","response":{"id":id}})];
    for (i, item) in items.iter().enumerate() {
        events.push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
    }
    events.push(
        json!({"type":"response.completed","response":{"id":id,"usage":usage,"end_turn":last}}),
    );
    stream_events(stream, &events);
}

fn stream_events(stream: TcpStream, events: &[Value]) {
    let body = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect::<String>();
    answer(stream, "200 OK", "text/event-stream", &body);
}

fn respond(stream: TcpStream, turn: usize, tool: bool) {
    let (block, delta, stop) = if tool {
        (
            json!({"type":"tool_use","id":format!("call_{turn}"),"name":TOOL,"input":{}}),
            json!({"type":"input_json_delta","partial_json":r#"{"id":"brief"}"#}),
            "tool_use",
        )
    } else {
        (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":"Synthetic answer"}),
            "end_turn",
        )
    };
    let message = json!({"id":format!("msg_{turn}"),"type":"message","role":"assistant",
        "model":"synthetic","content":[],"stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":8,"output_tokens":0}});
    let events = [
        json!({"type":"message_start","message":message}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ];
    stream_events(stream, &events);
}

// The host can delete its temporary files during the scan. Skip only those.
fn present<T>(result: std::io::Result<T>) -> Option<T> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        result => Some(result.unwrap()),
    }
}

fn no_key(dir: &Path, key: &str) {
    for entry in present(fs::read_dir(dir)).into_iter().flatten() {
        let Some(entry) = present(entry) else {
            continue;
        };
        let Some(kind) = present(entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            no_key(&entry.path(), key);
        } else if kind.is_file()
            && let Some(data) = present(fs::read(entry.path()))
        {
            assert!(!String::from_utf8_lossy(&data).contains(key));
        }
    }
}

// Reap the test process if a stub assertion fails during the exchange.
struct Running(Option<std::process::Child>);
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[ignore = "requires ABOT_CLAUDE_BIN pointing to Claude Code 2.1.358"]
fn pinned_claude_against_loopback() {
    for mode in [
        "success",
        "no-tools",
        "limit",
        "unauthorized",
        "killed",
        "no-server",
    ] {
        conformance("claude", mode, "synthetic");
    }
}

#[test]
#[ignore = "requires ABOT_CODEX_BIN pointing to the native codex-cli 0.180.0"]
fn pinned_codex_against_loopback() {
    for (mode, model) in [
        ("success", "synthetic"),
        // Codex has its own settings for these names, with other tools.
        ("success", "gpt-5.5"),
        ("success", "gpt-6.3-astra"),
        ("no-tools", "gpt-5.5"),
        ("limit", "gpt-5.5"),
        // Three calls in one response, then an answer to the last request.
        ("parallel", "synthetic"),
        // Requests that the events of Codex do not show.
        ("continued", "synthetic"),
        ("empty", "synthetic"),
        ("mix", "synthetic"),
        ("compact", "synthetic"),
        ("commentary", "synthetic"),
        ("unauthorized", "synthetic"),
        ("killed", "synthetic"),
        ("no-server", "synthetic"),
    ] {
        conformance("codex", mode, model);
    }
}

// Codex gives the server its own process group, so look for it by its workspace.
fn servers(root: &Path) -> usize {
    let out = Command::new("/bin/ps")
        .args(["-axww", "-o", "command="])
        .output()
        .unwrap();
    let needle = format!("mcp --root {}", root.canonicalize().unwrap().display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .count()
}

fn conformance(host: &str, mode: &str, model: &str) {
    let codex = host == "codex";
    let (variable, marker) = if codex {
        ("ABOT_CODEX_BIN", "CODEX_THREAD_ID = 'synthetic'")
    } else {
        ("ABOT_CLAUDE_BIN", "CLAUDECODE = '1'")
    };
    let binary = std::env::var_os(variable).unwrap_or_else(|| panic!("set {variable}"));
    assert!(Path::new(&binary).is_absolute());
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("work");
    let private = temp.path().join("private");
    let bin = root.join("suite/abot/fixtures");
    fs::create_dir_all(root.join(".abot/bots")).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir(&private).unwrap();
    let spec = if mode == "no-tools" {
        SPEC.replace("[\"abot_show\"]", "[]")
    } else {
        SPEC.to_owned()
    };
    fs::write(root.join(".abot/bots/brief.toml"), spec).unwrap();
    fs::write(root.join("item"), "INPUT_MARKER").unwrap();
    fs::write(root.join("SKILL.md"), "Use synthetic data.").unwrap();
    // abot resolves the skill before it names its own path as the MCP server.
    // Replacing a copy there makes the server exit at once.
    let mut abot = PathBuf::from(env!("CARGO_BIN_EXE_abot"));
    let mut swap = "";
    if mode == "no-server" {
        abot = bin.join("abot");
        fs::copy(env!("CARGO_BIN_EXE_abot"), &abot).unwrap();
        // Linux reports a replaced executable as "abot (deleted)".
        for name in ["exits", "abot (deleted)"] {
            fs::write(
                bin.join(name),
                "#!/bin/sh\n: > \"${0%/*}/started\"\nexit 1\n",
            )
            .unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        swap = r#"/bin/mv "${0%/*}/exits" "${0%/*}/abot""#;
    }
    fs::write(
        bin.join("askill"),
        format!("#!/bin/sh\n{swap}\nprintf '{{\"skillMd\":\"%s/SKILL.md\"}}' \"$PWD\"\n"),
    )
    .unwrap();
    fs::set_permissions(bin.join("askill"), fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&binary, bin.join(format!("fake-{host}"))).unwrap();
    let stub = TcpListener::bind("127.0.0.1:0").unwrap();
    stub.set_nonblocking(true).unwrap();
    let address = stub.local_addr().unwrap().to_string();
    let profile = fixtures::profile(&root, host, marker, true)
        .replace("127.0.0.1:9876", &address)
        .replace("model = 'synthetic'", &format!("model = '{model}'"));
    fs::write(root.join("suite/abot/config.toml"), profile).unwrap();
    let bot = Bot::load(&root, "brief").unwrap();
    bot.enable(bot.fingerprint()).unwrap();
    let mut child = Running(Some(
        Command::new(&abot)
            .current_dir(&root)
            .env_clear()
            .env("PATH", &bin)
            .env("ASUITE_HOME", root.join("suite"))
            .env("HOME", &private)
            .env("TMPDIR", &private)
            .env("CLAUDE_CONFIG_DIR", &private)
            .args(["run", "brief"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let mut count = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "host run did not finish");
        let stream = match stub.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        count += 1;
        let tools: &[&str] = match (codex, mode) {
            (true, "no-tools") => &[CODEX_ASK],
            (true, _) => &CODEX_TOOLS,
            (false, "no-server" | "no-tools") => &[],
            (false, _) => &[TOOL],
        };
        // Codex chooses the tools of its summary request itself.
        let tools = (mode != "compact" || count == 1).then_some(tools);
        let post = request(&stream, codex, tools);
        assert_eq!(post["model"], model);
        no_key(&private, "SYNTHETIC_TOKEN");
        if codex {
            no_key(&private, &address);
        }
        if count == 2 && matches!(mode, "limit" | "parallel") {
            let (field, result) = if codex {
                ("input", "function_call_output")
            } else {
                ("messages", "tool_result")
            };
            let messages = post[field].to_string();
            assert!(messages.contains(result) && messages.contains("confirmed"));
        }
        match mode {
            "killed" => {
                assert!(!codex || servers(&root) == 1);
                child.0.as_mut().unwrap().kill().unwrap();
                break;
            }
            "unauthorized" => {
                let body = json!({"type":"error","error":{"type":"authentication_error",
                        "message":format!("SERVER_MARKER {address}")}});
                answer(
                    stream,
                    "401 Unauthorized",
                    "application/json",
                    &body.to_string(),
                );
            }
            _ if codex => respond_codex(stream, count, mode),
            _ => respond(stream, count, mode == "limit" && count <= 2),
        }
    }
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    let ended = Instant::now();
    while servers(&root) > 0 {
        assert!(
            ended.elapsed() < Duration::from_secs(2),
            "{mode}: server left"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for secret in ["SYNTHETIC_TOKEN", "synthetic-key-file", "MARKER", &address] {
            assert!(!text.contains(secret));
        }
    }
    match (codex, mode) {
        // Codex stops before the request. Claude Code sends one without tools.
        (true, "no-server") => assert_eq!(count, 0, "{output:?}"),
        (_, "limit" | "parallel" | "continued" | "empty" | "mix" | "compact") => {
            assert_eq!(count, 2, "{mode}: {output:?}")
        }
        _ => assert_eq!(count, 1, "{mode}: {output:?}"),
    }
    let artifact = root.join("out/brief.md");
    if mode == "killed" {
        // The guard holds the lock until the orphaned process group is stopped.
        let lock = fs::File::open(root.join(".abot/state/brief.lock")).unwrap();
        let start = Instant::now();
        while lock.try_lock().is_err() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(fs::read_dir(&private).unwrap().next().is_some());
        assert!(!artifact.exists());
    } else {
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        if matches!(mode, "success" | "no-tools" | "parallel") {
            assert!(output.status.success(), "{receipt}");
            assert_eq!(
                fs::read_to_string(artifact).unwrap().trim(),
                "Synthetic answer"
            );
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(
                receipt["reason"],
                if matches!(mode, "limit" | "continued" | "empty" | "mix" | "compact") {
                    "turn_limit"
                } else {
                    "agent_failed"
                }
            );
            assert!(!artifact.exists());
            let state = fs::read(root.join(".abot/state/brief.json")).unwrap();
            let state: Value = serde_json::from_slice(&state).unwrap();
            assert!(state["checkpoint"].is_null());
        }
        assert!(fs::read_dir(&private).unwrap().next().is_none());
    }
    if mode == "no-server" {
        assert!(bin.join("started").exists());
    }
    fs::remove_file(root.join("synthetic-key-file")).unwrap();
    no_key(temp.path(), "SYNTHETIC_TOKEN");
}
