mod fixtures;
use abot_core::{Bot, Outcome, Request, Runner, digest};
use abot_runners::OfflineRunner;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = "suite/abot/fixtures";
const RUNS: &str = ".abot/state/runs";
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
read_paths = ["inputs"]
write_paths = ["out"]
[limits]
max_turns = 2
timeout_sec = 5
max_runs_per_day = 4
cooldown_sec = 0
pause_after_failures = 2
"#;

fn fixture(spec: &str) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dir in [".abot/bots", "inputs", BIN] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join(".abot/bots/brief.toml"), spec).unwrap();
    let bot = Bot::load(root, "brief").unwrap();
    bot.enable(bot.fingerprint()).unwrap();
    temp
}

fn executable(path: PathBuf, script: &str) {
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn resolver(bin: &Path) {
    fs::write(bin.join("SKILL.md"), "SKILL_MARKER").unwrap();
    executable(
        bin.join("askill"),
        r#"#!/bin/sh
dir=${0%/*}
echo "$$" > "$dir/resolver-pid"
printf '{"skillMd":"%s/SKILL.md"}' "$dir"
"#,
    );
}

fn agent(root: &Path, host: &str) {
    let bin = root.join(BIN);
    let (script, marker) = if host == "codex" {
        (
            include_str!("fixtures/codex.sh"),
            "CODEX_THREAD_ID = 'fixture-b2'",
        )
    } else {
        (include_str!("fixtures/host.sh"), "CLAUDECODE = '1'")
    };
    executable(bin.join(format!("fake-{host}")), script);
    fs::write(bin.join("mode"), "success\n").unwrap();
    fs::write(
        root.join("suite/abot/config.toml"),
        fixtures::profile(root, host, marker, true),
    )
    .unwrap();
}

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_abot"));
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", root.join(BIN))
        .env("ASUITE_HOME", root.join("suite"));
    cmd
}

fn checked(out: Output, code: i32) -> Value {
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("MARKER"));
    }
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    serde_json::from_slice(if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    })
    .unwrap()
}

fn mcp(root: &Path, name: &str, args: Value) -> Value {
    let mut child = cli(root)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
    writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
    let response = checked(child.wait_with_output().unwrap(), 0);
    response["result"]["structuredContent"].clone()
}

fn only_receipt(root: &Path) -> PathBuf {
    let files: Vec<_> = fs::read_dir(root.join(RUNS)).unwrap().collect();
    assert_eq!(files.len(), 1);
    files[0].as_ref().unwrap().path()
}

#[test]
fn t1_snapshot_items_and_private_output() {
    let temp = fixture(&SPEC.replace(r#"["inputs"]"#, r#"["inputs", "single_MARKER", "more"]"#));
    let root = temp.path();
    for dir in ["inputs/team_MARKER/sub", "inputs/empty", "more"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for path in [
        "inputs/team_MARKER/a",
        "inputs/team_MARKER/sub/b",
        "inputs/z_MARKER",
        "single_MARKER",
        "more/file_MARKER",
    ] {
        fs::write(root.join(path), "INPUT_MARKER").unwrap();
    }
    resolver(&root.join(BIN));
    agent(root, "codex");
    let response = checked(cli(root).args(["run", "brief"]).output().unwrap(), 0);
    assert_eq!(response["status"], "success");
    assert!(response.get("items").is_none());
    let receipt: Value = serde_json::from_slice(&fs::read(only_receipt(root)).unwrap()).unwrap();
    assert_eq!(
        receipt["items"],
        json!([
            "inputs/team_MARKER",
            "inputs/z_MARKER",
            "more/file_MARKER",
            "single_MARKER"
        ])
    );
    assert_eq!(
        mcp(root, "abot_runs", json!({}))["runs"][0]["status"],
        "success"
    );
    let skipped = checked(cli(root).args(["run", "brief"]).output().unwrap(), 0);
    assert_eq!(skipped["reason"], "unchanged");
    assert!(skipped.get("items").is_none());
}

struct ChangeInput<'a>(&'a Path);
impl Runner for ChangeInput<'_> {
    fn complete(&self, request: Request<'_>) -> abot_core::Result<String> {
        assert_eq!(request.input, r#"{"inputs/first_MARKER":"body"}"#);
        fs::rename(
            self.0.join("inputs/first_MARKER"),
            self.0.join("inputs/second_MARKER"),
        )
        .unwrap();
        Ok("result".into())
    }
}

#[test]
fn t1_receipt_uses_the_checkpoint_snapshot() {
    let temp = fixture(SPEC);
    let root = temp.path();
    fs::write(root.join("inputs/first_MARKER"), "body").unwrap();
    Bot::run(root, "brief", 0, &ChangeInput(root)).unwrap();
    let receipt: Value = serde_json::from_slice(&fs::read(only_receipt(root)).unwrap()).unwrap();
    assert_eq!(receipt["items"], json!(["inputs/first_MARKER"]));
    assert_eq!(
        receipt["checkpoint"],
        digest(br#"{"inputs/first_MARKER":"body"}"#)
    );
}

#[test]
fn t1_mcp_reads_maximum_and_legacy_receipts() {
    let temp = fixture(SPEC);
    let root = temp.path();
    let file = root.join(RUNS).join("fixture.json");
    // Exercise the escaped upper bound without depending on OS path limits.
    let items: Vec<_> = (0..1024)
        .map(|n| format!("{n:04}MARKER{}", "\"".repeat(1014)))
        .collect();
    let mut receipt = json!({"bot":"brief","at":0,"elapsed_ms":1,"status":"success",
        "checkpoint":digest(b"fixture"),"artifact_sha256":null,"items":items});
    for legacy in [false, true] {
        if legacy {
            receipt.as_object_mut().unwrap().remove("items");
        }
        fs::write(&file, receipt.to_string()).unwrap();
        let data = mcp(root, "abot_runs", json!({"id":"brief"}));
        let row = &data["runs"][0];
        assert_eq!(row["status"], "success");
        let log = mcp(root, "abot_logs", json!({"run_id":row["run_id"]}));
        assert_eq!(log["elapsed_ms"], 1);
    }
}

// Run with an isolated resolver on PATH without changing the test process's environment.
#[test]
fn t2_seven_days_across_all_adapters() {
    if std::env::var_os("ABOT_TEST_REPLAY").is_none() {
        let bin = tempfile::tempdir().unwrap();
        resolver(bin.path());
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "t2_seven_days_across_all_adapters",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", bin.path())
            .env("ABOT_TEST_REPLAY", bin.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    for host in ["chat", "claude", "codex"] {
        replay(host);
    }
}

const DATES: [&str; 7] = [
    "2024-02-27",
    "2024-02-28",
    "2024-02-29",
    "2024-03-01",
    "2024-03-02",
    "2024-03-03",
    "2024-03-04",
];
const START: u64 = 1_708_992_000;

fn stub(config: &Path) -> std::thread::JoinHandle<()> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        config,
        format!(
            "[profiles.batch]\naddress = '{}'\nmodel = 'synthetic'\non_prem = true\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut size = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                size = n.parse().unwrap();
            }
        }
        let mut body = vec![0; size];
        reader.read_exact(&mut body).unwrap();
        assert!(String::from_utf8(body).unwrap().contains("INPUT_MARKER"));
        let reply = r#"{"choices":[{"message":{"role":"assistant","content":"summary"},"finish_reason":"stop"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
    })
}

fn gone(pid: &str) {
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
}

fn replay(host: &str) {
    let chat = host == "chat";
    let spec = if chat {
        SPEC.replace("agent", "chat")
            .replace("pii = false", "pii = true")
    } else {
        SPEC.into()
    };
    let temp = fixture(&spec);
    let root = temp.path();
    if !chat {
        agent(root, host);
    }
    let runner = OfflineRunner {
        config: root.join("suite/abot/config.toml"),
    };
    let resolver_pid =
        PathBuf::from(std::env::var_os("ABOT_TEST_REPLAY").unwrap()).join("resolver-pid");
    let launches = root.join(BIN).join("launches");
    let mut rows = Vec::new();
    for (i, date) in DATES.iter().enumerate() {
        let mut items = Vec::new();
        let midnight = START + i as u64 * 86400;
        // Two different snapshots one minute either side of UTC midnight on leap day.
        let times = if i == 2 {
            vec![midnight - 60, midnight + 60]
        } else {
            vec![midnight]
        };
        for at in times {
            if i == 1 {
                let receipt = Bot::run(root, "brief", at, &runner).unwrap();
                assert!(matches!(
                    receipt.outcome,
                    Outcome::Skipped { reason: "empty" }
                ));
                assert!(!resolver_pid.exists() && !launches.exists());
                continue;
            }
            let item = format!("inputs/id_MARKER_{at}");
            fs::write(root.join(&item), "INPUT_MARKER").unwrap();
            let server = chat.then(|| stub(&runner.config));
            let receipt = Bot::run(root, "brief", at, &runner).unwrap();
            assert!(matches!(receipt.outcome, Outcome::Success { .. }));
            assert!(root.join("out/brief.md").is_file());
            gone(&fs::read_to_string(&resolver_pid).unwrap());
            fs::remove_file(&resolver_pid).unwrap();
            if let Some(server) = server {
                server.join().unwrap();
            } else {
                let log = fs::read_to_string(&launches).unwrap();
                assert_eq!(log.lines().count(), 1);
                for line in log.lines() {
                    let mut fields = line.split('|');
                    gone(fields.next().unwrap());
                    assert!(!Path::new(fields.next().unwrap()).exists());
                }
                fs::remove_file(&launches).unwrap();
            }
            fs::remove_file(root.join(&item)).unwrap();
            items.push(item);
        }
        rows.push(json!({"date":date,"items":items,"artifacts":u8::from(!items.is_empty())}));
    }
    write_reference(root, &rows);
    let report = compare(root, "reference.jsonl", "+09:00", 0);
    let days = report["days"].as_array().unwrap();
    assert_eq!(days.len(), 7);
    for (day, row) in days.iter().zip(rows) {
        assert_eq!(day["date"], row["date"]);
        assert_eq!(day["match"], true);
        assert_eq!(day["matched"], row["items"].as_array().unwrap().len());
        assert_eq!(day["missing"], 0);
        assert_eq!(day["extra"], 0);
        assert_eq!(day["reference_artifacts"], row["artifacts"]);
        assert_eq!(day["actual_artifacts"], row["artifacts"]);
    }
}

fn write_reference(root: &Path, rows: &[Value]) {
    let text = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("reference.jsonl"), text).unwrap();
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut listing = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let hash = if kind.is_dir() {
                pending.push(path.clone());
                "dir".into()
            } else if kind.is_symlink() {
                format!("link {:?}", fs::read_link(&path).unwrap())
            } else {
                digest(&fs::read(&path).unwrap())
            };
            listing.insert(path, hash);
        }
    }
    listing
}

fn compare(root: &Path, file: &str, offset: &str, code: i32) -> Value {
    let before = snapshot(root);
    let result = checked(
        cli(root)
            .args([
                "compare",
                "brief",
                "--reference",
                file,
                "--utc-offset",
                offset,
            ])
            .output()
            .unwrap(),
        code,
    );
    assert_eq!(before, snapshot(root));
    result
}

fn save_run(root: &Path, name: &str, at: u64, status: &str) -> PathBuf {
    let file = root.join(RUNS).join(format!("{name}.json"));
    let mut run = json!({"bot":"brief","at":at,"elapsed_ms":1,"status":status});
    if status == "success" {
        run["items"] = json!(["inputs/id_MARKER"]);
        run["checkpoint"] = json!(digest(b"fixture"));
        run["artifact_sha256"] = json!(digest(b"result"));
    } else {
        run["reason"] = json!(if status == "failed" {
            "timeout"
        } else {
            "unchanged"
        });
    }
    fs::write(&file, run.to_string()).unwrap();
    file
}

#[test]
fn t3_one_bad_day_isolated_without_writes() {
    let temp = fixture(SPEC);
    let root = temp.path();
    let rows: Vec<_> = DATES
        .iter()
        .enumerate()
        .map(|(i, date)| {
            save_run(root, date, START + i as u64 * 86400, "success");
            json!({"date":date,"items":["inputs/id_MARKER"],"artifacts":1})
        })
        .collect();
    // A reader must still work while the bot lock is held.
    let lock = fs::File::create(root.join(".abot/state/brief.lock")).unwrap();
    lock.try_lock().unwrap();
    write_reference(root, &rows);
    compare(root, "reference.jsonl", "+00:00", 0);
    for case in ["missing", "extra", "artifacts", "unlisted", "legacy"] {
        let mut changed = rows.clone();
        match case {
            "missing" => changed[2]["items"] = json!(["inputs/id_MARKER", "inputs/missing_MARKER"]),
            "extra" => changed[2]["items"] = json!([]),
            "artifacts" => changed[2]["artifacts"] = json!(2),
            "unlisted" => {
                changed.remove(2);
            }
            "legacy" => {
                let file = root.join(RUNS).join(format!("{}.json", DATES[2]));
                let mut old: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                old.as_object_mut().unwrap().remove("items");
                fs::write(file, old.to_string()).unwrap();
            }
            _ => unreachable!(),
        }
        write_reference(root, &changed);
        let report = compare(root, "reference.jsonl", "+00:00", 1);
        let days = report["days"].as_array().unwrap();
        assert_eq!(days.len(), 7);
        for (i, day) in days.iter().enumerate() {
            assert_eq!(day["date"], DATES[i]);
            assert_eq!(day["match"], i != 2, "{case}");
        }
        let day = &days[2];
        match case {
            "missing" | "extra" => assert_eq!(day[case], 1),
            "artifacts" => {
                assert_eq!(day["reference_artifacts"], 2);
                assert_eq!(day["actual_artifacts"], 1);
            }
            "unlisted" => assert_eq!(day["reason"], "unlisted_day"),
            "legacy" => {
                assert_eq!(day["reason"], "unusable_receipt");
                assert!(day["matched"].is_null());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn t3_only_successes_count_and_history_is_not_truncated() {
    let temp = fixture(SPEC);
    let root = temp.path();
    save_run(root, "first", START + 60, "success");
    save_run(root, "duplicate", START + 61, "success");
    save_run(root, "outside", START - 86400, "success");
    for n in 0..101 {
        save_run(root, &format!("skip{n}"), START + 86400 + n, "skipped");
    }
    save_run(root, "failure", START + 86400, "failed");
    let first = json!({"date":"2024-02-26","items":["inputs/id_MARKER"],"artifacts":1});
    let last = json!({"date":"2024-02-28","items":[],"artifacts":0});
    write_reference(root, &[first.clone(), last.clone()]);
    let report = compare(root, "reference.jsonl", "-00:30", 0);
    assert_eq!(report["days"].as_array().unwrap().len(), 2);
    assert_eq!(report["days"][0]["matched"], 1);
    write_reference(
        root,
        &[
            first,
            json!({"date":"2024-02-27","items":["inputs/id_MARKER"],"artifacts":0}),
            last,
        ],
    );
    let report = compare(root, "reference.jsonl", "-00:30", 1);
    assert_eq!(report["days"][1]["missing"], 1);
}

#[test]
fn t3_refuse_bad_references_offsets_and_links() {
    let temp = fixture(SPEC);
    let root = temp.path();
    let row = json!({"date":"2024-02-29","items":[],"artifacts":0});
    for text in [
        String::new(),
        format!("{row}\n{row}"),
        format!("{row}\n\n"),
        row.to_string().replace("2024", "2023"),
        row.to_string().replace("02-29", "13-01"),
        r#"{"date":"2024-02-29","items":"id_MARKER","artifacts":0}"#.into(),
        r#"["2024-02-29",[],0]"#.into(),
        "malformed_MARKER".into(),
    ] {
        fs::write(root.join("reference.jsonl"), text).unwrap();
        assert_eq!(
            compare(root, "reference.jsonl", "+00:00", 1)["reason"],
            "invalid_reference"
        );
    }
    write_reference(root, &[row]);
    for offset in ["00:00", "+24:00", "-12:60", "+1:02", "-00:0a", "MARKER"] {
        assert_eq!(
            compare(root, "reference.jsonl", offset, 2)["reason"],
            "invalid_offset"
        );
    }
    symlink("reference.jsonl", root.join("link_MARKER")).unwrap();
    for path in [
        "link_MARKER",
        "../outside_MARKER",
        ".hidden_MARKER",
        "/absolute_MARKER",
    ] {
        assert_eq!(compare(root, path, "+00:00", 1)["reason"], "path_violation");
    }
    symlink(
        root.join("reference.jsonl"),
        root.join(RUNS).join("bad_MARKER.json"),
    )
    .unwrap();
    assert_eq!(
        compare(root, "reference.jsonl", "+00:00", 1)["reason"],
        "path_violation"
    );
}

#[test]
fn t3_empty_day_needs_no_state_and_reference_is_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_reference(
        root,
        &[json!({"date":"2024-03-01","items":[],"artifacts":0})],
    );
    compare(root, "reference.jsonl", "+00:00", 0);
    assert!(!root.join(".abot").exists());
    let file = root.join("reference.jsonl");
    let mut data = fs::read(&file).unwrap();
    data.resize(16 * 1024 * 1024 + 1, b' ');
    fs::write(file, data).unwrap();
    assert_eq!(
        compare(root, "reference.jsonl", "+00:00", 1)["reason"],
        "invalid_reference"
    );
}
