use abot_core::Bot;
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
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
pii = true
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
: > "$dir/launched"
if test -f "$dir/retry"; then
    echo '{"status":"done","text":"RESPONSE_MARKER"}'
    exit
fi
test -s host.json && test -s input.json || exit 1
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

fn run_case(host: &str, signal: Signal, group: bool, closed: bool, resolver: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let bin = root.join("suite/abot/fixtures");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(root.join(".abot/bots")).unwrap();
    fs::write(root.join(".abot/bots/brief.toml"), SPEC).unwrap();
    fs::write(root.join("item"), "INPUT_MARKER").unwrap();
    fs::write(root.join("SKILL.md"), "SKILL_MARKER").unwrap();
    let marker = if host == "claude" {
        "CLAUDECODE = '1'"
    } else {
        "CODEX_THREAD_ID = 'synthetic'"
    };
    let profile = format!(
        "[agents.batch]\nhost = '{host}'\non_prem = true\n[agents.batch.attribution]\n{marker}\n"
    );
    fs::write(root.join("suite/abot/config.toml"), profile).unwrap();
    executable(&bin.join(format!("fake-{host}")), HOST);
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
    if closed {
        fs::write(bin.join("closed"), "").unwrap();
    }
    let bot = Bot::load(&root, "brief").unwrap();
    bot.enable(bot.fingerprint()).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_abot"));
    command
        .current_dir(&root)
        .args(["run", "brief"])
        .process_group(0)
        .env_clear()
        .env("PATH", &bin)
        .env("ASUITE_HOME", root.join("suite"))
        .env("TMPDIR", &root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    let leader = Pid::from_child(&child);
    let child_pid = Pid::from_raw(
        fs::read_to_string(bin.join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    )
    .unwrap();
    assert!(test_kill_process(child_pid).is_ok());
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

#[test]
fn interrupt_cleans_hosts_and_private_input_before_retry() {
    for host in ["claude", "codex"] {
        for (signal, group, closed) in [
            (Signal::INT, true, false),
            (Signal::TERM, true, false),
            (Signal::TERM, false, true),
            (Signal::HUP, false, false),
        ] {
            run_case(host, signal, group, closed, false);
        }
    }
}

#[test]
fn interrupt_reaps_resolver_before_any_host_starts() {
    run_case("codex", Signal::TERM, false, false, true);
}
