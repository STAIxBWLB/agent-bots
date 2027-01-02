mod fixtures;
use abot_core::{Bot, status};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = "suite/abot/fixtures";
const STATE: &str = ".abot/state/brief.json";
const DECL: &str = ".abot/bots/brief.toml";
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

// Like interrupt.rs, signal readiness after the host has read the private input.
// The resolver and host can both block, and every sleep has a finite lifetime.
const HOST: &str = r#"#!/bin/sh
set -eu
dir=${0%/*}
if test "$1" = --version; then
    test "$#" = 1
    test -z "${ANTHROPIC_AUTH_TOKEN-}${ANTHROPIC_BASE_URL-}${TEST_SECRET-}${CLAUDECODE-}${HOME-}"
    echo '2.1.358 (Claude Code)'
    exit
fi
read -r mode < "$dir/mode"
case "$0" in
    */askill)
        if [ "$mode" != resolver ]; then
            printf '{"skillMd":"%s/SKILL.md"}' "$PWD"
            exit
        fi ;;
    *)
        test -s host.json && test ! -e input.json && /usr/bin/grep -q SKILL_MARKER
        echo "$HOME" >> "$dir/launches"
        if [ "$mode" = path_cleanup ]; then
            root="$dir/../../.."
            /bin/mv "$root/out" "$root/saved"
            /bin/ln -s saved "$root/out"
            /bin/mkdir blocked
            : > blocked/item
            /bin/chmod 0500 blocked
            echo '{"type":"system","subtype":"init","mcp_servers":[],"tools":[]}'
            echo '{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"REPLY_MARKER"}'
            exit
        fi
        if [ "$mode" = retry ]; then
            if [ -f "$dir/previous" ]; then
                read -r group < "$dir/previous"
                /bin/ps -axo pgid=,stat= | /usr/bin/awk -v old="$group" '$1 == old && $2 !~ /^Z/ {exit 1}'
            fi
            echo '{"type":"system","subtype":"init","mcp_servers":[],"tools":[]}'
            echo '{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"REPLY_MARKER"}'
            exit
        fi ;;
esac
trap '' TERM
if [ "$mode" = closed ]; then exec 1>&-; fi
/bin/sleep 8 >/dev/null &
: > "$dir/ready"
case "$mode" in
    fork)
        n=0
        while [ "$n" -lt 300 ]; do
            /bin/sleep 0.01 & wait "$!"
            n=$((n+1))
        done ;;
    normal|fail)
        n=0
        while [ ! -f "$dir/go" ] && [ "$n" -lt 300 ]; do
            /bin/sleep 0.01
            n=$((n+1))
        done
        [ "$mode" = normal ] || exit 1
        echo '{"type":"system","subtype":"init","mcp_servers":[],"tools":[]}'
        echo '{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"REPLY_MARKER"}' ;;
    *) exec /bin/sleep 8 ;;
esac
"#;

struct Fixture(TempDir, TempDir);

impl Fixture {
    fn new(mode: &str, spec: &str) -> Self {
        Self::with_host("claude", mode, spec)
    }

    fn with_host(host: &str, mode: &str, spec: &str) -> Self {
        let f = Self(tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = f.root();
        let bin = root.join(BIN);
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(root.join(".abot/bots")).unwrap();
        fs::write(root.join(DECL), spec).unwrap();
        fs::write(root.join("item"), "INPUT_MARKER").unwrap();
        fs::write(root.join("SKILL.md"), "SKILL_MARKER").unwrap();
        let (marker, script) = if host == "codex" {
            ("CODEX_THREAD_ID = 'fixture'", fixtures::codex_script(HOST))
        } else {
            ("CLAUDECODE = '1'", HOST.to_owned())
        };
        let profile = fixtures::profile(root, host, marker, true);
        fs::write(root.join("suite/abot/config.toml"), profile).unwrap();
        for name in ["askill", &format!("fake-{host}")] {
            let file = bin.join(name);
            fs::write(&file, &script).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        f.mode(mode);
        f.bot().enable(f.bot().fingerprint()).unwrap();
        f
    }

    fn root(&self) -> &Path {
        self.0.path()
    }
    fn bot(&self) -> Bot {
        Bot::load(self.root(), "brief").unwrap()
    }
    fn mode(&self, mode: &str) {
        fs::write(self.root().join(BIN).join("mode"), format!("{mode}\n")).unwrap();
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root().join(STATE)).unwrap()).unwrap()
    }
    fn home(&self) -> PathBuf {
        PathBuf::from(self.state()["private_dir"].as_str().unwrap())
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_abot"));
        cmd.current_dir(self.root())
            .env_clear()
            .env("PATH", self.root().join(BIN))
            .env("ASUITE_HOME", self.root().join("suite"))
            .env("TMPDIR", self.1.path())
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
    fn run(&self, code: i32) -> Value {
        checked(
            self.command().args(["run", "brief"]).output().unwrap(),
            code,
        )
    }
    fn enable(&self, confirm: &str, code: i32) -> Value {
        checked(
            self.command()
                .args(["enable", "brief", "--confirm", confirm])
                .output()
                .unwrap(),
            code,
        )
    }
    fn start(&self) -> Running {
        let mut active = Running {
            child: Some(self.command().args(["run", "brief"]).spawn().unwrap()),
            groups: Vec::new(),
        };
        let start = Instant::now();
        while !self.root().join(BIN).join("ready").exists() {
            assert!(active.child.as_mut().unwrap().try_wait().unwrap().is_none());
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let pid = active.child.as_ref().unwrap().id();
        let mut children = Vec::new();
        for (child, parent, group) in processes() {
            if parent == pid {
                children.push(group);
                if child == group {
                    active.groups.push(group);
                }
            }
        }
        assert_eq!(active.groups.len(), 2);
        assert_eq!(children.len(), 3);
        active
            .groups
            .sort_by_key(|g| children.iter().filter(|x| *x == g).count());
        active
    }

    fn receipts(&self) -> Vec<Value> {
        fs::read_dir(self.root().join(".abot/state/runs"))
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|ext| ext != "json") {
                    return None;
                }
                let raw = fs::read(path).unwrap();
                clean(&raw);
                Some(serde_json::from_slice(&raw).unwrap())
            })
            .collect()
    }

    fn private_status(&self) {
        clean(&serde_json::to_vec(&status::show(self.root(), "brief").unwrap()).unwrap());
        let rows = status::runs(self.root(), Some("brief"), None).unwrap();
        clean(&serde_json::to_vec(&rows).unwrap());
        for row in rows["runs"].as_array().unwrap() {
            let log =
                status::runs(self.root(), None, Some(row["run_id"].as_str().unwrap())).unwrap();
            clean(&serde_json::to_vec(&log).unwrap());
        }
    }
}

fn clean(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    assert!(
        !text.contains("MARKER")
            && !text.contains("abot-brief-")
            && !text.contains(r#""private_dir":"#)
    );
}

fn checked(out: Output, code: i32) -> Value {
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

// Only follow groups directly observed under the disposable CLI. Linux may
// retain dead children as zombies until the system reaper collects them.
fn processes() -> Vec<(u32, u32, u32)> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,pgid=,stat="])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            let group = fields.next()?.parse().ok()?;
            (!fields.next()?.starts_with('Z')).then_some((pid, parent, group))
        })
        .collect()
}

struct Running {
    child: Option<Child>,
    groups: Vec<u32>,
}

impl Running {
    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(self.child.as_ref().unwrap()), signal).unwrap();
    }

    fn wait(&mut self) -> Output {
        self.child.take().unwrap().wait_with_output().unwrap()
    }

    fn gone(&mut self, start: Instant) {
        loop {
            // A slow `ps` on a busy computer must not count as slow cleanup.
            let begun = start.elapsed();
            if !processes()
                .iter()
                .any(|(_, _, group)| self.groups.contains(group))
            {
                break;
            }
            assert!(begun < Duration::from_secs(1), "live helper or descendant");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.groups.clear();
    }

    fn force(&mut self) {
        let start = Instant::now();
        self.signal(Signal::KILL);
        assert_eq!(self.wait().status.signal(), Some(Signal::KILL.as_raw()));
        self.gone(start);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        for group in &self.groups {
            if let Some(id) = Pid::from_raw(*group as i32) {
                let _ = kill_process_group(id, Signal::KILL);
            }
        }
    }
}

#[test]
fn t1_forced_kill_stops_hosts_descendants_and_resolver() {
    for (host, mode) in ["claude", "codex"]
        .into_iter()
        .flat_map(|host| ["ignore", "closed", "fork", "resolver"].map(|mode| (host, mode)))
    {
        let f = Fixture::with_host(host, mode, SPEC);
        let mut active = f.start();
        let home = f.home();
        assert_eq!(
            fs::metadata(&home).unwrap().permissions().mode() & 0o777,
            0o700
        );
        active.force();
        assert!(home.is_dir());
        if mode != "resolver" {
            let config = if host == "codex" {
                "config/config.toml"
            } else {
                "host.json"
            };
            assert!(home.join(config).is_file() && !home.join("input.json").exists());
        }
        assert!(f.receipts().is_empty());
        f.mode("retry");
        assert_eq!(f.run(0)["status"], "success");
        assert!(!home.exists());
        let receipts = f.receipts();
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            receipts
                .iter()
                .filter(|r| r["reason"] == "interrupted")
                .count(),
            1
        );
        assert!(f.state().get("private_dir").is_none());
    }
}

#[test]
fn t1_immediate_retry_never_overlaps_the_old_host_group() {
    let f = Fixture::new("ignore", SPEC);
    let mut active = f.start();
    fs::write(
        f.root().join(BIN).join("previous"),
        format!("{}\n", active.groups[1]),
    )
    .unwrap();
    f.mode("retry");
    let start = Instant::now();
    active.signal(Signal::KILL);
    assert_eq!(active.wait().status.signal(), Some(Signal::KILL.as_raw()));
    let retry = f.command().args(["run", "brief"]).output().unwrap();
    active.gone(start);
    if retry.status.code() == Some(75) {
        assert_eq!(checked(retry, 75)["reason"], "busy");
        assert_eq!(f.run(0)["status"], "success");
    } else {
        assert_eq!(checked(retry, 0)["status"], "success");
    }
}

#[test]
fn t1_normal_exits_reap_helpers_and_keep_private_data_local() {
    for (host, (mode, reason)) in ["claude", "codex"].into_iter().flat_map(|host| {
        [
            ("normal", ""),
            ("fail", "agent_failed"),
            ("timeout", "timeout"),
            ("fork", "interrupted"),
        ]
        .map(|case| (host, case))
    }) {
        let spec = if mode == "timeout" {
            SPEC.replace("timeout_sec = 10", "timeout_sec = 2")
        } else {
            SPEC.to_owned()
        };
        let f = Fixture::with_host(host, mode, &spec);
        let mut active = f.start();
        let home = f.home();
        f.private_status();
        if mode == "fork" {
            active.signal(Signal::TERM);
        } else {
            fs::write(f.root().join(BIN).join("go"), "").unwrap();
        }
        let out = active.wait();
        active.gone(Instant::now());
        let receipt = checked(out, i32::from(!reason.is_empty()));
        if reason.is_empty() {
            assert_eq!(receipt["status"], "success");
        } else {
            assert_eq!(receipt["reason"], reason);
        }
        assert!(!home.exists());
        assert!(f.state().get("private_dir").is_none());
        let mut saved = f.receipts();
        if reason.is_empty() {
            assert_eq!(
                saved[0].as_object_mut().unwrap().remove("items"),
                Some(json!(["item"]))
            );
        }
        assert_eq!(saved, [receipt]);
        f.private_status();
    }
}

#[test]
fn t2_cleanup_precedes_loading_and_confirming_the_declaration() {
    for (command, change, reason) in [
        (
            "run",
            Some(SPEC.replace("Synthetic", "Changed")),
            "confirmation_required",
        ),
        (
            "enable",
            Some(SPEC.replace("Synthetic", "Changed")),
            "confirmation_required",
        ),
        ("enable", Some("invalid".to_owned()), "invalid_declaration"),
        ("run", None, "bot_not_found"),
        ("enable", None, "bot_not_found"),
    ] {
        let f = Fixture::new("ignore", SPEC);
        let old = f.bot();
        f.start().force();
        let saved = f.state();
        let home = f.home();
        let decl = f.root().join(DECL);
        if let Some(text) = change {
            fs::write(&decl, text).unwrap();
        } else {
            fs::remove_file(&decl).unwrap();
        }
        let response = if command == "run" {
            f.run(1)
        } else {
            f.enable(old.fingerprint(), 1)
        };
        assert_eq!(response["reason"], reason);
        assert!(!home.exists());
        assert_eq!(f.state(), saved);
        assert!(f.receipts().is_empty());
        fs::write(decl, SPEC).unwrap();
        old.enable(old.fingerprint()).unwrap();
        assert_eq!(f.receipts().len(), 1);
        assert_eq!(f.receipts()[0]["reason"], "interrupted");
        assert!(f.state().get("private_dir").is_none());
    }
}

#[test]
fn t2_reject_foreign_or_unremovable_private_directories() {
    let f = Fixture::with_host("codex", "ignore", SPEC);
    let root = f.root();
    f.start().force();
    let home = f.home();
    let original = f.state();
    let mut state = original.clone();
    let foreign = root.join("abot-other-0123456789abcdef");
    fs::create_dir(&foreign).unwrap();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(foreign.join("keep"), "foreign").unwrap();
    let link = root.join(".abot/state/abot-brief-0123456789abcdef");
    symlink(&foreign, &link).unwrap();
    f.mode("retry");
    for path in [
        &foreign,
        &link,
        &root.join("item"),
        Path::new("../abot-brief-0123456789abcdef"),
    ] {
        state["private_dir"] = json!(path);
        fs::write(root.join(STATE), state.to_string()).unwrap();
        let failure = f.run(1);
        assert_eq!(failure["reason"], "path_violation");
        assert!(failure["next"].as_str().unwrap().contains("private_dir"));
        state["paused"] = json!(true);
        assert!(foreign.join("keep").is_file() && link.is_symlink() && root.join("item").is_file());
        assert_eq!(f.state(), state);
    }
    fs::write(root.join(STATE), original.to_string()).unwrap();
    // A non-writable nonempty directory makes unlink fail for ordinary users.
    // Privileged test accounts can still remove it, so use a refused mode there.
    let privileged = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .unwrap()
        .stdout
        == b"0\n";
    fs::set_permissions(
        &home,
        fs::Permissions::from_mode(if privileged { 0o755 } else { 0o500 }),
    )
    .unwrap();
    let refused = f.enable(f.bot().fingerprint(), 1);
    assert_eq!(
        refused["reason"],
        if privileged {
            "path_violation"
        } else {
            "cleanup_failed"
        }
    );
    assert!(refused["next"].as_str().unwrap().contains("private_dir"));
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(f.home(), home);
    assert_eq!(f.state()["paused"], privileged);
    assert!(f.receipts().is_empty());
    assert_eq!(
        fs::read_to_string(root.join(BIN).join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    if privileged {
        f.enable(f.bot().fingerprint(), 0);
    }
    assert_eq!(f.run(0)["status"], "success");
}

#[test]
fn t2_one_interruption_survives_repeated_recovery_and_replays_input() {
    let spec = SPEC.replace("pause_after_failures = 2", "pause_after_failures = 1");
    let f = Fixture::with_host("codex", "retry", &spec);
    assert_eq!(f.run(0)["status"], "success");
    let checkpoint = f.state()["checkpoint"].clone();
    fs::write(f.root().join("item"), "new input").unwrap();
    f.mode("ignore");
    f.start().force();
    let reserved = f.state();
    f.mode("retry");
    for replay in [false, true] {
        if replay {
            // The saved recovery receipt survived, but its state save did not.
            fs::write(f.root().join(STATE), reserved.to_string()).unwrap();
        }
        assert_eq!(f.run(0)["reason"], "paused");
        let state = f.state();
        assert_eq!(state["attempts"], 2);
        assert_eq!(state["failures"], 1);
        assert_eq!(state["checkpoint"], checkpoint);
        assert!(state.get("private_dir").is_none());
        let lost: Vec<_> = f
            .receipts()
            .into_iter()
            .filter(|r| r["status"] == "failed")
            .collect();
        assert_eq!(
            lost,
            [
                json!({"bot":"brief","at":reserved["last_attempt"],"elapsed_ms":0,"status":"failed","reason":"interrupted","paused":true})
            ]
        );
    }
    f.enable(f.bot().fingerprint(), 0);
    assert_eq!(f.run(0)["status"], "success");
    assert_ne!(f.state()["checkpoint"], checkpoint);
}

#[test]
fn t2_enable_records_prior_failures_before_reset() {
    let f = Fixture::new("ignore", SPEC);
    let mut state = f.state();
    state["failures"] = json!(1);
    fs::write(f.root().join(STATE), state.to_string()).unwrap();
    f.start().force();
    let home = f.home();
    f.enable(f.bot().fingerprint(), 0);
    assert!(!home.exists());
    assert_eq!(f.receipts().len(), 1);
    assert_eq!(f.receipts()[0]["paused"], true);
    assert_eq!(f.state()["attempts"], 1);
    assert_eq!(f.state()["failures"], 0);
    assert_eq!(f.state()["paused"], false);
    assert!(f.state().get("private_dir").is_none());
}

#[test]
fn t2_killed_chat_resolver_counts_once_toward_quota() {
    let spec = SPEC
        .replace("\"agent\"", "\"chat\"")
        .replace("max_runs_per_day = 4", "max_runs_per_day = 1");
    let f = Fixture::new("resolver", &spec);
    let stub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        f.root().join("suite/abot/config.toml"),
        format!(
            "[profiles.batch]\naddress = '{}'\nmodel = 'synthetic'\non_prem = true\n",
            stub.local_addr().unwrap()
        ),
    )
    .unwrap();
    f.start().force();
    let home = f.home();
    assert_eq!(f.run(0)["reason"], "quota");
    assert!(!home.exists());
    assert_eq!(f.state()["attempts"], 1);
    assert_eq!(f.state()["failures"], 1);
    assert_eq!(
        f.receipts()
            .iter()
            .filter(|r| r["reason"] == "interrupted")
            .count(),
        1
    );
    stub.set_nonblocking(true).unwrap();
    assert_eq!(
        stub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn t3_remove_only_the_interrupted_bots_staging_files() {
    let f = Fixture::with_host("codex", "closed", SPEC);
    f.start().force();
    let names = [
        "out/.brief.md.tmp",
        ".abot/state/.brief.json.tmp",
        ".abot/state/runs/.brief.receipt.tmp",
    ];
    for name in names {
        fs::write(f.root().join(name), "PRIVATE_MARKER").unwrap();
        fs::write(f.root().join(name.replace("brief", "brief-more")), "keep").unwrap();
    }
    f.enable(f.bot().fingerprint(), 0);
    for name in names {
        assert!(!f.root().join(name).exists());
        assert_eq!(
            fs::read_to_string(f.root().join(name.replace("brief", "brief-more"))).unwrap(),
            "keep"
        );
    }
    f.private_status();
}

#[test]
fn t2_recover_after_workspace_move_and_temp_root_change() {
    let f = Fixture::new("ignore", SPEC);
    f.start().force();
    let home = f.home();
    assert!(
        home.is_absolute() && home.join("host.json").exists() && !home.join("input.json").exists()
    );
    assert_eq!(home.parent().unwrap(), f.1.path().canonicalize().unwrap());
    assert!(!home.starts_with(f.root().canonicalize().unwrap()));
    let destination = tempfile::tempdir().unwrap();
    let moved = destination.path().join("moved");
    let bot = f.bot();
    fs::rename(f.root(), &moved).unwrap();
    let response = f
        .command()
        .current_dir(&moved)
        .env("TMPDIR", destination.path())
        .args(["enable", "brief", "--confirm", bot.fingerprint()])
        .output()
        .unwrap();
    assert_eq!(checked(response, 0)["enabled"], true);
    assert!(!home.exists());
    let runs = status::runs(&moved, Some("brief"), None).unwrap();
    assert_eq!(runs["runs"][0]["status"], "failed");
}

#[test]
fn t2_pending_path_violation_pauses_until_reconfirmed() {
    for name in ["out", DECL] {
        let f = Fixture::with_host("codex", "ignore", SPEC);
        f.start().force();
        let original = f.state();
        let target = f.root().join(name);
        let saved = f.root().join("saved");
        fs::rename(&target, &saved).unwrap();
        symlink(&saved, &target).unwrap();
        assert_eq!(f.run(1)["reason"], "path_violation");
        assert_eq!(f.state()["paused"], true);
        assert_eq!(f.state()["private_dir"], original["private_dir"]);
        assert_eq!(f.state()["failures"], 0);
        assert!(!f.home().exists());
        fs::remove_file(&target).unwrap();
        fs::rename(saved, target).unwrap();
        f.mode("retry");
        assert_eq!(f.run(0)["reason"], "paused");
        assert_eq!(f.state()["failures"], 1);
        assert!(f.state().get("private_dir").is_none());
        assert_eq!(
            fs::read_to_string(f.root().join(BIN).join("launches"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        f.enable(f.bot().fingerprint(), 0);
        assert_eq!(f.run(0)["status"], "success");
    }
}

#[test]
fn t2_replay_keeps_original_receipt_after_pause_limit_changes() {
    let f = Fixture::new("ignore", SPEC);
    f.start().force();
    let reserved = f.state();
    f.enable(f.bot().fingerprint(), 0);
    let saved = f.receipts();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0]["paused"], false);
    // Simulate a kill just after the receipt was published, before the state save.
    fs::write(f.root().join(STATE), reserved.to_string()).unwrap();
    fs::write(
        f.root().join(DECL),
        SPEC.replace("pause_after_failures = 2", "pause_after_failures = 1"),
    )
    .unwrap();
    f.enable(f.bot().fingerprint(), 0);
    assert_eq!(f.receipts(), saved);
    assert!(f.state().get("private_dir").is_none());
    assert_eq!(f.state()["attempts"], 1);
    f.mode("retry");
    assert_eq!(f.run(0)["status"], "success");
}

#[test]
fn t2_path_violation_pauses_before_private_cleanup() {
    let f = Fixture::new(
        "path_cleanup",
        &SPEC.replace("pause_after_failures = 2", "pause_after_failures = 4"),
    );
    let root = f.root();
    let failure = f.run(1);
    let state = f.state();
    let launches = root.join(BIN).join("launches");
    let initial = fs::read_to_string(&launches).unwrap();
    let home = Path::new(initial.trim());
    // Root can remove files even from the mode 0500 directory.
    if Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .unwrap()
        .stdout
        == b"0\n"
    {
        assert_eq!(failure["reason"], "path_violation");
        assert!(!home.exists());
    } else {
        fs::set_permissions(home.join("blocked"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(failure["reason"], "cleanup_failed");
        assert_eq!(state["private_dir"], initial.trim());
    }
    assert_eq!(state["paused"], true);
    fs::remove_file(root.join("out")).unwrap();
    fs::rename(root.join("saved"), root.join("out")).unwrap();
    f.mode("retry");
    assert_eq!(f.run(0)["reason"], "paused");
    assert!(!home.exists());
    assert_eq!(fs::read_to_string(launches).unwrap(), initial);
    assert_eq!(f.state()["attempts"], 1);
    assert_eq!(f.state()["failures"], 1);
    f.enable(f.bot().fingerprint(), 0);
    assert_eq!(f.state()["failures"], 0);
    assert_eq!(f.run(0)["status"], "success");
}

fn block_removal(f: &Fixture) -> PathBuf {
    let blocked = f.home().join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("item"), "PRIVATE_MARKER").unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
    blocked
}

// Capture the exact reservation while the host is running. A kill immediately
// after publication leaves this state and the receipt produced by the host.
fn publish(f: &Fixture, block_cleanup: bool, code: i32) -> Value {
    let mut active = f.start();
    let reserved = f.state();
    let blocked = block_cleanup.then(|| block_removal(f));
    fs::write(f.root().join(BIN).join("go"), "").unwrap();
    let out = active.wait();
    active.gone(Instant::now());
    let response = checked(out, code);
    if let Some(blocked) = blocked {
        assert_eq!(response["reason"], "cleanup_failed");
        assert_eq!(f.run(1)["reason"], "cleanup_failed");
        assert_eq!(f.state(), reserved);
        fs::set_permissions(blocked, fs::Permissions::from_mode(0o700)).unwrap();
    }
    f.mode("retry");
    reserved
}

fn recover_by_run(f: &Fixture, failed: bool, original: &Value) {
    // The new invocation records its own skip, separate from the reservation.
    let skip = f.run(0);
    assert_eq!(skip["reason"], if failed { "paused" } else { "unchanged" });
    let runs = f.receipts();
    assert_eq!(runs.len(), 2);
    assert!(runs.contains(original));
    assert!(runs.contains(&skip));
    assert_eq!(f.state()["failures"], u32::from(failed));
}

fn check_settled(f: &Fixture, failed: bool, original: &Value) {
    let state = f.state();
    assert_eq!(state["attempts"], 1);
    assert!(state.get("private_dir").is_none());
    if failed {
        assert_eq!(original["reason"], "agent_failed");
        assert!(state["checkpoint"].is_null());
    } else {
        assert_eq!(original["status"], "success");
        assert_eq!(state["checkpoint"], original["checkpoint"]);
    }
    assert_eq!(
        fs::read_to_string(f.root().join(BIN).join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

fn is_root() -> bool {
    Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .unwrap()
        .stdout
        == b"0\n"
}

fn cleanup_case(failed: bool) {
    // Root can unlink files in a mode 0500 directory.
    if is_root() {
        return;
    }
    let spec = SPEC.replace("pause_after_failures = 2", "pause_after_failures = 1");
    let f = Fixture::new(if failed { "fail" } else { "normal" }, &spec);
    publish(&f, true, 1);
    let before = f.receipts();
    assert_eq!(before.len(), 1);
    if !failed {
        assert!(f.root().join("out/brief.md").is_file());
    }
    recover_by_run(&f, failed, &before[0]);
    check_settled(&f, failed, &before[0]);
}

#[test]
fn t19_ac1_cleanup_keeps_success() {
    cleanup_case(false);
}

#[test]
fn t19_ac2_cleanup_keeps_failure() {
    cleanup_case(true);
}

fn after_publication(failed: bool, enable: bool) {
    let spec = SPEC.replace("pause_after_failures = 2", "pause_after_failures = 1");
    let f = if failed {
        Fixture::with_host("codex", "fail", &spec)
    } else {
        Fixture::with_host("codex", "normal", SPEC)
    };
    if !failed {
        let mut state = f.state();
        state["failures"] = json!(1);
        fs::write(f.root().join(STATE), state.to_string()).unwrap();
        let input = f.root().join("item");
        fs::remove_file(&input).unwrap();
        fs::create_dir(&input).unwrap();
        for n in 0..120 {
            fs::write(
                input.join(format!("input-{n:03}-{}", "a".repeat(42))),
                "synthetic",
            )
            .unwrap();
        }
    }
    let reserved = publish(&f, false, i32::from(failed));
    let before = f.receipts();
    assert_eq!(before.len(), 1);
    if !failed {
        assert!(before[0].to_string().len() > 4096);
    }
    fs::write(f.root().join(STATE), reserved.to_string()).unwrap();
    if enable {
        f.enable(f.bot().fingerprint(), 0);
        assert_eq!(f.receipts().len(), 1);
        assert_eq!(f.receipts(), before);
        assert_eq!(f.state()["failures"], 0);
        assert_eq!(f.state()["paused"], false);
    } else {
        recover_by_run(&f, failed, &before[0]);
    }
    check_settled(&f, failed, &before[0]);
    f.private_status();
    if enable && !failed {
        // A new confirmation must still clear the recovered checkpoint.
        fs::write(f.root().join(STATE), reserved.to_string()).unwrap();
        fs::write(f.root().join(DECL), SPEC.replace("Synthetic", "Changed")).unwrap();
        f.enable(f.bot().fingerprint(), 0);
        assert!(f.state()["checkpoint"].is_null());
        assert_eq!(f.receipts(), before);
    }
}

#[test]
fn t19_ac3_run_settles_published_success() {
    after_publication(false, false);
}

#[test]
fn t19_ac3_run_settles_published_failure() {
    after_publication(true, false);
}

#[test]
fn t19_ac3_enable_settles_before_reset() {
    after_publication(false, true);
    after_publication(true, true);
}

#[test]
fn t19_upgrade_does_not_guess_from_bot_and_second() {
    let f = Fixture::with_host("codex", "normal", SPEC);
    let reserved = publish(&f, false, 0);
    let dir = f.root().join(".abot/state/runs");
    let file = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    // Older builds published the staging inode and left no reservation key.
    let ino = file.metadata().unwrap().ino();
    let legacy = dir.join(format!("brief-{}-{ino}.json", reserved["last_attempt"]));
    fs::rename(file, &legacy).unwrap();
    let bytes = fs::read(&legacy).unwrap();
    fs::write(f.root().join(STATE), reserved.to_string()).unwrap();

    f.enable(f.bot().fingerprint(), 0);
    assert_eq!(fs::read(legacy).unwrap(), bytes);
    let runs = f.receipts();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .any(|r| r["reason"] == "interrupted" && r["at"] == reserved["last_attempt"])
    );
    let state = f.state();
    assert!(state["checkpoint"].is_null());
    assert!(state.get("private_dir").is_none());
    assert_eq!(f.run(0)["status"], "success");
    assert_eq!(f.state()["attempts"], 2);
}

#[test]
fn t19_ac4_reject_mismatched_and_invalid_evidence_without_changes() {
    let f = Fixture::new("retry", SPEC);
    let mut state = f.state();
    let home = f.1.path().join("abot-brief-0123456789abcdef");
    state["private_dir"] = json!(home);
    state["last_attempt"] = json!(123);
    state["attempts"] = json!(1);
    let saved = state.to_string();
    fs::write(f.root().join(STATE), &saved).unwrap();
    let key = abot_core::digest(home.as_os_str().as_encoded_bytes());
    let file = f
        .root()
        .join(".abot/state/runs")
        .join(format!("brief-123-{key}.json"));
    let success = json!({
        "bot":"brief","at":123,"elapsed_ms":1,"status":"success","items":["item"],
        "checkpoint":abot_core::digest(b"input"),"artifact_sha256":null
    });
    let failed = json!({
        "bot":"brief","at":123,"elapsed_ms":1,"status":"failed","reason":"agent_failed","paused":false
    });
    for (base, field, value) in [
        (&success, "bot", json!("other")),
        (&failed, "at", json!(124)),
        (&success, "status", json!("skipped")),
        (&success, "elapsed_ms", json!(-1)),
        (&success, "checkpoint", json!("PRIVATE_MARKER")),
        (&success, "artifact_sha256", json!("broken")),
        (&success, "items", json!(["../bad"])),
        (&success, "items", json!(["item", "item"])),
        (&success, "paused", json!(true)),
        (&failed, "reason", json!("unknown")),
        (&failed, "reason", json!({"agent_failed":null})),
        (&failed, "paused", json!(1)),
        (&success, "items", json!(["a".repeat(3 * 1024 * 1024)])),
    ] {
        let mut invalid = base.clone();
        invalid[field] = value;
        let bytes = serde_json::to_vec(&invalid).unwrap();
        fs::write(&file, &bytes).unwrap();
        assert_eq!(f.run(1)["reason"], "state_unavailable", "{field}");
        assert_eq!(
            f.enable(f.bot().fingerprint(), 1)["reason"],
            "state_unavailable",
            "{field}"
        );
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert_eq!(fs::read_to_string(f.root().join(STATE)).unwrap(), saved);
    }
    assert!(!f.root().join(BIN).join("launches").exists());
}

#[test]
fn t19_ac5_receipt_path_violation_with_failed_cleanup_counts_once() {
    if is_root() {
        return;
    }
    let f = Fixture::new("fail", SPEC);
    let mut active = f.start();
    let mut reserved = f.state();
    let blocked = block_removal(&f);
    let staged = f.root().join(".abot/state/runs/.brief.receipt.tmp");
    symlink("foreign", &staged).unwrap();
    fs::write(f.root().join(BIN).join("go"), "").unwrap();
    let out = active.wait();
    active.gone(Instant::now());
    fs::set_permissions(blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(checked(out, 1)["reason"], "path_violation");
    reserved["paused"] = json!(true);
    assert_eq!(f.state(), reserved);
    assert!(f.receipts().is_empty());
    fs::remove_file(staged).unwrap();
    assert_eq!(f.run(0)["reason"], "paused");
    assert_eq!(f.state()["attempts"], 1);
    assert_eq!(f.state()["failures"], 1);
}
