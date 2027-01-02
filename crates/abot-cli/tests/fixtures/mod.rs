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
