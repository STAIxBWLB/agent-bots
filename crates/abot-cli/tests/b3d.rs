//! Opt-in conformance against a synthetic Messages endpoint. No provider account needed.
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

fn request(stream: &TcpStream, tools: &[&str]) -> Value {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).unwrap() > 0);
    }
    assert!(headers.starts_with("POST /v1/messages"));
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
        .map(|t| t["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, tools);
    assert!(request["messages"].to_string().contains("INPUT_MARKER"));
    request
}

fn answer(mut stream: TcpStream, status: &str, content_type: &str, body: &str) {
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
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
    let mut body = String::new();
    for event in [
        json!({"type":"message_start","message":message}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ] {
        body.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        ));
    }
    answer(stream, "200 OK", "text/event-stream", &body);
}

// The host can delete its temporary files during the scan. Skip only those.
fn present<T>(result: std::io::Result<T>) -> Option<T> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        result => Some(result.unwrap()),
    }
}

fn no_key(dir: &Path) {
    for entry in present(fs::read_dir(dir)).into_iter().flatten() {
        let Some(entry) = present(entry) else {
            continue;
        };
        let Some(kind) = present(entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            no_key(&entry.path());
        } else if kind.is_file()
            && let Some(data) = present(fs::read(entry.path()))
        {
            assert!(!String::from_utf8_lossy(&data).contains("SYNTHETIC_TOKEN"));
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
    let binary = std::env::var_os("ABOT_CLAUDE_BIN").expect("set ABOT_CLAUDE_BIN");
    assert!(Path::new(&binary).is_absolute());
    for mode in ["success", "limit", "unauthorized", "killed", "no-server"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("work");
        let private = temp.path().join("private");
        let bin = root.join("suite/abot/fixtures");
        fs::create_dir_all(root.join(".abot/bots")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir(&private).unwrap();
        fs::write(root.join(".abot/bots/brief.toml"), SPEC).unwrap();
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
        std::os::unix::fs::symlink(&binary, bin.join("fake-claude")).unwrap();
        let stub = TcpListener::bind("127.0.0.1:0").unwrap();
        stub.set_nonblocking(true).unwrap();
        let address = stub.local_addr().unwrap().to_string();
        let profile = fixtures::profile(&root, "claude", "CLAUDECODE = '1'", true)
            .replace("127.0.0.1:9876", &address);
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
            let tools: &[&str] = if mode == "no-server" { &[] } else { &[TOOL] };
            let post = request(&stream, tools);
            no_key(&private);
            if count == 2 {
                let messages = post["messages"].to_string();
                assert!(messages.contains("tool_result") && messages.contains("confirmed"));
            }
            match mode {
                "killed" => {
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
                _ => respond(stream, count, mode == "limit" && count <= 2),
            }
        }
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            for secret in ["SYNTHETIC_TOKEN", "synthetic-key-file", "MARKER", &address] {
                assert!(!text.contains(secret));
            }
        }
        assert_eq!(
            count,
            if mode == "limit" { 2 } else { 1 },
            "{mode}: {output:?}"
        );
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
            if mode == "success" {
                assert!(output.status.success(), "{receipt}");
                assert_eq!(
                    fs::read_to_string(artifact).unwrap().trim(),
                    "Synthetic answer"
                );
            } else {
                assert_eq!(output.status.code(), Some(1));
                assert_eq!(
                    receipt["reason"],
                    if mode == "limit" {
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
        no_key(temp.path());
    }
}
