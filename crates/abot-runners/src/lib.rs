//! Offline runners for loopback chat and isolated synthetic hosts.
mod headless;
mod process;
use abot_core::{Error, MAX_INPUT, Request, Result, Runner};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub use OfflineRunner as OfflineChat;
pub use process::install_interrupts;

pub struct OfflineRunner {
    pub config: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    profiles: HashMap<String, Profile>,
    #[serde(default)]
    agents: HashMap<String, headless::Profile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    address: SocketAddr,
    model: String,
    on_prem: bool,
}

fn limited_text(path: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    if !path.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    File::open(path)?
        .take(MAX_INPUT as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_INPUT || text.trim().is_empty() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(text)
}

impl OfflineRunner {
    fn config(&self) -> Result<Config> {
        let text = limited_text(&self.config).map_err(|_| Error::InvalidProfile)?;
        toml::from_str(&text).map_err(|_| Error::InvalidProfile)
    }
}

impl Config {
    fn chat(&mut self, kind: &str, pii: bool) -> Result<Profile> {
        let profile = self.profiles.remove(kind).ok_or(Error::InvalidProfile)?;
        if pii && (!profile.on_prem || !profile.address.ip().is_loopback()) {
            return Err(Error::PiiRequiresOnPrem);
        }
        if !profile.address.ip().is_loopback() || profile.model.trim().is_empty() {
            return Err(Error::InvalidProfile);
        }
        Ok(profile)
    }
}

#[derive(Deserialize)]
struct Resolved {
    #[serde(rename = "skillMd")]
    skill_md: PathBuf,
}

fn resolve(
    name: &str,
    deadline: Instant,
    marker: Option<(&str, &str)>,
    lock: &File,
) -> Result<String> {
    let mut command = Command::new("askill");
    command.args(["resolve", name, "--json"]);
    if let Some((key, value)) = marker {
        command.env_clear().env(key, value);
        for var in ["PATH", "HOME", "ASUITE_HOME"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    let stdout =
        process::capture(&mut command, deadline, 64 * 1024, lock).map_err(|e| match e {
            Error::Timeout | Error::Interrupted => e,
            _ => Error::SkillUnavailable,
        })?;
    let skill: Resolved = serde_json::from_slice(&stdout).map_err(|_| Error::SkillUnavailable)?;
    if !skill.skill_md.is_absolute() {
        return Err(Error::SkillUnavailable);
    }
    limited_text(&skill.skill_md).map_err(|_| Error::SkillUnavailable)
}

#[derive(Deserialize)]
struct Completion {
    choices: [Choice; 1],
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: String,
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    role: String,
    content: String,
    tool_calls: Option<Vec<serde::de::IgnoredAny>>,
    function_call: Option<serde_json::Value>,
}

impl Runner for OfflineRunner {
    fn complete(&self, request: Request<'_>) -> Result<String> {
        let start = Instant::now();
        let remaining = || {
            request
                .timeout
                .checked_sub(start.elapsed())
                .ok_or(Error::Timeout)
        };
        let mut config = self.config()?;
        if let Some(agent) = &request.agent {
            let profile = config
                .agents
                .remove(request.kind)
                .ok_or(Error::InvalidProfile)?;
            let executable = self
                .config
                .parent()
                .ok_or(Error::InvalidProfile)?
                .join("fixtures");
            let result = profile.complete(&executable, agent, &request, start);
            process::check_interrupt()?;
            return result;
        }
        let profile = config.chat(request.kind, request.pii)?;
        let skill = resolve(request.skill, start + request.timeout, None, request.lock)?;
        process::resume_default_for_chat()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Error::ChatFailed)?;
        let response = client
            .post(format!("http://{}/v1/chat/completions", profile.address))
            .json(&json!({
                "model": profile.model,
                "messages": [
                    {"role":"system", "content":skill},
                    {"role":"user", "content":format!("{}\n{}", request.task, request.input)}
                ]
            }))
            .timeout(remaining()?)
            .send()
            .map_err(|e| {
                if e.is_timeout() {
                    Error::Timeout
                } else {
                    Error::ChatFailed
                }
            })?;
        if !response.status().is_success() {
            return Err(Error::ChatFailed);
        }
        // Bound the wire envelope independently of the decoded artifact.
        let mut bytes = Vec::new();
        response
            .take(MAX_INPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut || remaining().is_err() {
                    Error::Timeout
                } else {
                    Error::ChatFailed
                }
            })?;
        remaining()?;
        if bytes.len() > MAX_INPUT {
            return Err(Error::OutputTooLarge);
        }
        let completion: Completion =
            serde_json::from_slice(&bytes).map_err(|_| Error::InvalidOutput)?;
        let [choice] = completion.choices;
        let message = choice.message;
        if choice.finish_reason != "stop"
            || message.role != "assistant"
            || message.tool_calls.is_some_and(|calls| !calls.is_empty())
            || message.function_call.is_some()
        {
            return Err(Error::InvalidOutput);
        }
        Ok(message.content)
    }
}
