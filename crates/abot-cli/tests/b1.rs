use abot_core::{Bot, Chat, Error, MAX_OUTPUT, Outcome, Request, Result, digest};
use serde_json::{Value, json};
use std::cell::Cell;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SPEC: &str = r#"
schema = 1
id = "brief"
name = "Synthetic brief"
enabled = true
mode = "report"
task = "PROMPT_MARKER"
[run]
runner = "chat"
kind = "batch"
pii = true
[skills]
use = ["synthetic"]
[access]
read_paths = ["inputs"]
write_paths = ["out"]
mcp_tools = []
allow_cmds = []
[limits]
max_turns = 1
timeout_sec = 5
max_runs_per_day = 10
cooldown_sec = 0
pause_after_failures = 2
"#;

struct Fixture {
    root: TempDir,
    stub: TcpListener,
}

fn clean(bytes: &[u8]) {
    let s = String::from_utf8_lossy(bytes);
    for marker in [
        "PROMPT_MARKER",
        "RESPONSE_MARKER",
        "SECRET_MARKER",
        "INPUT_MARKER",
        "SKILL_MARKER",
    ] {
        assert!(!s.contains(marker), "diagnostic leaked {marker}");
    }
}

fn result(out: Output, code: i32) -> Value {
    clean(&out.stdout);
    clean(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    serde_json::from_slice(if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    })
    .unwrap()
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let stub = TcpListener::bind("127.0.0.1:0").unwrap();
        stub.set_nonblocking(true).unwrap();
        let f = Self { root, stub };
        for dir in [".abot/bots", "inputs", "suite/abot", "bin"] {
            fs::create_dir_all(f.root.path().join(dir)).unwrap();
        }
        f.write(".abot/bots/brief.toml", SPEC);
        f.write("inputs/item.txt", "INPUT_MARKER");
        f.write("SKILL.md", "SKILL_MARKER");
        f.write(
            "bin/askill",
            r#"#!/bin/sh
echo SECRET_MARKER >&2
[ "$*" = 'resolve synthetic --json' ] || exit 1
printf '{"skillMd":"%s/SKILL.md"}' "$PWD"
"#,
        );
        fs::set_permissions(
            f.root.path().join("bin/askill"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        f.profile(true);
        f
    }

    fn write(&self, file: &str, contents: &str) {
        fs::write(self.root.path().join(file), contents).unwrap();
    }

    fn profile(&self, on_prem: bool) {
        self.write(
            "suite/abot/config.toml",
            &format!(
                "[profiles.batch]\naddress = \"{}\"\nmodel = \"synthetic\"\non_prem = {on_prem}",
                self.stub.local_addr().unwrap()
            ),
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_abot"));
        cmd.current_dir(self.root.path())
            .env_clear()
            .env("PATH", self.root.path().join("bin"))
            .env("ASUITE_HOME", self.root.path().join("suite"))
            .env("TEST_SECRET", "SECRET_MARKER")
            .args(args)
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn cli(&self, args: &[&str], code: i32) -> Value {
        result(self.command(args).output().unwrap(), code)
    }

    fn enable(&self) -> String {
        let fp = self.cli(&["validate", "brief"], 0)["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        self.cli(&["enable", "brief", "--confirm", &fp], 0);
        fp
    }

    fn no_request(&self) {
        assert_eq!(
            self.stub.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn begin(&self) -> (Child, TcpStream) {
        let mut child = self.command(&["run", "brief"]).spawn().unwrap();
        let start = Instant::now();
        let stream = loop {
            match self.stub.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "run exited before POST"
                    );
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
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(!headers.to_lowercase().contains("authorization"));
        let len: usize = headers
            .to_lowercase()
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], "synthetic");
        assert!(request.get("tools").is_none());
        assert_eq!(request["messages"][0]["content"], "SKILL_MARKER");
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains("INPUT_MARKER") && prompt.contains("PROMPT_MARKER"));
        assert!(!request.to_string().contains("SECRET_MARKER"));
        (child, stream)
    }

    fn receipts(&self) -> Vec<Value> {
        let dir = self.root.path().join(".abot/state");
        clean(&fs::read(dir.join("brief.json")).unwrap());
        fs::read_dir(dir.join("runs"))
            .unwrap()
            .map(|entry| {
                let bytes = fs::read(entry.unwrap().path()).unwrap();
                clean(&bytes);
                serde_json::from_slice(&bytes).unwrap()
            })
            .collect()
    }
}

fn finish((child, mut stream): (Child, TcpStream), body: Value, code: i32) -> Value {
    let bytes = serde_json::to_vec(&body).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )
    .unwrap();
    stream.write_all(&bytes).unwrap();
    drop(stream);
    result(child.wait_with_output().unwrap(), code)
}

fn answer(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
}

#[test]
fn t1_confirmation_grants_and_pii() {
    let f = Fixture::new();
    let fp = f.enable();
    for (from, to) in [
        ("inputs", "different"),
        ("batch", "other"),
        ("report", "draft"),
        ("true\n[skills]", "false\n[skills]"),
    ] {
        let changed = SPEC.replace(from, to);
        assert_ne!(changed, SPEC);
        f.write(".abot/bots/brief.toml", &changed);
        assert_eq!(
            f.cli(&["enable", "brief", "--confirm", &fp], 1)["reason"],
            "confirmation_required"
        );
        assert_eq!(
            f.cli(&["run", "brief"], 1)["reason"],
            "confirmation_required"
        );
    }
    for grant in [
        "achan outbox send",
        "achan decision approve",
        "atask complete",
        "atask google drain",
        "sync",
    ] {
        for (field, reason) in [
            ("allow_cmds", "forbidden_commands"),
            ("mcp_tools", "forbidden_tools"),
        ] {
            f.write(
                ".abot/bots/brief.toml",
                &SPEC.replace(
                    &format!("{field} = []"),
                    &format!("{field} = [\"{grant}\"]"),
                ),
            );
            let refusal = f.cli(&["validate", "brief"], 1);
            assert_eq!(refusal["reason"], reason);
            assert!(refusal["next"].as_str().unwrap().contains(field));
            assert!(!refusal.to_string().contains(grant));
        }
    }
    for key in ["model", "account", "api_key", "secret"] {
        f.write(
            ".abot/bots/brief.toml",
            &format!("{key} = \"SECRET_MARKER\"\n{SPEC}"),
        );
        assert_eq!(
            f.cli(&["validate", "brief"], 1)["reason"],
            "invalid_declaration"
        );
    }
    f.write(".abot/bots/brief.toml", SPEC);
    f.profile(false);
    assert_eq!(
        f.cli(&["run", "brief"], 1)["reason"],
        "pii_requires_on_prem"
    );
    f.no_request();
    assert_eq!(f.receipts().len(), 1);
}

struct Counter(Cell<usize>);
impl Chat for Counter {
    fn complete(&self, _: Request<'_>) -> Result<String> {
        self.0.set(self.0.get() + 1);
        Ok("RESPONSE_MARKER".into())
    }
}

#[test]
fn t2_fake_clock_limits_and_checkpoints() {
    let f = Fixture::new();
    f.write(
        ".abot/bots/brief.toml",
        &SPEC
            .replace("day = 10", "day = 2")
            .replace("cooldown_sec = 0", "cooldown_sec = 60"),
    );
    f.enable();
    let calls = Counter(Cell::new(0));
    let run = |now| {
        Bot::run(f.root.path(), "brief", now, &calls)
            .unwrap()
            .outcome
    };
    assert!(matches!(run(10), Outcome::Success { .. }));
    f.write("inputs/item.txt", "two");
    assert!(matches!(run(69), Outcome::Skipped { reason: "cooldown" }));
    assert_eq!(calls.0.get(), 1);
    assert!(matches!(run(70), Outcome::Success { .. }));
    f.write("inputs/item.txt", "three");
    assert!(matches!(run(130), Outcome::Skipped { reason: "quota" }));
    assert_eq!(calls.0.get(), 2);
    assert!(matches!(run(86400), Outcome::Success { .. }));
    assert!(matches!(
        run(86460),
        Outcome::Skipped {
            reason: "unchanged"
        }
    ));
    assert_eq!(calls.0.get(), 3);
    assert_eq!(
        f.receipts()
            .iter()
            .filter(|r| r["status"] == "skipped")
            .count(),
        3
    );
}

#[test]
fn t2_competing_process_exits_75() {
    let f = Fixture::new();
    f.enable();
    let running = f.begin();
    assert_eq!(f.cli(&["run", "brief"], 75)["reason"], "busy");
    let receipt = finish(running, answer("RESPONSE_MARKER"), 0);
    assert_eq!(receipt["artifact_sha256"], digest(b"RESPONSE_MARKER"));
    let mut saved = f.receipts();
    assert_eq!(
        saved[0].as_object_mut().unwrap().remove("items"),
        Some(json!(["inputs/item.txt"]))
    );
    assert_eq!(saved, [receipt]);
    assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "unchanged");
    f.no_request();
}

#[test]
fn t3_symlink_swap_pauses_without_advancing() {
    let f = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    f.enable();
    let running = f.begin();
    let out = f.root.path().join("out");
    fs::remove_dir(&out).unwrap();
    symlink(outside.path(), &out).unwrap();
    let failed = finish(running, answer("RESPONSE_MARKER"), 1);
    assert_eq!(failed["reason"], "path_violation");
    assert_eq!(failed["paused"], true);
    assert!(!outside.path().join("brief.md").exists());
    fs::remove_file(&out).unwrap();
    let skip = f.cli(&["run", "brief"], 0);
    assert_eq!(skip["status"], "skipped");
    assert_eq!(skip["reason"], "paused");
    f.no_request();
    f.enable();
    finish(f.begin(), answer("RESPONSE_MARKER"), 0);
    assert_eq!(
        fs::read_to_string(out.join("brief.md")).unwrap(),
        "RESPONSE_MARKER"
    );
    assert_eq!(f.receipts().len(), 3);
}

#[test]
fn t3_timeout_suspension_and_redacted_recovery() {
    let f = Fixture::new();
    f.write(
        ".abot/bots/brief.toml",
        &SPEC.replace("timeout_sec = 5", "timeout_sec = 1"),
    );
    f.enable();
    let (child, _silent) = f.begin();
    let timeout = result(child.wait_with_output().unwrap(), 1);
    assert_eq!(timeout["reason"], "timeout");
    assert_eq!(timeout["paused"], false);
    let invalid = finish(
        f.begin(),
        json!({"error":"SECRET_MARKER RESPONSE_MARKER"}),
        1,
    );
    assert_eq!(invalid["reason"], "invalid_output");
    assert_eq!(invalid["paused"], true);
    assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "paused");
    assert!(!f.root.path().join("out/brief.md").exists());
    f.no_request();
    f.enable();
    finish(f.begin(), answer("RESPONSE_MARKER"), 0);
    assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "unchanged");
    assert_eq!(f.receipts().len(), 5);
}

#[test]
fn t3_invalid_artifacts_preserve_previous_checkpoint() {
    let f = Fixture::new();
    f.enable();
    let success = finish(f.begin(), answer("first"), 0);
    f.write("inputs/item.txt", "INPUT_MARKER new");
    for (value, reason) in [
        (answer(" \n"), "invalid_output"),
        (answer(&"x".repeat(MAX_OUTPUT + 1)), "output_too_large"),
    ] {
        assert_eq!(finish(f.begin(), value, 1)["reason"], reason);
        assert_eq!(
            fs::read_to_string(f.root.path().join("out/brief.md")).unwrap(),
            "first"
        );
        let state: Value = serde_json::from_slice(
            &fs::read(f.root.path().join(".abot/state/brief.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["checkpoint"], success["checkpoint"]);
    }
    f.enable();
    let recovered = finish(f.begin(), answer("second"), 0);
    assert_ne!(success["checkpoint"], recovered["checkpoint"]);
    assert_eq!(f.receipts().len(), 4);
}

#[test]
fn t3_path_refusals_before_chat() {
    let f = Fixture::new();
    for invalid in [
        "../escape",
        "/absolute",
        ".abot/state",
        "out/../elsewhere",
        "inputs",
    ] {
        f.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("\"out\"", &format!("\"{invalid}\"")),
        );
        assert!(matches!(
            Bot::load(f.root.path(), "brief"),
            Err(Error::PathViolation)
        ));
    }
    f.write(".abot/bots/brief.toml", SPEC);
    f.enable();
    let link = f.root.path().join("inputs/dangling");
    symlink("../missing", link).unwrap();
    assert_eq!(f.cli(&["run", "brief"], 1)["reason"], "path_violation");
    assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "paused");
    f.no_request();
}

#[test]
fn t2_cli_limit_skips_exit_zero_without_requests() {
    for (from, to, reason) in [
        ("day = 10", "day = 1", "quota"),
        ("cooldown_sec = 0", "cooldown_sec = 600", "cooldown"),
    ] {
        let f = Fixture::new();
        f.write(".abot/bots/brief.toml", &SPEC.replace(from, to));
        f.enable();
        finish(f.begin(), answer("first"), 0);
        f.write("inputs/item.txt", "INPUT_MARKER changed");
        let skip = f.cli(&["run", "brief"], 0);
        assert_eq!(skip["status"], "skipped");
        assert_eq!(skip["reason"], reason);
        assert!(f.receipts().contains(&skip));
        f.no_request();
    }
}

#[test]
fn t3_receipt_directory_escape_blocks_checkpoint() {
    let f = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    f.enable();
    let running = f.begin();
    let runs = f.root.path().join(".abot/state/runs");
    fs::remove_dir(&runs).unwrap();
    symlink(outside.path(), &runs).unwrap();
    assert_eq!(
        finish(running, answer("first"), 1)["reason"],
        "path_violation"
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    fs::remove_file(&runs).unwrap();
    assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "paused");
    f.enable();
    finish(f.begin(), answer("RESPONSE_MARKER"), 0);
    assert_eq!(f.receipts().len(), 2);
}

#[test]
fn t1_changed_declaration_cannot_publish_in_flight_result() {
    let f = Fixture::new();
    f.enable();
    let running = f.begin();
    f.write(".abot/bots/brief.toml", &SPEC.replace("report", "draft"));
    assert_eq!(
        finish(running, answer("RESPONSE_MARKER"), 1)["reason"],
        "confirmation_required"
    );
    assert!(!f.root.path().join("out/brief.md").exists());
    assert_eq!(f.receipts().len(), 1);
}

#[test]
fn t3_existing_links_pause_before_chat() {
    for relative in [".abot/state/runs", ".abot/bots/brief.toml"] {
        let f = Fixture::new();
        f.enable();
        let original = f.root.path().join(relative);
        let saved = f.root.path().join("saved");
        fs::rename(&original, &saved).unwrap();
        symlink(&saved, &original).unwrap();
        let failed = f.cli(&["run", "brief"], 1);
        assert_eq!(failed["reason"], "path_violation");
        fs::remove_file(&original).unwrap();
        fs::rename(&saved, &original).unwrap();
        if relative.ends_with("runs") {
            assert!(f.receipts().is_empty());
        } else {
            assert_eq!(failed["paused"], true);
            assert_eq!(f.receipts(), [failed]);
        }
        assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "paused");
        f.no_request();
        f.enable();
        finish(f.begin(), answer("RESPONSE_MARKER"), 0);
    }
}

#[test]
fn t3_case_folded_roots_do_not_feed_back_into_inputs() {
    let f = Fixture::new();
    if !f.root.path().join("INPUTS").exists() {
        // A distinct spelling is a separate directory on a case-sensitive volume.
        f.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("\"out\"", "\"INPUTS\""),
        );
        f.enable();
        finish(f.begin(), answer("RESPONSE_MARKER"), 0);
        assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "unchanged");
        return;
    }
    for (read, write) in [
        ("inputs", "INPUTS"),
        ("inputs", "INPUTS/nested"),
        ("inputs/item.txt", "INPUTS"),
    ] {
        f.write(
            ".abot/bots/brief.toml",
            &SPEC
                .replace("\"inputs\"", &format!("\"{read}\""))
                .replace("\"out\"", &format!("\"{write}\"")),
        );
        f.enable();
        let failed = f.cli(&["run", "brief"], 1);
        assert_eq!(failed["reason"], "path_violation");
        assert_eq!(failed["paused"], true);
        assert_eq!(f.cli(&["run", "brief"], 0)["reason"], "paused");
        assert!(!f.root.path().join("inputs/nested").exists());
        f.no_request();
    }
}

#[test]
fn t1_missing_bot_reports_safe_next_step() {
    let f = Fixture::new();
    let refusal = f.cli(&["run", "missing"], 1);
    assert_eq!(refusal["reason"], "bot_not_found");
    assert!(refusal["next"].as_str().unwrap().contains(".abot/bots/"));
    f.no_request();
}

#[test]
fn t3_empty_tool_list_is_text_but_calls_are_rejected() {
    let f = Fixture::new();
    f.enable();
    let mut reply = answer("RESPONSE_MARKER");
    reply["choices"][0]["message"]["tool_calls"] = json!([{"id":"SECRET_MARKER"}]);
    assert_eq!(
        finish(f.begin(), reply.clone(), 1)["reason"],
        "invalid_output"
    );
    assert!(!f.root.path().join("out/brief.md").exists());
    reply["choices"][0]["message"]["tool_calls"] = json!([]);
    assert_eq!(finish(f.begin(), reply, 0)["status"], "success");
    assert_eq!(f.receipts().len(), 2);
    f.no_request();
}
