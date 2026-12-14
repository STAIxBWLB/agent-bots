//! A trusted fixture gets one turn per process. Only the parent can grant another.
use abot_core::{Agent, Error, MAX_INPUT, Request, Result};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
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
    on_prem: bool,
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

    pub(super) fn complete(
        &self,
        fixtures: &Path,
        agent: &Agent<'_>,
        request: &Request<'_>,
        start: Instant,
    ) -> Result<String> {
        if request.pii && !self.on_prem {
            return Err(Error::PiiRequiresOnPrem);
        }
        let (key, value) = self.marker()?;
        let (binary, config_arg) = match self.host {
            Host::Claude => ("fake-claude", "--settings"),
            Host::Codex => ("fake-codex", "--config"),
        };
        let dir = fixtures.canonicalize().map_err(|_| Error::InvalidProfile)?;
        let executable = dir.join(binary);
        if !executable.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err(Error::InvalidProfile);
        }
        let deadline = start + request.timeout;
        let skill = super::resolve(request.skill, deadline, Some((key, value)))?;
        let home = tempfile::tempdir()?;
        let config = json!({"mcp_tools": agent.tools, "allow_cmds": agent.commands});
        fs::write(home.path().join("host.json"), config.to_string())?;
        let input = json!({"skill":skill,"task":request.task,"input":request.input});
        fs::write(home.path().join("input.json"), input.to_string())?;

        for turn in 1..=agent.max_turns {
            let mut command = Command::new(&executable);
            command
                .env_clear()
                .env(key, value)
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .current_dir(home.path())
                .args([config_arg, "host.json", "--input", "input.json", "--turn"])
                .arg(turn.to_string());
            let bytes = super::process::capture(&mut command, deadline, MAX_INPUT)?;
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
