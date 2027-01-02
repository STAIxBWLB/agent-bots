use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn profile(root: &Path, host: &str, marker: &str, on_prem: bool) -> String {
    let key = root.join("synthetic-key-file");
    fs::write(&key, "SYNTHETIC_TOKEN").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let binary = root.join(format!("suite/abot/fixtures/fake-{host}"));
    let version = if host == "codex" {
        "0.180.0"
    } else {
        "2.1.358"
    };
    format!(
        "[agents.batch]\nhost = '{host}'\non_prem = {on_prem}\nbinary = '{}'\nversion = '{version}'\naddress = '127.0.0.1:9876'\nmodel = 'synthetic'\nkey_file = '{}'\n[agents.batch.attribution]\n{marker}\n",
        binary.display(),
        key.display()
    )
}

/// Turn a fake Claude Code script into one that speaks the Codex protocol.
#[allow(dead_code)]
pub fn codex_script(script: &str) -> String {
    let mut script = script.to_owned();
    for (claude, codex) in [
        (
            "set -eu\n",
            r#"set -eu
if test "$1" = app-server; then
    test -z "${ABOT_GATEWAY_KEY-}${CODEX_THREAD_ID-}"
    echo '{"id":2,"result":{"requirements":null}}'
    echo '{"id":3,"result":{"layers":[{"name":{"type":"user"},"config":{"model":"synthetic"}}]}}'
    exec /bin/cat > /dev/null
fi
"#,
        ),
        (
            r#"test -z "${ANTHROPIC_AUTH_TOKEN-}${ANTHROPIC_BASE_URL-}${TEST_SECRET-}${CLAUDECODE-}${HOME-}""#,
            r#"test -z "${ABOT_GATEWAY_KEY-}${TEST_SECRET-}${CODEX_THREAD_ID-}""#,
        ),
        ("2.1.358 (Claude Code)", "codex-cli 0.180.0"),
        ("host.json", "config/config.toml"),
        (
            r#"{"type":"system","subtype":"init","mcp_servers":[],"tools":[]}"#,
            r#"{"type":"turn.started"}"#,
        ),
        (
            r#"{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"#,
        ),
        (
            "_MARKER\"}'",
            "_MARKER\"}}'; echo '{\"type\":\"turn.completed\"}'",
        ),
    ] {
        assert!(script.contains(claude), "{claude}");
        script = script.replace(claude, codex);
    }
    script
}
