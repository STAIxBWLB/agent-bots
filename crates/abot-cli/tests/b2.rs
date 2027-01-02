mod fixtures;
use abot_core::{Bot, Outcome, Request, Result, Runner};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SPEC: &str = r#"
schema = 1
id = "brief"
name = "NAME_MARKER"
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
read_paths = ["inputs"]
write_paths = ["out"]
mcp_tools = ["abot_show"]
allow_cmds = []
[limits]
max_turns = 2
timeout_sec = 2
max_runs_per_day = 10
cooldown_sec = 0
pause_after_failures = 2
"#;

const HOSTS: [(&str, &str); 2] = [
    ("claude", "CLAUDECODE = '1'"),
    ("codex", "CODEX_THREAD_ID = 'fixture-b2'"),
];
const BIN: &str = "suite/abot/fixtures";

struct Fixture(TempDir);

/// A gateway owned by these tests. It closes every connection without an answer.
fn gateway() -> String {
    static GATEWAY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let start = || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || listener.incoming().for_each(drop));
        address
    };
    GATEWAY.get_or_init(start).clone()
}

fn clean(bytes: &[u8]) {
    let data = String::from_utf8_lossy(bytes);
    assert!(
        !data.contains("SYNTHETIC_TOKEN")
            && !data.contains("synthetic-key-file")
            && !data.contains("127.0.0.1")
            && !data.contains("::ffff:7f00:1")
    );
    assert!(!data.contains("MARKER") && !data.contains("fixture-b2") && !data.contains("스레드"));
}

fn assert_hint(diagnostic: &Value, required: &[&str]) {
    let hint = diagnostic["next"].as_str().unwrap();
    for term in required {
        assert!(hint.contains(term), "missing {term} in diagnostic");
    }
}

fn checked(out: Output, code: i32) -> Vec<u8> {
    clean(&out.stdout);
    clean(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    if out.stdout.is_empty() {
        out.stderr
    } else {
        out.stdout
    }
}

impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        for dir in [".abot/bots", "inputs", BIN] {
            fs::create_dir_all(f.root().join(dir)).unwrap();
        }
        f.write(".abot/bots/brief.toml", SPEC);
        f.write("inputs/item", "INPUT_MARKER");
        f.write("SKILL.md", "SKILL_MARKER");
        f.executable(
            "askill",
            r#"#!/bin/sh
echo called >> resolver-calls
test -z "${AGENTHUB_PEER_ID-}${TEST_SECRET-}" || exit 1
case "${CLAUDECODE-}:${CODEX_THREAD_ID-}" in
  1:|:fixture-b2|:스레드-b2) ;;
  *) exit 1 ;;
esac
printf '{"skillMd":"%s/SKILL.md"}' "$PWD"
"#,
        );
        f.executable("fake-claude", include_str!("fixtures/host.sh"));
        f.executable("fake-codex", include_str!("fixtures/codex.sh"));
        f
    }

    fn root(&self) -> &Path {
        self.0.path()
    }
    fn write(&self, name: &str, data: &str) {
        fs::write(self.root().join(name), data).unwrap();
    }
    fn executable(&self, name: &str, src: &str) {
        let file = self.root().join(BIN).join(name);
        fs::write(&file, src).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn profile(&self, host: &str, marker: &str, on_prem: bool, mode: &str) {
        let mut profile = fixtures::profile(self.root(), host, marker, on_prem);
        if host == "codex" {
            // The relay connects to the gateway even for the fake host.
            let gateway = gateway();
            profile = profile.replace("127.0.0.1:9876", &gateway);
            self.write(&format!("{BIN}/gateway"), &gateway);
        }
        self.write("suite/abot/config.toml", &profile);
        self.write(&format!("{BIN}/mode"), &format!("{mode}\n"));
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_abot"));
        c.current_dir(self.root())
            .env_clear()
            .env("PATH", self.root().join(BIN))
            .env("ASUITE_HOME", self.root().join("suite"))
            .env("TEST_SECRET", "SECRET_MARKER")
            .env("AGENTHUB_PEER_ID", "private")
            .env("CLAUDECODE", "1")
            .env("CODEX_THREAD_ID", "wrong");
        c
    }
    fn run_output(&self) -> Output {
        self.command()
            .args(["run", "brief", "--json"])
            .output()
            .unwrap()
    }
    fn run(&self, code: i32) -> Value {
        serde_json::from_slice(&checked(self.run_output(), code)).unwrap()
    }
    fn enable(&self) {
        let bot = Bot::load(self.root(), "brief").unwrap();
        bot.enable(bot.fingerprint()).unwrap();
    }
    fn launches(&self, expected: usize) {
        let dir = self.root().join(BIN);
        if expected == 0 {
            assert!(!dir.join("launches").exists());
            assert!(!dir.join("probed").exists());
            assert!(!self.root().join("resolver-calls").exists());
            return;
        }
        let mut server = json!({
            "command":Path::new(env!("CARGO_BIN_EXE_abot")).canonicalize().unwrap(),
            "args":["mcp","--root",self.root().canonicalize().unwrap()]
        });
        let entries = fs::read_to_string(dir.join("launches")).unwrap();
        assert_eq!(entries.lines().count(), expected);
        for line in entries.lines() {
            let parts: Vec<_> = line.split('|').collect();
            if parts[2] == "codex" {
                server["enabled_tools"] = json!(["abot_show"]);
                server["required"] = json!(true);
                assert_eq!(
                    self.codex_config(),
                    codex_config(parts[1], json!({"abot":server}))
                );
            } else {
                let config = fs::read(dir.join("config-copy")).unwrap();
                let config: Value = serde_json::from_slice(&config).unwrap();
                assert_eq!(config, json!({"mcpServers":{"abot":server}}));
                assert_eq!(parts[2], "2");
            }
            assert!(!Path::new(parts[1]).exists());
            let pid = parts[0].parse::<u32>().unwrap();
            assert!(
                !Command::new("/bin/kill")
                    .arg("-0")
                    .arg(pid.to_string())
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
    }
    fn codex_config(&self) -> Value {
        let config = self.root().join(BIN).join("config-copy");
        let mut config: Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
        // The relay gets a free port for each run.
        let url = &mut config["model_providers"]["abot"]["base_url"];
        let address = url
            .as_str()
            .and_then(|url| url.strip_prefix("http://")?.strip_suffix("/v1"))
            .unwrap();
        assert!(address.starts_with("127.0.0.1:") && address != gateway());
        *url = json!("relay");
        config
    }
    fn mcp(&self, requests: Vec<Value>) -> Vec<Value> {
        let lines = requests
            .into_iter()
            .enumerate()
            .map(|(i, mut req)| {
                req["jsonrpc"] = json!("2.0");
                if req["method"] != "notifications/initialized" {
                    req["id"] = json!(i);
                }
                req.to_string()
            })
            .collect::<Vec<_>>();
        raw_mcp(self, &lines)
    }
}

// Every setting given to Codex. A new one needs a new conformance run.
fn codex_config(home: &str, servers: Value) -> Value {
    json!({
        "model": "synthetic",
        "model_provider": "abot",
        "model_catalog_json": format!("{home}/config/models.json"),
        "approval_policy": "never",
        "sandbox_mode": "read-only",
        "web_search": "disabled",
        "project_doc_max_bytes": 0,
        "check_for_update_on_startup": false,
        "analytics": {"enabled": false},
        "agents": {"enabled": false},
        "model_providers": {"abot": {
            "name": "abot",
            "base_url": "relay",
            "env_key": "ABOT_GATEWAY_KEY",
            "wire_api": "responses",
            "request_max_retries": 0,
            "stream_max_retries": 0
        }},
        "features": {
            "apps": false, "browser_use": false, "goals": false, "hooks": false,
            "image_generation": false, "memories": false, "plugins": false,
            "shell_snapshot": false, "shell_tool": false, "sleep_tool": false,
            "tool_suggest": false, "unified_exec": false, "view_image": false
        },
        "mcp_servers": servers
    })
}

#[test]
fn t1_receipts_and_cleanup() {
    for ((mode, code, launches, reason), (host, marker)) in [
        ("success", 0, 1, ""),
        ("exhaust", 1, 1, "turn_limit"),
        ("timeout", 1, 1, "timeout"),
        ("closed", 1, 1, "timeout"),
    ]
    .into_iter()
    .flat_map(|case| HOSTS.map(|host| (case, host)))
    {
        let f = Fixture::new();
        f.profile(host, marker, true, mode);
        f.enable();
        let start = Instant::now();
        let receipt = f.run(code);
        assert!(
            receipt.get("status").is_some(),
            "mode={mode} host={host} {receipt}"
        );
        assert!(start.elapsed() < Duration::from_secs(8));
        let names = receipt
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            if code == 0 {
                vec![
                    "artifact_sha256",
                    "at",
                    "bot",
                    "checkpoint",
                    "elapsed_ms",
                    "status",
                ]
            } else {
                vec!["at", "bot", "elapsed_ms", "paused", "reason", "status"]
            }
        );
        let file = fs::read_dir(f.root().join(".abot/state/runs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let raw = fs::read(file).unwrap();
        clean(&raw);
        let mut saved: Value = serde_json::from_slice(&raw).unwrap();
        if code == 0 {
            assert_eq!(
                saved.as_object_mut().unwrap().remove("items"),
                Some(json!(["inputs/item"]))
            );
        }
        assert_eq!(saved, receipt);
        let artifact = f.root().join("out/brief.md");
        if code == 0 {
            assert_eq!(receipt["status"], "success");
            assert_eq!(
                receipt["artifact_sha256"],
                abot_core::digest(b"RESPONSE_MARKER")
            );
            assert_eq!(fs::read_to_string(artifact).unwrap(), "RESPONSE_MARKER");
            assert_eq!(f.run(0)["reason"], "unchanged");
        } else {
            assert_eq!(receipt["reason"], reason);
            assert!(!artifact.exists());
            let state: Value =
                serde_json::from_slice(&fs::read(f.root().join(".abot/state/brief.json")).unwrap())
                    .unwrap();
            assert!(state["checkpoint"].is_null());
        }
        f.launches(launches);
    }
}

#[test]
fn t2_launch_requires_native_attribution_safe_grants_and_route() {
    for (host, marker) in HOSTS {
        for bad in [
            "",
            "CLAUDECODE = '0'",
            "CODEX_THREAD_ID = 'bad id'",
            "CLAUDECODE = '1'\nCODEX_THREAD_ID = 'both'",
        ] {
            let f = Fixture::new();
            f.profile(host, bad, true, "success");
            f.enable();
            assert_eq!(f.run(1)["reason"], "attribution_required");
            f.launches(0);
        }
        let f = Fixture::new();
        f.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("pii = false", "pii = true"),
        );
        f.profile(host, marker, false, "success");
        f.enable();
        assert_eq!(f.run(1)["reason"], "private_input_unsupported");
        f.launches(0);
        f.profile(host, marker, true, "success");
        assert_eq!(f.run(1)["reason"], "private_input_unsupported");
        f.launches(0);
        for bad in [
            "atask list",
            "send",
            "approve",
            "complete",
            "sync",
            "abot_show *",
            "atask list && send",
        ] {
            for (from, reason) in [
                ("allow_cmds = []", "forbidden_commands"),
                ("abot_show", "forbidden_tools"),
            ] {
                let spec = if reason == "forbidden_commands" {
                    SPEC.replace(from, &format!("allow_cmds = ['{bad}']"))
                } else {
                    SPEC.replace(from, bad)
                };
                f.write(".abot/bots/brief.toml", &spec);
                let invalid = f.command().args(["validate", "brief"]).output().unwrap();
                let diagnostic: Value = serde_json::from_slice(&checked(invalid, 1)).unwrap();
                assert_eq!(diagnostic["reason"], reason);
                if reason == "forbidden_commands" {
                    assert_hint(&diagnostic, &["allow_cmds", "empty"]);
                }
                assert_eq!(f.run(1)["reason"], reason);
                f.launches(0);
            }
        }
    }
}

fn tool(name: &str, arguments: Value) -> Value {
    json!({"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

#[test]
fn t2_mcp_only_projects_safe_read_fields() {
    let f = Fixture::new();
    f.profile("claude", HOSTS[0].1, true, "success");
    let init = json!({"method":"initialize","params":{"protocolVersion":"2025-06-18"}});
    let before = f.mcp(vec![
        init.clone(),
        json!({"method":"notifications/initialized"}),
        json!({"method":"tools/list"}),
        tool("abot_show", json!({"id":"brief"})),
    ]);
    assert_eq!(before.len(), 3);
    assert_eq!(before[0]["result"]["protocolVersion"], "2025-06-18");
    let names = before[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["abot_list", "abot_show", "abot_runs", "abot_logs"]);
    assert_eq!(before[2]["result"]["structuredContent"]["confirmed"], false);
    assert!(!f.root().join(".abot/state").exists());
    f.enable();
    f.run(0);
    let state = f.root().join(".abot/state/brief.json");
    let saved = fs::read(&state).unwrap();
    let runs = f.root().join(".abot/state/runs");
    let receipt = fs::read_dir(&runs).unwrap().next().unwrap().unwrap().path();
    let mut data: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    data["prompt"] = json!("PROMPT_MARKER");
    data["credential"] = json!("SECRET_MARKER");
    data["reason"] = json!("BODY_MARKER");
    data["artifact_sha256"] = json!("BAD_MARKER");
    fs::write(&receipt, data.to_string()).unwrap();
    let output = f.mcp(vec![
        init.clone(),
        tool("abot_list", json!({})),
        tool("abot_show", json!({"id":"brief"})),
        tool("abot_runs", json!({"id":"brief"})),
        tool("abot_run", json!({})),
        tool("abot_show", json!({"id":"../MARKER"})),
        tool("abot_list", json!({"extra":"MARKER"})),
    ]);
    assert_eq!(
        output[1]["result"]["structuredContent"]["bots"],
        json!(["brief"])
    );
    assert_eq!(output[2]["result"]["structuredContent"]["confirmed"], true);
    let id = &output[3]["result"]["structuredContent"]["runs"][0]["run_id"];
    assert!(id.is_string());
    assert_eq!(output[4]["error"]["code"], -32602);
    assert_eq!(output[5]["result"]["isError"], true);
    assert_eq!(output[6]["error"]["code"], -32602);
    let logs = tool("abot_logs", json!({"run_id":id}));
    let answer = f.mcp(vec![init.clone(), logs.clone()]);
    assert_eq!(
        answer[1]["result"]["structuredContent"]["status"],
        "success"
    );
    assert_eq!(fs::read(&state).unwrap(), saved);
    assert_eq!(fs::read_dir(&runs).unwrap().count(), 1);
    fs::remove_file(&receipt).unwrap();
    symlink(f.root().join("SKILL.md"), &receipt).unwrap();
    let denied = f.mcp(vec![init, logs]);
    assert_eq!(denied[1]["result"]["isError"], true);
    f.launches(1);
}

#[test]
fn failed_runs_show_the_same_recovery_in_list_and_detail() {
    let f = Fixture::new();
    let runs = f.root().join(".abot/state/runs");
    fs::create_dir_all(&runs).unwrap();
    // Listings need receipts only.
    for name in [".abot/bots/brief.toml", "inputs/item", "SKILL.md"] {
        fs::remove_file(f.root().join(name)).unwrap();
    }
    let cases = [
        (
            json!({"status":"failed","reason":"interrupted","paused":true}),
            json!({"interrupted":true,"paused":true}),
        ),
        (
            json!({"status":"failed","reason":"interrupted","paused":false}),
            json!({"interrupted":true,"paused":false}),
        ),
        (
            json!({"status":"failed","reason":"timeout","paused":false}),
            json!({"interrupted":false,"paused":false}),
        ),
        (
            json!({"status":"failed","paused":true}),
            json!({"interrupted":null,"paused":true}),
        ),
        (
            json!({"status":"failed","reason":"interrupted /tmp/REASON_MARKER","paused":true}),
            json!({"interrupted":null,"paused":true}),
        ),
        (
            json!({"status":"failed","reason":"interrupted"}),
            json!({"interrupted":true,"paused":null}),
        ),
        (json!({"status":"success"}), Value::Null),
        (json!({"status":"skipped","reason":"paused"}), Value::Null),
    ];
    for (i, (receipt, _)) in cases.iter().enumerate() {
        let mut receipt = receipt.clone();
        receipt["bot"] = json!("brief");
        receipt["at"] = json!(i);
        receipt["elapsed_ms"] = json!(1);
        fs::write(runs.join(format!("{i}.json")), receipt.to_string()).unwrap();
    }
    let snapshot = || {
        let mut files: Vec<_> = fs::read_dir(&runs)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                (fs::read(&path).unwrap(), modified, path)
            })
            .collect();
        files.sort();
        files
    };
    let before = snapshot();

    // Fixture::mcp also rejects any output that contains a marker.
    let list = f.mcp(vec![tool("abot_runs", json!({}))]);
    let rows = list[0]["result"]["structuredContent"]["runs"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), cases.len());
    for (row, (receipt, expected)) in rows.iter().rev().zip(&cases) {
        let detail = f.mcp(vec![tool("abot_logs", json!({"run_id":row["run_id"]}))]);
        let detail = &detail[0]["result"]["structuredContent"];
        for view in [row, detail] {
            assert_eq!(view["status"], receipt["status"], "{view}");
            let recovery = (!expected.is_null()).then_some(expected);
            assert_eq!(view.get("recovery"), recovery, "{view}");
        }
    }
    assert_eq!(snapshot(), before);
    assert!(!f.root().join(".abot/state/brief.json").exists());
    f.launches(0);
}

struct Count(Cell<u32>);
impl Runner for Count {
    fn complete(&self, _: Request<'_>) -> Result<String> {
        self.0.set(self.0.get() + 1);
        Ok("synthetic".into())
    }
}

#[test]
fn t3_utc_rollback_does_not_restore_attempts() {
    let f = Fixture::new();
    f.write(
        ".abot/bots/brief.toml",
        &SPEC.replace("day = 10", "day = 1"),
    );
    f.enable();
    let count = Count(Cell::new(0));
    let run = |now| Bot::run(f.root(), "brief", now, &count).unwrap().outcome;
    assert!(matches!(run(86401), Outcome::Success { .. }));
    f.write("inputs/item", "changed");
    for now in [86402, 86399, 86403] {
        assert!(matches!(run(now), Outcome::Skipped { reason: "quota" }));
    }
    assert_eq!(count.0.get(), 1);
    assert!(matches!(run(172800), Outcome::Success { .. }));
    assert_eq!(count.0.get(), 2);
}

#[test]
fn t3_invalid_argument_is_actionable_and_private() {
    let f = Fixture::new();
    let mut bytes = b"SECRET_MARKER".to_vec();
    bytes.push(255);
    let out = f
        .command()
        .arg("run")
        .arg(OsStr::from_bytes(&bytes))
        .output()
        .unwrap();
    assert!(out.stdout.is_empty());
    let error: Value = serde_json::from_slice(&checked(out, 2)).unwrap();
    assert_eq!(error["reason"], "non_utf8_argument");
    assert!(error["next"].as_str().unwrap().contains("UTF-8"));
    assert!(!f.root().join(".abot/state").exists());
}

#[test]
fn t1_agent_path_violation_pauses_without_starting_host() {
    let f = Fixture::new();
    f.profile("claude", HOSTS[0].1, true, "success");
    f.enable();
    let outside = tempfile::tempdir().unwrap();
    let out = f.root().join("out");
    symlink(outside.path(), &out).unwrap();
    assert_eq!(f.run(1)["reason"], "path_violation");
    fs::remove_file(out).unwrap();
    assert_eq!(f.run(0)["reason"], "paused");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    f.launches(0);
}

fn raw_mcp(f: &Fixture, lines: &[impl AsRef<str> + Sync]) -> Vec<Value> {
    let mut child = f
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Drain replies while sending the batch. Either pipe can fill first.
    let data = std::thread::scope(|scope| {
        scope.spawn(move || {
            for line in lines {
                writeln!(stdin, "{}", line.as_ref()).unwrap();
            }
        });
        checked(child.wait_with_output().unwrap(), 0)
    });
    serde_json::Deserializer::from_slice(&data)
        .into_iter::<Value>()
        .map(|v| v.unwrap())
        .collect()
}

#[test]
fn t8_ac1_invalid_requests_without_id_are_rejected_notifications_stay_silent() {
    let f = Fixture::new();
    f.profile("claude", HOSTS[0].1, true, "success");
    let invalid = [
        "{}",
        "[]",
        "42",
        "\"MARKER\"",
        "null",
        r#"{"jsonrpc":"2.0"}"#,
        r#"{"jsonrpc":"2.0","method":7}"#,
        r#"{"jsonrpc":"2.0","method":null}"#,
        r#"{"jsonrpc":"1.0","method":"notifications/initialized"}"#,
        r#"{"method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":7}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":"x"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":null}"#,
    ];
    let mut lines = vec![r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#];
    for bad in invalid {
        lines.push(bad);
        lines.push(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        lines.push(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        );
    }
    lines.push(r#"{"jsonrpc":"2.0","id":"after","method":"ping"}"#);
    let replies = raw_mcp(&f, &lines);
    assert_eq!(replies.len(), invalid.len() + 2, "{replies:?}");
    assert_eq!(replies[0], json!({"jsonrpc":"2.0","id":1,"result":{}}));
    for reply in &replies[1..=invalid.len()] {
        assert_eq!(
            reply,
            &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}})
        );
    }
    assert_eq!(
        replies[invalid.len() + 1],
        json!({"jsonrpc":"2.0","id":"after","result":{}})
    );
    // Existing parse and size checks are preserved, and serving continues.
    let big = format!(
        r#"{{"jsonrpc":"2.0","method":"ping","pad":"{}"}}"#,
        "x".repeat(70_000)
    );
    let replies = raw_mcp(
        &f,
        &[
            "{not json",
            &big,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        ],
    );
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(replies[1]["id"], Value::Null);
    assert_eq!(replies[2], json!({"jsonrpc":"2.0","id":2,"result":{}}));
}

#[test]
fn t8_ac2_codex_marker_matches_host_contract_without_leaking() {
    let f = Fixture::new();
    f.profile("codex", "CODEX_THREAD_ID = '스레드-b2'", true, "success");
    f.enable();
    assert_eq!(f.run(0)["status"], "success");
    for entry in fs::read_dir(f.root().join(".abot/state/runs")).unwrap() {
        clean(&fs::read(entry.unwrap().path()).unwrap());
    }
    f.launches(1);
    for (host, _) in HOSTS {
        for bad in [
            "CODEX_THREAD_ID = ''",
            "CODEX_THREAD_ID = '스레드 b2'",
            "CODEX_THREAD_ID = '스레드\u{3000}b2'",
            "CODEX_THREAD_ID = '스레드\tb2'",
            "CODEX_THREAD_ID = '스레드\u{feff}b2'",
            "CLAUDECODE = '1'\nCODEX_THREAD_ID = '스레드-b2'",
            "CLAUDECODE = '스레드'",
        ] {
            let f = Fixture::new();
            f.profile(host, bad, true, "success");
            f.enable();
            assert_eq!(f.run(1)["reason"], "attribution_required", "{host} {bad}");
            f.launches(0);
        }
    }
}

#[test]
fn agent_preflight_refuses_before_prompt_or_request() {
    for (case, reason, resolved, probed) in [
        ("public", "invalid_profile", false, false),
        ("mapped", "invalid_profile", false, false),
        ("zone", "invalid_profile", false, false),
        ("relative", "invalid_profile", true, false),
        ("writable", "invalid_profile", true, false),
        ("non-executable", "invalid_profile", true, false),
        ("directory", "invalid_profile", true, false),
        ("version", "host_version_mismatch", true, true),
        ("missing", "credential_unavailable", true, true),
        ("unsafe", "credential_unavailable", true, true),
        ("link", "credential_unavailable", true, true),
        ("unset", "credential_unavailable", true, true),
    ] {
        let f = Fixture::new();
        f.enable();
        let stub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        stub.set_nonblocking(true).unwrap();
        let bin = f.root().join(BIN);
        let host = bin.join("fake-claude");
        let key = f.root().join("synthetic-key-file");
        let mut profile = fixtures::profile(f.root(), "claude", HOSTS[0].1, true);
        let address = match case {
            "public" => "203.0.113.1:80".to_owned(),
            "mapped" => "[::ffff:203.0.113.1]:80".to_owned(),
            "zone" => "[fd00::1%3]:80".to_owned(),
            _ => stub.local_addr().unwrap().to_string(),
        };
        profile = profile.replace("127.0.0.1:9876", &address);
        match case {
            "relative" => profile = profile.replace(host.to_str().unwrap(), "fake-claude"),
            "directory" => profile = profile.replace(host.to_str().unwrap(), bin.to_str().unwrap()),
            "writable" => fs::set_permissions(host, fs::Permissions::from_mode(0o720)).unwrap(),
            "non-executable" => {
                fs::set_permissions(host, fs::Permissions::from_mode(0o600)).unwrap()
            }
            "version" => {
                profile = profile.replace("2.1.358", "2.1.35");
                fs::remove_file(key).unwrap();
            }
            "missing" => fs::remove_file(key).unwrap(),
            "unsafe" => fs::set_permissions(key, fs::Permissions::from_mode(0o640)).unwrap(),
            "link" => {
                fs::rename(&key, bin.join("other")).unwrap();
                symlink(bin.join("other"), key).unwrap();
            }
            "unset" => {
                profile = profile
                    .lines()
                    .filter(|s| !s.starts_with("key_file"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            _ => {}
        }
        f.write("suite/abot/config.toml", &profile);
        let out = f.run_output();
        if reason == "invalid_profile" {
            assert_hint(
                &serde_json::from_slice(&out.stderr).unwrap(),
                &[
                    "address",
                    "loopback",
                    "private IPv4",
                    "unique local IPv6",
                    "zone",
                    "model",
                    "version",
                    "host",
                    "binary",
                    "owner",
                    "permissions",
                ],
            );
        }
        let receipt: Value = serde_json::from_slice(&checked(out, 1)).unwrap();
        assert_eq!(receipt["reason"], reason, "{case}");
        assert_eq!(f.root().join("resolver-calls").exists(), resolved, "{case}");
        assert_eq!(bin.join("probed").exists(), probed, "{case}");
        assert!(!bin.join("launches").exists());
        assert_eq!(
            stub.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn explicit_mcp_root_reads_the_workspace_from_another_directory() {
    let f = Fixture::new();
    let mut child = f
        .command()
        .current_dir(f.root().join(BIN))
        .args(["mcp", "--root"])
        .arg(f.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"abot_list"}});
    writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
    let reply: Value =
        serde_json::from_slice(&checked(child.wait_with_output().unwrap(), 0)).unwrap();
    assert_eq!(
        reply["result"]["structuredContent"]["bots"],
        json!(["brief"])
    );
}

#[test]
fn claude_events_require_a_connected_server_and_the_declared_tools() {
    for (mode, declared, reason) in [
        ("success", true, ""),
        ("success", false, ""),
        ("stream-max", true, ""),
        ("mcp-failed", true, "agent_failed"),
        ("mcp-pending", true, "agent_failed"),
        ("mcp-status", true, "agent_failed"),
        ("mcp-none", true, "agent_failed"),
        ("mcp-other", true, "agent_failed"),
        ("mcp-two", true, "agent_failed"),
        ("mcp-one", false, "agent_failed"),
        ("mcp-two", false, "agent_failed"),
        ("mcp-exhaust", true, "agent_failed"),
        ("tool-missing", true, "agent_failed"),
        ("tool-extra", true, "agent_failed"),
        ("tool-extra", false, "agent_failed"),
        ("init-missing", true, "agent_failed"),
        ("init-twice", true, "agent_failed"),
        ("result-missing", true, "agent_failed"),
        ("result-twice", true, "agent_failed"),
        ("result-early", true, "agent_failed"),
        ("result-cut", true, "agent_failed"),
        ("stream-over", true, "output_too_large"),
    ] {
        let f = Fixture::new();
        if !declared {
            f.write(
                ".abot/bots/brief.toml",
                &SPEC.replace("[\"abot_show\"]", "[]"),
            );
        }
        f.profile("claude", HOSTS[0].1, true, "success");
        f.enable();
        let checkpoint = || {
            let state = fs::read(f.root().join(".abot/state/brief.json")).unwrap();
            serde_json::from_slice::<Value>(&state).unwrap()["checkpoint"].clone()
        };
        assert_eq!(f.run(0)["status"], "success");
        let before = checkpoint();
        assert!(before.is_string());
        let artifact = f.root().join("out/brief.md");
        fs::remove_file(&artifact).unwrap();
        f.write("inputs/item", "INPUT_MARKER changed");
        f.write(&format!("{BIN}/mode"), &format!("{mode}\n"));
        let out = f.run_output();
        if reason == "agent_failed" {
            let diagnostic = serde_json::from_slice(&out.stderr).unwrap();
            assert_hint(&diagnostic, &["abot mcp"]);
        }
        let receipt: Value =
            serde_json::from_slice(&checked(out, i32::from(!reason.is_empty()))).unwrap();
        if reason.is_empty() {
            assert_eq!(receipt["status"], "success", "{mode}");
            assert_eq!(fs::read(&artifact).unwrap(), b"RESPONSE_MARKER");
            assert_ne!(checkpoint(), before);
        } else {
            assert_eq!(receipt["reason"], reason, "{mode} {declared}");
            assert!(!artifact.exists(), "{mode}");
            assert_eq!(checkpoint(), before, "{mode}");
        }
        let launches = fs::read_to_string(f.root().join(BIN).join("launches")).unwrap();
        assert_eq!(launches.lines().count(), 2, "{mode}");
        if let Some(size) = mode.strip_prefix("stream-") {
            let bytes = fs::read_to_string(f.root().join(BIN).join("bytes")).unwrap();
            let limit = 16 * 1024 * 1024;
            let expected = if size == "max" { limit } else { limit + 1 };
            assert_eq!(bytes.trim().parse(), Ok(expected), "{mode}");
        }
    }
}

#[test]
fn claude_success_requires_every_condition_and_keeps_diagnostics_private() {
    for (mode, reason) in [
        ("success", ""),
        ("exit", "agent_failed"),
        ("error", "agent_failed"),
        ("subtype", "agent_failed"),
        ("denial", "agent_failed"),
        ("blank", "agent_failed"),
        ("unauthorized", "agent_failed"),
        ("key", "invalid_output"),
        ("key-file", "invalid_output"),
        ("address", "invalid_output"),
        ("bare-ip", "invalid_output"),
        ("mapped-ip", "invalid_output"),
        // The size limit applies before the address check.
        ("long-address", "output_too_large"),
    ] {
        let f = Fixture::new();
        f.profile("claude", HOSTS[0].1, true, mode);
        f.enable();
        let out = f.run_output();
        if reason == "invalid_output" {
            assert_hint(
                &serde_json::from_slice(&out.stderr).unwrap(),
                &["configured key", "gateway address", "key file path"],
            );
        }
        let receipt: Value =
            serde_json::from_slice(&checked(out, i32::from(!reason.is_empty()))).unwrap();
        let artifact = f.root().join("out/brief.md");
        if reason.is_empty() {
            assert_eq!(receipt["status"], "success");
            assert_eq!(fs::read(artifact).unwrap(), b"RESPONSE_MARKER");
        } else {
            assert_eq!(receipt["reason"], reason, "{mode}");
            assert!(!artifact.exists());
        }
        f.launches(1);
        let mut dirs = vec![f.root().join(".abot/state")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                clean(path.file_name().unwrap().as_bytes());
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    clean(&fs::read(path).unwrap());
                }
            }
        }
        // Fixture::mcp checks both streams of every response.
        let replies = f.mcp(vec![
            tool("abot_list", json!({})),
            tool("abot_show", json!({"id":"brief"})),
            tool("abot_runs", json!({})),
        ]);
        let run = &replies[2]["result"]["structuredContent"]["runs"][0];
        let log = f.mcp(vec![tool("abot_logs", json!({"run_id":run["run_id"]}))]);
        assert_eq!(
            log[0]["result"]["structuredContent"]["status"],
            receipt["status"]
        );
    }
}

#[test]
fn codex_success_requires_every_condition_within_the_request_limit() {
    for (mode, reason) in [
        ("success", ""),
        ("no-call", ""),
        ("two-messages", ""),
        ("phased", ""),
        ("continued", ""),
        ("many-calls", ""),
        ("commentary", "agent_failed"),
        ("partial", "agent_failed"),
        ("no-newline", ""),
        ("exhaust", "turn_limit"),
        ("limit-quiet", "turn_limit"),
        ("limit-closed", "turn_limit"),
        ("limit-success", "turn_limit"),
        ("limit-failed", "turn_limit"),
        ("unknown", "agent_failed"),
        ("exit", "agent_failed"),
        ("failed", "agent_failed"),
        ("failed-zero", "agent_failed"),
        ("not-completed", "agent_failed"),
        ("completed-twice", "agent_failed"),
        ("completed-early", "agent_failed"),
        ("silent", "agent_failed"),
        ("blank", "agent_failed"),
        ("comment", "agent_failed"),
        ("pending", "agent_failed"),
        ("overlap", "agent_failed"),
        ("cut", "agent_failed"),
        ("key", "invalid_output"),
        ("key-file", "invalid_output"),
        ("address", "invalid_output"),
    ] {
        let f = Fixture::new();
        f.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("timeout_sec = 2", "timeout_sec = 15"),
        );
        f.profile("codex", HOSTS[1].1, true, mode);
        f.enable();
        let start = Instant::now();
        let receipt = f.run(i32::from(!reason.is_empty()));
        // The count stops a looping host long before the deadline.
        assert!(start.elapsed() < Duration::from_secs(8), "{mode}");
        let artifact = f.root().join("out/brief.md");
        if reason.is_empty() {
            assert_eq!(receipt["status"], "success", "{mode}");
            assert_eq!(fs::read(artifact).unwrap(), b"RESPONSE_MARKER");
        } else {
            assert_eq!(receipt["reason"], reason, "{mode}");
            assert!(!artifact.exists());
            let state = fs::read(f.root().join(".abot/state/brief.json")).unwrap();
            clean(&state);
            let state: Value = serde_json::from_slice(&state).unwrap();
            assert!(state["checkpoint"].is_null());
        }
        f.launches(1);
        for entry in fs::read_dir(f.root().join(".abot/state/runs")).unwrap() {
            clean(&fs::read(entry.unwrap().path()).unwrap());
        }
        // Fixture::mcp checks both streams of every response.
        f.mcp(vec![tool("abot_runs", json!({}))]);
    }
}

#[test]
fn codex_settings_hold_without_tools_and_with_a_hostile_model_name() {
    let f = Fixture::new();
    f.write(
        ".abot/bots/brief.toml",
        &SPEC.replace("[\"abot_show\"]", "[]"),
    );
    f.profile("codex", HOSTS[1].1, true, "success");
    let model = "a\"\n[features]\nshell_tool = true\n#";
    let config = f.root().join("suite/abot/config.toml");
    let profile = fs::read_to_string(&config)
        .unwrap()
        .replace("'synthetic'", &json!(model).to_string());
    fs::write(config, profile).unwrap();
    f.enable();
    assert_eq!(f.run(0)["status"], "success");
    let launches = fs::read_to_string(f.root().join(BIN).join("launches")).unwrap();
    let mut expected = codex_config(launches.split('|').nth(1).unwrap(), json!({}));
    expected["model"] = json!(model);
    assert_eq!(f.codex_config(), expected);
    let models = fs::read(f.root().join(BIN).join("models-copy")).unwrap();
    let models: Value = serde_json::from_slice(&models).unwrap();
    assert_eq!(models["models"].as_array().unwrap().len(), 1);
    assert_eq!(models["models"][0]["slug"], "abot-unused");
}

#[test]
fn codex_refuses_system_and_managed_settings_before_the_prompt() {
    for (mode, reason) in [
        ("managed-requirements", "agent_failed"),
        ("managed-system", "agent_failed"),
        ("managed-device", "agent_failed"),
        ("managed-two-users", "agent_failed"),
        ("managed-exit", "agent_failed"),
        ("managed-invalid", "agent_failed"),
        ("managed-error", "agent_failed"),
        ("managed-hang", "timeout"),
    ] {
        let f = Fixture::new();
        f.profile("codex", HOSTS[1].1, true, mode);
        f.enable();
        let out = f.run_output();
        if reason == "agent_failed" {
            assert_hint(
                &serde_json::from_slice(&out.stderr).unwrap(),
                &["managed settings", "/etc/codex/config.toml"],
            );
        }
        let receipt: Value = serde_json::from_slice(&checked(out, 1)).unwrap();
        assert_eq!(receipt["reason"], reason, "{mode}");
        assert!(!f.root().join(BIN).join("launches").exists());
    }
}

fn alive(pid: &str) -> bool {
    let out = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .unwrap();
    let stat = String::from_utf8(out.stdout).unwrap();
    !stat.trim().is_empty() && !stat.starts_with('Z')
}

/// Watch the host and its server while the parent still runs. Return when the
/// host was last seen alive and when the server was first seen gone.
fn watch(host: String, server: String) -> std::thread::JoinHandle<(Instant, Instant)> {
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut seen = start;
        loop {
            let now = Instant::now();
            if alive(&host) {
                seen = now;
            } else if !alive(&server) {
                return (seen, Instant::now());
            }
            assert!(start.elapsed() < Duration::from_secs(25), "still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

#[test]
fn codex_server_outside_the_host_group_ends_with_the_host() {
    for (mode, signal, reason, busy) in [
        ("success", None, "", false),
        ("exhaust", None, "turn_limit", false),
        ("exit", None, "agent_failed", false),
        ("timeout", None, "timeout", false),
        ("timeout", Some(Signal::TERM), "interrupted", false),
        ("timeout", Some(Signal::TERM), "interrupted", true),
        ("timeout", Some(Signal::KILL), "", false),
    ] {
        let f = Fixture::new();
        if busy {
            // The server reads all of these before it looks at its input again.
            let run = json!({"bot":"brief","at":1,"elapsed_ms":1,"status":"success"}).to_string();
            fs::create_dir_all(f.root().join(".abot/state/runs")).unwrap();
            for n in 0..5000 {
                f.write(&format!(".abot/state/runs/brief-1-{n}.json"), &run);
            }
            f.write(&format!("{BIN}/busy"), "");
        }
        let timeout = if signal.is_some() { 15 } else { 3 };
        f.write(
            ".abot/bots/brief.toml",
            &SPEC.replace("timeout_sec = 2", &format!("timeout_sec = {timeout}")),
        );
        f.profile("codex", HOSTS[1].1, true, mode);
        let bin = f.root().join(BIN);
        fs::write(bin.join("serve"), "").unwrap();
        f.enable();
        let mut child = f
            .command()
            .args(["run", "brief"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !bin.join("ready").exists() {
            assert!(child.try_wait().unwrap().is_none(), "{mode}");
            assert!(start.elapsed() < Duration::from_secs(5), "{mode}");
            std::thread::sleep(Duration::from_millis(5));
        }
        let server = fs::read_to_string(bin.join("server")).unwrap();
        let launches = fs::read_to_string(bin.join("launches")).unwrap();
        let mut host = launches.split('|');
        let pid = host.next().unwrap();
        let home = Path::new(host.next().unwrap());
        let watch = watch(pid.to_owned(), server.clone());
        if let Some(signal) = signal {
            assert!(alive(&server));
            if busy {
                // Only the ping has an answer, so the server is still reading.
                let replies = fs::read_to_string(home.join("replies")).unwrap();
                assert_eq!(replies.lines().count(), 1);
            }
            kill_process(Pid::from_child(&child), signal).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let ended = Instant::now();
        let (host_seen, server_gone) = watch.join().unwrap();
        let limit = Duration::from_secs(2);
        assert!(
            server_gone - host_seen < limit,
            "{mode} {signal:?}: the server outlived the host"
        );
        assert!(
            host_seen.saturating_duration_since(ended) < limit,
            "{mode} {signal:?}: the host outlived its parent"
        );
        if signal == Some(Signal::KILL) {
            assert!(out.stdout.is_empty());
            fs::remove_file(bin.join("serve")).unwrap();
            f.write(&format!("{BIN}/mode"), "success\n");
            // The guard holds the lock until the old group is stopped.
            let lock = fs::File::open(f.root().join(".abot/state/brief.lock")).unwrap();
            while lock.try_lock().is_err() {
                assert!(ended.elapsed() < Duration::from_secs(4));
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(lock);
            assert_eq!(f.run(0)["status"], "success");
        } else {
            let receipt = checked(out, i32::from(!reason.is_empty()));
            let receipt: Value = serde_json::from_slice(&receipt).unwrap();
            if reason.is_empty() {
                assert_eq!(receipt["status"], "success");
            } else {
                assert_eq!(receipt["reason"], reason, "{mode}");
            }
        }
        assert!(!home.exists(), "{mode} {signal:?}");
    }
}

#[test]
fn codex_version_must_match_before_the_key_is_read() {
    let f = Fixture::new();
    f.profile("codex", HOSTS[1].1, true, "success");
    let config = f.root().join("suite/abot/config.toml");
    let profile = fs::read_to_string(&config).unwrap();
    fs::write(config, profile.replace("0.180.0", "0.180")).unwrap();
    fs::remove_file(f.root().join("synthetic-key-file")).unwrap();
    f.enable();
    assert_eq!(f.run(1)["reason"], "host_version_mismatch");
    assert!(f.root().join(BIN).join("probed").exists());
    assert!(!f.root().join(BIN).join("launches").exists());
}

#[test]
fn interleaves_large_prompt_and_output_and_bounds_early_exit() {
    for (mode, reason) in [
        ("write-first", ""),
        ("no-read", "turn_limit"),
        ("blocked", "timeout"),
    ] {
        let f = Fixture::new();
        f.write(
            "inputs/item",
            &format!("{}INPUT_MARKER", "x".repeat(abot_core::MAX_INPUT - 40)),
        );
        f.profile("claude", HOSTS[0].1, true, mode);
        f.enable();
        let start = Instant::now();
        let receipt = f.run(i32::from(!reason.is_empty()));
        assert!(start.elapsed() < Duration::from_secs(8));
        if reason.is_empty() {
            assert_eq!(receipt["status"], "success");
        } else {
            assert_eq!(receipt["reason"], reason, "{mode}");
        }
        f.launches(1);
    }
}

#[test]
fn nonzero_resolver_cannot_supply_a_skill_even_with_valid_json() {
    let f = Fixture::new();
    f.profile("claude", HOSTS[0].1, true, "success");
    f.executable(
        "askill",
        r#"#!/bin/sh
printf '{"skillMd":"%s/SKILL.md"}' "$PWD"
exit 1
"#,
    );
    f.enable();
    assert_eq!(f.run(1)["reason"], "skill_unavailable");
    assert!(!f.root().join(BIN).join("probed").exists());
}

#[test]
fn resolves_the_installer_link_once_for_both_launches() {
    let f = Fixture::new();
    let bin = f.root().join(BIN);
    symlink("fake-claude", bin.join("installed")).unwrap();
    let script = include_str!("fixtures/host.sh")
        .replace(": > \"$bin/probed\"", "/bin/rm \"$bin/installed\"");
    f.executable("fake-claude", &script);
    let profile =
        fixtures::profile(f.root(), "claude", HOSTS[0].1, true).replace("fake-claude", "installed");
    f.write("suite/abot/config.toml", &profile);
    f.write(&format!("{BIN}/mode"), "success\n");
    f.enable();
    assert_eq!(f.run(0)["status"], "success");
    assert!(!bin.join("installed").exists());
    f.launches(1);
}

#[test]
fn gateway_prefix_in_other_addresses_is_not_a_secret() {
    let f = Fixture::new();
    f.profile("claude", HOSTS[0].1, true, "other-hosts");
    f.enable();
    assert_eq!(f.run(0)["status"], "success");
    assert_eq!(
        fs::read_to_string(f.root().join("out/brief.md")).unwrap(),
        "127.0.0.10, 127.0.0.123:9876 and ::ffff:7f00:10:9876"
    );
}
