//! A trusted fixture gets one turn per process. Only the parent can grant another.
use abot_core::{Agent, Error, MAX_INPUT, Request, Result};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Host {
    Claude,
    Codex,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    host: Host,
    #[serde(rename = "on_prem")]
    _on_prem: bool,
    // Validate host-specific settings after checking the attribution marker.
    #[serde(default)]
    binary: PathBuf,
    #[serde(default)]
    version: String,
    address: Option<SocketAddr>,
    #[serde(default)]
    model: String,
    key_file: Option<PathBuf>,
    #[serde(default)]
    attribution: HashMap<String, String>,
}

impl Profile {
    // Mirror detectCliIdentity's native markers. Never inherit the invoking peer.
    fn marker(&self) -> Result<(&str, &str)> {
        let (key, value) = self
            .attribution
            .iter()
            .next()
            .ok_or(Error::AttributionRequired)?;
        let valid = match self.host {
            Host::Claude => key == "CLAUDECODE" && value == "1",
            Host::Codex => {
                key == "CODEX_THREAD_ID"
                    && !value.is_empty()
                    && !value.chars().any(|c| c.is_whitespace() || c == '\u{feff}')
            }
        };
        if !valid || self.attribution.len() != 1 {
            return Err(Error::AttributionRequired);
        }
        Ok((key, value))
    }

    fn binary(&self) -> Result<PathBuf> {
        if !self.binary.is_absolute() {
            return Err(Error::InvalidProfile);
        }
        let path = self
            .binary
            .canonicalize()
            .map_err(|_| Error::InvalidProfile)?;
        let meta = path.symlink_metadata().map_err(|_| Error::InvalidProfile)?;
        let user = rustix::process::geteuid().as_raw();
        if !meta.is_file()
            || (meta.uid() != user && meta.uid() != 0)
            || meta.mode() & 0o022 != 0
            || meta.mode() & 0o111 == 0
        {
            return Err(Error::InvalidProfile);
        }
        Ok(path)
    }

    pub(super) fn complete(
        &self,
        agent: &Agent<'_>,
        request: &Request<'_>,
        start: Instant,
    ) -> Result<String> {
        if request.pii {
            return Err(Error::PrivateInputUnsupported);
        }
        let (key, value) = self.marker()?;
        if matches!(self.host, Host::Codex)
            || !self.address.is_some_and(super::allowed_address)
            || self.model.trim().is_empty()
            || self.model.starts_with('-')
            || self.version.is_empty()
            || self.version.chars().any(char::is_whitespace)
        {
            return Err(Error::InvalidProfile);
        }
        let deadline = start + request.timeout;
        let skill = super::resolve(request.skill, deadline, Some((key, value)), request.lock)?;
        let executable = self.binary()?;
        let home = request.private_dir;
        let mut probe = Command::new(&executable);
        probe.env_clear().current_dir(home).arg("--version");
        let version = super::process::capture(&mut probe, deadline, 4096, request.lock)?;
        if version.trim_ascii_end() != format!("{} (Claude Code)", self.version).as_bytes() {
            return Err(Error::HostVersionMismatch);
        }
        let _token = super::read_key(
            self.key_file
                .as_deref()
                .ok_or(Error::CredentialUnavailable)?,
        )?;
        let config_arg = "--settings";
        let config = json!({"mcp_tools": agent.tools, "allow_cmds": agent.commands});
        fs::write(home.join("host.json"), config.to_string())?;
        let input = json!({"skill":skill,"task":request.task,"input":request.input});
        fs::write(home.join("input.json"), input.to_string())?;

        for turn in 1..=agent.max_turns {
            let mut command = Command::new(&executable);
            command
                .env_clear()
                .env(key, value)
                .env("HOME", home)
                .env("TMPDIR", home)
                .current_dir(home)
                .args([config_arg, "host.json", "--input", "input.json", "--turn"])
                .arg(turn.to_string());
            let bytes = super::process::capture(&mut command, deadline, MAX_INPUT, request.lock)?;
            match serde_json::from_slice(&bytes).map_err(|_| Error::InvalidOutput)? {
                Turn::Done { text } => return Ok(text),
                Turn::Continue => (),
            }
        }
        Err(Error::TurnLimit)
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
enum Turn {
    Continue,
    Done { text: String },
}
