//! Runners for loopback or private-network chat and isolated synthetic hosts.
mod headless;
mod process;
use abot_core::{Error, MAX_INPUT, Request, Result, Runner};
use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use rustix::fs::OFlags;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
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
    key_file: Option<PathBuf>,
}

// Expects a canonical address, so IPv4-mapped IPv6 is judged as IPv4.
fn allowed_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

fn private_to(user: u32, owner: u32, mode: u32) -> bool {
    owner == user && mode & 0o077 == 0
}

// Every cause maps to one error, so no path or content can reach a diagnostic.
fn read_key(path: &Path) -> Result<String> {
    const MAX_KEY: usize = 4096;
    let read = || -> std::io::Result<Vec<u8>> {
        // Refuse a link while opening, and never wait for a FIFO writer.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(path)?;
        let meta = file.metadata()?;
        let user = rustix::process::geteuid().as_raw();
        if !meta.is_file() || !private_to(user, meta.uid(), meta.mode()) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_INPUT as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    if !path.is_absolute() {
        return Err(Error::CredentialUnavailable);
    }
    let bytes = read().map_err(|_| Error::CredentialUnavailable)?;
    let key = bytes.trim_ascii();
    if bytes.len() > MAX_INPUT
        || !(1..=MAX_KEY).contains(&key.len())
        || !key.iter().all(u8::is_ascii_graphic)
    {
        return Err(Error::CredentialUnavailable);
    }
    String::from_utf8(key.to_vec()).map_err(|_| Error::CredentialUnavailable)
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
        let ip = profile.address.ip().to_canonical();
        // on_prem is the owner's claim. It never widens the address policy below.
        if pii && !profile.on_prem {
            return Err(Error::PiiRequiresOnPrem);
        }
        // A request URL cannot carry an IPv6 zone. Zone 0 means none, so dropping it is safe.
        let zoned = matches!(profile.address, SocketAddr::V6(v6) if v6.scope_id() != 0);
        if !allowed_address(ip) || zoned || profile.model.trim().is_empty() {
            return Err(Error::InvalidProfile);
        }
        if !ip.is_loopback() && profile.key_file.is_none() {
            return Err(Error::CredentialUnavailable);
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
        let key = profile.key_file.as_deref().map(read_key).transpose()?;
        let mut post = client
            .post(format!("http://{}/v1/chat/completions", profile.address))
            .json(&json!({
                "model": profile.model,
                "messages": [
                    {"role":"system", "content":skill},
                    {"role":"user", "content":format!("{}\n{}", request.task, request.input)}
                ]
            }));
        if let Some(key) = &key {
            let mut value = HeaderValue::try_from(format!("Bearer {key}"))
                .map_err(|_| Error::CredentialUnavailable)?;
            value.set_sensitive(true);
            post = post.header(AUTHORIZATION, value);
        }
        let response = post.timeout(remaining()?).send().map_err(|e| {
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
        // An endpoint that echoes the credential must not get it into an artifact.
        if key.is_some_and(|key| message.content.contains(&key)) {
            return Err(Error::InvalidOutput);
        }
        Ok(message.content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(address: &str, on_prem: bool, key: bool, pii: bool) -> Result<Profile> {
        let key = if key {
            "key_file = '/synthetic/key'"
        } else {
            ""
        };
        let text = format!(
            "[profiles.batch]\naddress = '{address}'\nmodel = 'synthetic'\non_prem = {on_prem}\n{key}"
        );
        toml::from_str::<Config>(&text)
            .map_err(|_| Error::InvalidProfile)?
            .chat("batch", pii)
    }

    const LOOPBACK: [&str; 5] = [
        "127.0.0.0",
        "127.0.0.1",
        "127.255.255.255",
        "::1",
        "::ffff:127.0.0.1",
    ];
    const PRIVATE: [&str; 12] = [
        "10.0.0.0",
        "10.255.255.255",
        "172.16.0.0",
        "172.31.255.255",
        "192.168.0.0",
        "192.168.255.255",
        "fc00::",
        "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "::ffff:10.0.0.0",
        "::ffff:10.255.255.255",
        "::ffff:172.31.255.255",
        "::ffff:192.168.0.0",
    ];
    const REFUSED: [&str; 33] = [
        // Just outside each accepted range.
        "126.255.255.255",
        "128.0.0.0",
        "9.255.255.255",
        "11.0.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.167.255.255",
        "192.169.0.0",
        "fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe00::",
        "::2",
        "::ffff:126.255.255.255",
        "::ffff:128.0.0.0",
        "::ffff:9.255.255.255",
        "::ffff:11.0.0.0",
        "::ffff:172.15.255.255",
        "::ffff:172.32.0.0",
        "::ffff:192.167.255.255",
        "::ffff:192.169.0.0",
        // Public, unspecified, link-local, multicast, broadcast and shared.
        "203.0.113.1",
        "2001:db8::1",
        "::ffff:203.0.113.1",
        "0.0.0.0",
        "::",
        "::ffff:0.0.0.0",
        "169.254.0.1",
        "::ffff:169.254.0.1",
        "fe80::1",
        "224.0.0.1",
        "ff02::1",
        "255.255.255.255",
        "100.64.0.1",
        // IPv4-compatible, not IPv4-mapped.
        "::10.0.0.1",
    ];

    fn socket(ip: &str) -> String {
        SocketAddr::new(ip.parse().unwrap(), 8080).to_string()
    }

    #[test]
    fn address_policy_table() {
        for ip in LOOPBACK {
            for pii in [false, true] {
                assert!(chat(&socket(ip), true, false, pii).is_ok(), "{ip}");
            }
        }
        for ip in PRIVATE {
            for on_prem in [false, true] {
                assert!(chat(&socket(ip), on_prem, true, false).is_ok(), "{ip}");
                assert_eq!(
                    chat(&socket(ip), on_prem, false, false).err(),
                    Some(Error::CredentialUnavailable),
                    "{ip}"
                );
            }
        }
        for ip in REFUSED {
            for on_prem in [false, true] {
                assert_eq!(
                    chat(&socket(ip), on_prem, true, false).err(),
                    Some(Error::InvalidProfile),
                    "{ip}"
                );
            }
        }
        assert!(chat("[::1%0]:8080", true, false, false).is_ok());
        for name in [
            "localhost:8080",
            "gateway.invalid:8080",
            "10.0.0.10",
            "[fd00::1%4]:8080",
        ] {
            assert_eq!(
                chat(name, true, true, false).err(),
                Some(Error::InvalidProfile),
                "{name}"
            );
        }
    }

    #[test]
    fn private_input_needs_on_prem_and_an_allowed_address() {
        for ip in LOOPBACK.iter().chain(&PRIVATE).chain(&REFUSED) {
            assert_eq!(
                chat(&socket(ip), false, true, true).err(),
                Some(Error::PiiRequiresOnPrem),
                "{ip}"
            );
        }
        for ip in PRIVATE {
            assert!(chat(&socket(ip), true, true, true).is_ok(), "{ip}");
            assert_eq!(
                chat(&socket(ip), true, false, true).err(),
                Some(Error::CredentialUnavailable),
                "{ip}"
            );
        }
        for ip in REFUSED {
            assert_eq!(
                chat(&socket(ip), true, true, true).err(),
                Some(Error::InvalidProfile),
                "{ip}"
            );
        }
    }

    #[test]
    fn key_file_needs_the_owner_and_no_shared_bits() {
        assert!(private_to(501, 501, 0o100600));
        assert!(private_to(501, 501, 0o100400));
        assert!(!private_to(501, 0, 0o100600));
        assert!(!private_to(0, 501, 0o100600));
        for bit in 0..6 {
            assert!(!private_to(501, 501, 0o100600 | 1 << bit));
        }
    }
}
