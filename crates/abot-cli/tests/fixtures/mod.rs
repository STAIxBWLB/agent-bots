use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn profile(root: &Path, host: &str, marker: &str, on_prem: bool) -> String {
    let key = root.join("synthetic-key-file");
    fs::write(&key, "SYNTHETIC_TOKEN").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let binary = root.join("suite/abot/fixtures/fake-claude");
    format!(
        "[agents.batch]\nhost = '{host}'\non_prem = {on_prem}\nbinary = '{}'\nversion = '2.1.358'\naddress = '127.0.0.1:9876'\nmodel = 'synthetic'\nkey_file = '{}'\n[agents.batch.attribution]\n{marker}\n",
        binary.display(),
        key.display()
    )
}
