//! Run one pinned host for the entire tool loop. The parent alone publishes output.
use abot_core::{Agent, Error, MAX_INPUT, Request, Result, status::TOOLS};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

// Covers every event in the tool loop. Core limits the reply separately.
const MAX_EVENTS: usize = 16 * MAX_INPUT;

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
        let address = self.address.ok_or(Error::InvalidProfile)?;
        if matches!(self.host, Host::Codex)
            || !super::allowed_address(address)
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
        let (code, version) =
            super::process::capture(&mut probe, &[], deadline, 4096, request.lock)?;
        if code != 0 {
            return Err(Error::AgentFailed);
        }
        if version.trim_ascii_end() != format!("{} (Claude Code)", self.version).as_bytes() {
            return Err(Error::HostVersionMismatch);
        }
        let key_file = self
            .key_file
            .as_deref()
            .ok_or(Error::CredentialUnavailable)?;
        let token = super::read_key(key_file)?;
        let mut command = Command::new(executable);
        command
            .env_clear()
            .current_dir(home)
            .env("PATH", "/usr/bin:/bin")
            .env(key, value)
            .env("HOME", home)
            .env("TMPDIR", home.join("tmp"));
        fs::create_dir(home.join("tmp"))?;
        claude::configure(&mut command, home, agent, &self.model, address, &token)?;
        let input = json!({"skill":skill,"task":request.task,"input":request.input}).to_string();
        let (code, bytes) = super::process::capture(
            &mut command,
            input.as_bytes(),
            deadline,
            MAX_EVENTS,
            request.lock,
        )?;
        let text = claude::result(code, &bytes, agent.tools)?;
        if text.contains(&token)
            || mentions_gateway(&text, address)
            || text.contains(key_file.to_str().ok_or(Error::InvalidProfile)?)
        {
            return Err(Error::InvalidOutput);
        }
        Ok(text)
    }
}

fn mentions_gateway(text: &str, gateway: SocketAddr) -> bool {
    let ip = gateway.ip().to_canonical();
    let literal = ip.to_string();
    let port = format!(":{}", gateway.port());
    let parse = |host: &str| host.parse::<IpAddr>().map(|found| found.to_canonical());
    // Distinguish complete addresses that share a prefix. For malformed
    // fragments, keep refusing a literal echo rather than guessing its bounds.
    let dotted = ip.is_ipv4()
        && text
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|part| part.trim_matches('.'))
            .any(|part| parse(part).map_or_else(|_| part.contains(&literal), |found| found == ip));
    // An IPv4 gateway can also be written as a mapped IPv6 address.
    dotted
        || text
            .split(|c: char| !(c.is_ascii_hexdigit() || matches!(c, ':' | '.')))
            .any(|part| {
                let start = part.as_ptr() as usize - text.as_ptr() as usize;
                let (before, after) = (&text[..start], &text[start + part.len()..]);
                // These brackets hold a complete address. Others can be prose.
                let bracketed = before.ends_with("//[")
                    || before.ends_with('[')
                        && after
                            .strip_prefix("]:")
                            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
                let part = trim_punctuation(part);
                // Without brackets, an IPv6 port reads as one more address group.
                let with_port = !bracketed
                    && part
                        .strip_suffix(&port)
                        .is_some_and(|host| parse(host) == Ok(ip));
                with_port
                    || parse(part).map_or_else(
                        |_| ip.is_ipv6() && part.contains(&literal),
                        |found| found == ip,
                    )
            })
}

/// Removes sentence punctuation but keeps a leading or trailing `::`.
fn trim_punctuation(part: &str) -> &str {
    let mut part = part.trim_matches('.');
    if !part.starts_with("::") {
        part = part.strip_prefix(':').unwrap_or(part);
    }
    if !part.ends_with("::") {
        part = part.strip_suffix(':').unwrap_or(part);
    }
    part.trim_matches('.')
}

mod claude {
    use super::*;
    use serde_json::Value;
    use std::path::Path;

    pub(super) fn configure(
        command: &mut Command,
        home: &Path,
        agent: &Agent<'_>,
        model: &str,
        address: SocketAddr,
        token: &str,
    ) -> Result<()> {
        let config = home.join("config");
        fs::create_dir(&config)?;
        let servers = if agent.tools.is_empty() {
            json!({})
        } else {
            let abot = std::env::current_exe()?;
            json!({"abot":{
                "command": abot.to_str().ok_or(Error::InvalidProfile)?,
                "args": ["mcp", "--root", agent.root.to_str().ok_or(Error::InvalidProfile)?]
            }})
        };
        fs::write(
            home.join("host.json"),
            json!({"mcpServers":servers}).to_string(),
        )?;
        let tools = |allowed: bool| {
            TOOLS
                .iter()
                .filter(|tool| agent.tools.iter().any(|name| name == **tool) == allowed)
                .map(|name| format!("mcp__abot__{name}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        command
            .env("CLAUDE_CONFIG_DIR", config)
            .env("ANTHROPIC_AUTH_TOKEN", token)
            .env("ANTHROPIC_BASE_URL", format!("http://{address}"))
            .env("CLAUDE_CODE_MAX_RETRIES", "0")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .args([
                "-p",
                "--bare",
                "--strict-mcp-config",
                "--mcp-config",
                "host.json",
                "--no-session-persistence",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "dontAsk",
                "--tools",
                "",
            ])
            .arg("--allowedTools")
            .arg(tools(true))
            .arg("--disallowedTools")
            .arg(tools(false))
            .arg("--max-turns")
            .arg(agent.max_turns.to_string())
            .args(["--model", model]);
        Ok(())
    }

    pub(super) fn result(code: i32, bytes: &[u8], declared: &[String]) -> Result<String> {
        let events = serde_json::Deserializer::from_slice(bytes)
            .into_iter::<Value>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| Error::AgentFailed)?;
        let inits = events
            .iter()
            .filter(|event| event["type"] == "system" && event["subtype"] == "init")
            .collect::<Vec<_>>();
        let ([init], Some((reply, earlier))) = (inits.as_slice(), events.split_last()) else {
            return Err(Error::AgentFailed);
        };
        if reply["type"] != "result" || earlier.iter().any(|event| event["type"] == "result") {
            return Err(Error::AgentFailed);
        }
        // The host still answers and reports success when its MCP server is missing.
        if !ready(init, declared) {
            return Err(Error::AgentFailed);
        }
        // Error responses can contain gateway text even under subtype "success".
        if reply["subtype"] == "error_max_turns" {
            return Err(Error::TurnLimit);
        }
        if code != 0
            || reply["subtype"] != "success"
            || reply["is_error"] != false
            || !reply["permission_denials"]
                .as_array()
                .is_some_and(Vec::is_empty)
        {
            return Err(Error::AgentFailed);
        }
        reply["result"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .ok_or(Error::AgentFailed)
    }

    fn ready(init: &Value, declared: &[String]) -> bool {
        let (Some(servers), Some(tools)) =
            (init["mcp_servers"].as_array(), init["tools"].as_array())
        else {
            return false;
        };
        let connected = match servers.as_slice() {
            [] => declared.is_empty(),
            [server] => {
                !declared.is_empty() && server["name"] == "abot" && server["status"] == "connected"
            }
            _ => false,
        };
        let expected = declared
            .iter()
            .map(|name| Value::from(format!("mcp__abot__{name}")))
            .collect::<Vec<_>>();
        connected
            && tools.iter().all(|tool| expected.contains(tool))
            && expected.iter().all(|tool| tools.contains(tool))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_echoes_distinguish_literal_addresses_and_ports() {
        let gateway = "10.0.0.1:8080".parse().unwrap();
        assert!(mentions_gateway("http://10.0.0.1:8080/", gateway));
        assert!(mentions_gateway("Gateway 10.0.0.1.", gateway));
        assert!(!mentions_gateway(
            "110.0.0.1:8080, 10.0.0.10, 10.0.0.123",
            gateway
        ));
        assert!(mentions_gateway(
            "10.0.0.1",
            "[::ffff:10.0.0.1]:8080".parse().unwrap()
        ));
        let mapped = "[::ffff:a00:1]:8080".parse().unwrap();
        for gateway in [gateway, mapped] {
            for text in [
                "Address ::ffff:a00:1:8080",
                "Address ::FFFF:A00:1:8080: unavailable",
                "http://[::ffff:a00:1]:8080/",
                "::ffff:10.0.0.1:8080",
            ] {
                assert!(mentions_gateway(text, gateway), "{text}");
            }
            for text in [
                "::ffff:a00:10, ::ffff:a00:2:8080",
                "http://[::ffff:a00:1:8080]/",
            ] {
                assert!(!mentions_gateway(text, gateway), "{text}");
            }
        }
        let gateway = "[fd00::1]:8080".parse().unwrap();
        for text in [
            "http://[fd00::1]:8080/",
            "Address FD00:0::1.",
            "fd00::1:8080",
            "http://fd00::1:8080/v1",
            "Address FD00:0::1:8080.",
            "fd00:0:0:0:0:0:0:1:8080",
            "Address FD00:0::1:8080: unavailable",
            "gateway:FD00:0::1:8080",
            "FD00:0::1: unavailable",
            "[FD00:0::1:8080](https://example.com)",
        ] {
            assert!(mentions_gateway(text, gateway), "{text}");
        }
        for text in [
            "fd00::10, [fd00::100]:8080",
            "fd00::10:8080, fd00::2:8080",
            "fd00::1:80, fd00::1:9090",
            "fd00::10: unavailable",
            "http://[fd00::1:8080]:8443/",
            "http://[fd00::1:8080]/",
            "[fd00::1:8080]:8443",
        ] {
            assert!(!mentions_gateway(text, gateway), "{text}");
        }
    }
}
