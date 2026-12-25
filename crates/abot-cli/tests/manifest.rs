use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const ABOT: &str = env!("CARGO_BIN_EXE_abot");
const EXPECTED: &str = concat!(
    r#"{"name":"abot","version":""#,
    env!("CARGO_PKG_VERSION"),
    r#"","mcp":{"server":"abot","tools":["#,
    r#"{"name":"abot_list","readOnly":true},"#,
    r#"{"name":"abot_show","readOnly":true},"#,
    r#"{"name":"abot_runs","readOnly":true},"#,
    r#"{"name":"abot_logs","readOnly":true}]}}"#,
    "\n"
);
const MALFORMED: [&[&str]; 5] = [
    &["manifest"],
    &["manifest", "--json", "extra"],
    &["manifest", "extra", "--json"],
    &["manifest", "--json", "--json"],
    &["--json", "manifest"],
];

fn abot(dir: &Path, args: &[&str]) -> Output {
    Command::new(ABOT)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .output()
        .unwrap()
}

// The shell enters the directory, removes it, then becomes abot.
fn abot_in_removed_dir(args: &[&str]) -> Output {
    let parent = tempfile::tempdir().unwrap();
    let gone = parent.path().join("gone");
    fs::create_dir(&gone).unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", r#"rmdir "$0" && exec "$@""#])
        .arg(&gone)
        .arg(ABOT)
        .args(args)
        .current_dir(&gone)
        .output()
        .unwrap();
    assert!(!gone.exists());
    output
}

fn assert_manifest(output: &Output) {
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), EXPECTED);
    assert!(output.stderr.is_empty());
}

fn assert_usage(output: &Output, args: &[&str]) {
    assert_eq!(output.status.code(), Some(2), "{args:?}");
    assert!(output.stdout.is_empty(), "{args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("usage: abot "), "{args:?}: {stderr}");
    assert!(stderr.contains("| manifest --json"), "{args:?}: {stderr}");
}

#[test]
fn prints_exact_manifest_without_a_workspace_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    assert_manifest(&abot(dir.path(), &["manifest", "--json"]));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn prints_manifest_from_a_removed_directory() {
    assert_manifest(&abot_in_removed_dir(&["manifest", "--json"]));
}

#[test]
fn tools_match_the_mcp_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Command::new(ABOT)
        .arg("mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    server
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
        .unwrap();
    let listed = server.wait_with_output().unwrap();
    assert!(listed.status.success());
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let expected: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| json!({"name": tool["name"], "readOnly": true}))
        .collect();
    assert!(!expected.is_empty());

    let output = abot(dir.path(), &["manifest", "--json"]);
    let manifest: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(manifest["mcp"]["tools"], json!(expected));
}

#[test]
fn malformed_forms_print_usage_only() {
    let dir = tempfile::tempdir().unwrap();
    for args in MALFORMED {
        assert_usage(&abot(dir.path(), args), args);
    }
}

#[test]
fn malformed_manifest_forms_print_usage_from_a_removed_directory() {
    for args in MALFORMED.iter().filter(|args| args[0] == "manifest") {
        assert_usage(&abot_in_removed_dir(args), args);
    }
}
