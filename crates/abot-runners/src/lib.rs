//! B1 supports one non-streaming chat completion against a loopback stub.
use abot_core::{Chat, Error, MAX_INPUT, Request, Result};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

pub struct OfflineChat {
    pub config: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    profiles: HashMap<String, Profile>,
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

impl OfflineChat {
    fn profile(&self, kind: &str, pii: bool) -> Result<Profile> {
        let text = limited_text(&self.config).map_err(|_| Error::InvalidProfile)?;
        let mut config: Config = toml::from_str(&text).map_err(|_| Error::InvalidProfile)?;
        let profile = config.profiles.remove(kind).ok_or(Error::InvalidProfile)?;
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

fn resolve(name: &str, timeout: Duration) -> Result<String> {
    let mut stdout = tempfile::tempfile()?;
    let mut child = Command::new("askill")
        .args(["resolve", name, "--json"])
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::SkillUnavailable)?;
    match child.wait_timeout(timeout) {
        Ok(Some(status)) if status.success() => (),
        Ok(Some(_)) => return Err(Error::SkillUnavailable),
        result => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if result.is_ok() {
                Error::Timeout
            } else {
                Error::SkillUnavailable
            });
        }
    }
    stdout.rewind()?;
    let skill: Resolved =
        serde_json::from_reader(stdout.take(64 * 1024)).map_err(|_| Error::SkillUnavailable)?;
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

impl Chat for OfflineChat {
    fn complete(&self, request: Request<'_>) -> Result<String> {
        let start = Instant::now();
        let remaining = || {
            request
                .timeout
                .checked_sub(start.elapsed())
                .ok_or(Error::Timeout)
        };
        let profile = self.profile(request.kind, request.pii)?;
        let skill = resolve(request.skill, remaining()?)?;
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
