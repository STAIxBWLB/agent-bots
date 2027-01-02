mod fixtures;
use abot_core::Bot;
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SPEC: &str = r#"
schema = 1
id = "brief"
name = "Synthetic"
enabled = true
mode = "report"
task = "PROMPT_MARKER"
[run]
runner = "agent"
kind = "batch"
pii = false
[skills]
use = ["synthetic"]
[access]
read_paths = ["item"]
write_paths = ["out"]
[limits]
max_turns = 1
timeout_sec = 10
max_runs_per_day = 4
cooldown_sec = 0
pause_after_failures = 2
"#;

const HOST: &str = r#"#!/bin/sh
set -eu
dir=${0%/*}
if test "$1" = --version; then
    test "$#" = 1
    test -z "${ANTHROPIC_AUTH_TOKEN-}${ANTHROPIC_BASE_URL-}${TEST_SECRET-}${CLAUDECODE-}${HOME-}"
    echo '2.1.358 (Claude Code)'
    exit
fi
: > "$dir/launched"
if test -f "$dir/retry"; then
    # Exiting before the parent has written the whole prompt fails the run.
    /bin/cat > /dev/null
    echo '{"type":"system","subtype":"init","mcp_servers":[],"tools":[]}'
    echo '{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"RESPONSE_MARKER"}'
    exit
fi
test -s host.json && test ! -e input.json || exit 1
if ! test -f "$dir/blocked"; then /usr/bin/grep -q SKILL_MARKER; fi
echo "$HOME" > "$dir/home"
echo "$$" > "$dir/pid"
echo SECRET_MARKER >&2
if test -f "$dir/closed"; then exec 1>&-; fi
: > "$dir/ready"
exec /bin/sleep 20
"#;

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn setup(root: &Path, spec: &str, profile: &str, resolver: bool) -> Command {
    let bin = root.join("suite/abot/fixtures");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(root.join(".abot/bots")).unwrap();
    fs::write(root.join(".abot/bots/brief.toml"), spec).unwrap();
    fs::write(root.join("item"), "INPUT_MARKER").unwrap();
    fs::write(root.join("SKILL.md"), "SKILL_MARKER").unwrap();
    fs::write(root.join("suite/abot/config.toml"), profile).unwrap();
    executable(
        &bin.join("askill"),
        if resolver {
            r#"#!/bin/sh
dir=${0%/*}
echo "$$" > "$dir/pid"
: > "$dir/ready"
exec /bin/sleep 20
"#
        } else {
            r#"#!/bin/sh
printf '{"skillMd":"%s/SKILL.md"}' "$PWD"
"#
        },
    );
    let bot = Bot::load(root, "brief").unwrap();
    bot.enable(bot.fingerprint()).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_abot"));
    command
        .current_dir(root)
        .args(["run", "brief"])
        .process_group(0)
        .env_clear()
        .env("PATH", &bin)
        .env("ASUITE_HOME", root.join("suite"))
        .env("TMPDIR", root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn agent(root: &Path, host: &str, resolver: bool) -> Command {
    let bin = root.join("suite/abot/fixtures");
    let (marker, script) = if host == "codex" {
        ("CODEX_THREAD_ID = 'fixture'", fixtures::codex_script(HOST))
    } else {
        ("CLAUDECODE = '1'", HOST.to_owned())
    };
    let profile = fixtures::profile(root, host, marker, true);
    let command = setup(root, SPEC, &profile, resolver);
    executable(&bin.join(format!("fake-{host}")), &script);
    command
}

fn run_case(host: &str, signal: Signal, group: bool, closed: bool, resolver: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let bin = root.join("suite/abot/fixtures");
    let mut command = agent(&root, host, resolver);
    if closed {
        fs::write(bin.join("closed"), "").unwrap();
    }
    interrupt(&root, &mut command, signal, group);
    if resolver {
        assert!(!bin.join("launched").exists());
    } else {
        let home = fs::read_to_string(bin.join("home")).unwrap();
        assert!(!Path::new(home.trim()).exists());
        fs::write(bin.join("retry"), "").unwrap();
        let retry = command.output().unwrap();
        assert!(retry.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&retry.stdout).unwrap()["status"],
            "success"
        );
    }
}

fn start_ready(root: &Path, command: &mut Command) -> (Child, Pid) {
    let bin = root.join("suite/abot/fixtures");
    let mut child = command.spawn().unwrap();
    let start = Instant::now();
    while !bin.join("ready").exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "fixture failed to start"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    let child_pid = Pid::from_raw(
        fs::read_to_string(bin.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    )
    .unwrap();
    assert!(test_kill_process(child_pid).is_ok());
    (child, child_pid)
}

fn interrupt(root: &Path, command: &mut Command, signal: Signal, group: bool) {
    let (child, child_pid) = start_ready(root, command);
    let leader = Pid::from_child(&child);
    let sent = Instant::now();
    if group {
        kill_process_group(leader, signal).unwrap();
    } else {
        kill_process(leader, signal).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(sent.elapsed() < Duration::from_secs(3));
    assert_eq!(test_kill_process(child_pid), Err(rustix::io::Errno::SRCH));
    assert_eq!(out.status.code(), Some(1));
    let diagnostic: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert!(diagnostic["next"].as_str().unwrap().contains("retry"));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["status"], "failed");
    assert_eq!(receipt["reason"], "interrupted");
    let state = root.join(".abot/state");
    let file = fs::read_dir(state.join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let saved = fs::read(file).unwrap();
    for stream in [&saved, &out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("MARKER"));
    }
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), receipt);
    let data: Value = serde_json::from_slice(&fs::read(state.join("brief.json")).unwrap()).unwrap();
    assert!(data["checkpoint"].is_null());
    assert!(!root.join("out/brief.md").exists());
}

#[test]
fn interrupt_cleans_hosts_and_private_input_before_retry() {
    for (signal, group, closed) in [
        (Signal::INT, true, false),
        (Signal::TERM, true, false),
        (Signal::TERM, false, true),
        (Signal::HUP, false, false),
    ] {
        for host in ["claude", "codex"] {
            run_case(host, signal, group, closed, false);
        }
    }
}

#[test]
fn interrupt_with_closed_stdout_preserves_failure_and_guidance() {
    for close_stderr in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (mut child, host) = start_ready(&root, &mut agent(&root, "claude", false));
        drop(child.stdout.take().unwrap());
        if close_stderr {
            drop(child.stderr.take().unwrap());
        }
        kill_process_group(Pid::from_child(&child), Signal::INT).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(test_kill_process(host), Err(rustix::io::Errno::SRCH));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        if !close_stderr {
            assert!(!stderr.contains("panic"));
            let diagnostic: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(diagnostic["reason"], "interrupted");
            assert!(diagnostic["next"].as_str().unwrap().contains("retry"));
        }
    }
}

#[test]
fn interrupt_reaps_resolver_before_any_host_starts() {
    run_case("codex", Signal::TERM, false, false, true);
}

fn chat(root: &Path, resolver: bool) -> (Command, TcpListener) {
    let stub = TcpListener::bind("127.0.0.1:0").unwrap();
    stub.set_nonblocking(true).unwrap();
    let profile = format!(
        "[profiles.batch]\naddress = '{}'\nmodel = 'synthetic'\non_prem = true\n",
        stub.local_addr().unwrap()
    );
    let spec = SPEC
        .replace("pii = false", "pii = true")
        .replace("runner = \"agent\"", "runner = \"chat\"");
    (setup(root, &spec, &profile, resolver), stub)
}

#[test]
fn interrupt_chat_resolver_reaps_child_without_http() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (mut command, stub) = chat(&root, true);
    interrupt(&root, &mut command, Signal::TERM, false);
    assert_eq!(
        stub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

// Drain the complete POST so the signal arrives during the HTTP response wait.
fn pending_response(stub: &TcpListener, child: &mut Child) -> TcpStream {
    let start = Instant::now();
    let stream = loop {
        match stub.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "run exited before POST"
                );
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("{err}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).unwrap() > 0);
    }
    assert!(headers.starts_with("POST /v1/chat/completions "));
    let len = headers
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    reader.read_exact(&mut vec![0; len]).unwrap();
    reader.into_inner()
}

#[test]
fn interrupt_stalled_chat_terminates_by_signal_and_releases_lock() {
    for signal in [Signal::INT, Signal::TERM, Signal::HUP] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (mut command, stub) = chat(&root, false);
        let mut child = command.spawn().unwrap();
        let stalled = pending_response(&stub, &mut child);
        let sent = Instant::now();
        kill_process(Pid::from_child(&child), signal).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(signal.as_raw()));
        assert!(sent.elapsed() < Duration::from_secs(3));
        drop(stalled);

        let mut retry = command.spawn().unwrap();
        let mut stream = pending_response(&stub, &mut retry);
        let body = r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"synthetic"}}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        drop(stream);
        let out = retry.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap()["status"],
            "success"
        );
        let receipts: Vec<Value> = fs::read_dir(root.join(".abot/state/runs"))
            .unwrap()
            .map(|entry| serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap())
            .collect();
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            receipts
                .iter()
                .filter(|r| r["status"] == "failed" && r["reason"] == "interrupted")
                .count(),
            1
        );
    }
}

#[test]
fn interrupt_while_writing_a_full_input_pipe() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut command = agent(&root, "claude", false);
    fs::write(root.join("item"), "x".repeat(900_000)).unwrap();
    let bin = root.join("suite/abot/fixtures");
    fs::write(bin.join("blocked"), "").unwrap();
    interrupt(&root, &mut command, Signal::TERM, false);
    let home = fs::read_to_string(bin.join("home")).unwrap();
    assert!(!Path::new(home.trim()).exists());
}
