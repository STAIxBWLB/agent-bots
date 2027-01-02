//! Run one pinned host for the entire tool loop. The parent alone publishes output.
use super::relay::Relay;
use abot_core::{Agent, Error, MAX_INPUT, MAX_OUTPUT, Request, Result, status::TOOLS};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

// Covers every event in the tool loop. `MAX_OUTPUT` limits the reply.
const MAX_EVENTS: usize = 16 * MAX_INPUT;

#[derive(Clone, Copy, Deserialize)]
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
        if !super::allowed_address(address)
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
        fs::create_dir(home.join("config"))?;
        fs::create_dir(home.join("tmp"))?;
        let mut probe = match self.host {
            Host::Claude => {
                let mut probe = Command::new(&executable);
                probe.env_clear().current_dir(home);
                probe
            }
            Host::Codex => codex::command(&executable, home),
        };
        probe.arg("--version");
        let (code, version) =
            super::process::capture(&mut probe, &[], deadline, 4096, request.lock)?;
        if code != 0 {
            return Err(Error::AgentFailed);
        }
        let expected = match self.host {
            Host::Claude => format!("{} (Claude Code)", self.version),
            Host::Codex => format!("codex-cli {}", self.version),
        };
        if version.trim_ascii_end() != expected.as_bytes() {
            return Err(Error::HostVersionMismatch);
        }
        let key_file = self
            .key_file
            .as_deref()
            .ok_or(Error::CredentialUnavailable)?;
        let token = super::read_key(key_file)?;
        let mut command = Command::new(&executable);
        command
            .env_clear()
            .current_dir(home)
            .env("PATH", "/usr/bin:/bin")
            .env(key, value)
            .env("HOME", home)
            .env("TMPDIR", home.join("tmp"));
        let relay = match self.host {
            Host::Claude => {
                claude::configure(&mut command, home, agent, &self.model, address, &token)?;
                None
            }
            Host::Codex => {
                // Codex has no request limit, and its events do not show every
                // request. It reaches the gateway only through a counting relay.
                let relay = Relay::start(address, &token, agent.max_turns)?;
                codex::configure(
                    &mut command,
                    home,
                    agent,
                    &self.model,
                    relay.address(),
                    relay.token(),
                )?;
                Some(relay)
            }
        };
        if matches!(self.host, Host::Codex) {
            codex::check_settings(&executable, home, deadline, request.lock)?;
        }
        let input = json!({"skill":skill,"task":request.task,"input":request.input}).to_string();
        let mut turn = codex::Turn::default();
        let within_limit = || match &relay {
            Some(relay) if relay.exceeded() => Err(Error::TurnLimit),
            _ => Ok(()),
        };
        let mut exchange = || {
            super::process::exchange(
                &mut command,
                input.as_bytes(),
                false,
                deadline,
                MAX_EVENTS,
                request.lock,
                &mut |line| {
                    within_limit()?;
                    match (self.host, line) {
                        (Host::Codex, Some(line)) => turn.event(line),
                        _ => Ok(()),
                    }
                },
            )
        };
        let ended = match &relay {
            Some(relay) => relay.serve(exchange),
            None => exchange(),
        };
        // The host can end in any way, even with success, right after the refusal.
        if !matches!(ended, Err(Error::Timeout | Error::Interrupted)) {
            within_limit()?;
        }
        let (code, bytes) = ended?;
        let text = match self.host {
            Host::Claude => claude::result(code, &bytes, agent.tools)?,
            Host::Codex => turn.result(code)?,
        };
        // The address check is slow on very long text, so bound the reply first.
        if text.len() > MAX_OUTPUT {
            return Err(Error::OutputTooLarge);
        }
        if text.contains(&token)
            || mentions_gateway(&text, address.ip())
            || text.contains(key_file.to_str().ok_or(Error::InvalidProfile)?)
        {
            return Err(Error::InvalidOutput);
        }
        Ok(text)
    }
}

fn mentions_gateway(text: &str, gateway: IpAddr) -> bool {
    let gateway = gateway.to_canonical();
    let literal = gateway.to_string();
    let dotted = gateway.is_ipv4()
        && text
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|part| part.trim_matches('.'))
            .any(|part| parse_ip(part).map_or(part.contains(&literal), |ip| ip == gateway));
    // An IPv4 gateway can also be written as a mapped IPv6 address.
    dotted
        || text
            .split(|c: char| !(c.is_ascii_hexdigit() || matches!(c, ':' | '.')))
            .filter(|run| run.contains(':'))
            .any(|run| {
                let at = run.as_ptr() as usize - text.as_ptr() as usize;
                let word = |c: char| c.is_ascii_alphanumeric();
                let glued = (
                    text[..at].ends_with(word),
                    text[at + run.len()..].starts_with(word),
                );
                // A malformed run is refused if it holds the literal, unless more digits follow.
                let malformed = || gateway.is_ipv6() && parse_ip(run.trim_matches('.')).is_none();
                let literal_ends = |(at, _)| {
                    !run[at + literal.len()..].starts_with(|c: char| c.is_ascii_hexdigit())
                };
                contains_ip(run, glued, gateway)
                    || malformed() && run.match_indices(&literal).any(literal_ends)
            })
}

fn parse_ip(text: &str) -> Option<IpAddr> {
    text.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// Whether any part of `run` between two group boundaries reads as `ip`.
/// Ports and brackets are ignored on purpose, because a port or a label can
/// also be read as an address group. Longer addresses that contain `ip` match.
/// `glued` tells whether a word continues before and after `run`.
fn contains_ip(run: &str, glued: (bool, bool), ip: IpAddr) -> bool {
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    let mut start = 0;
    for group in run.split([':', '.']) {
        let end = start + group.len();
        // Part of a word or an overlong number is no address group, so an
        // address may also start or end inside it.
        let broken = group.len() > 4 || glued.0 && start == 0 || glued.1 && end == run.len();
        starts.push(start);
        if broken {
            starts.extend((start + 1).max(end.saturating_sub(4))..=end);
            ends.extend(start..end.min(start + 5));
        }
        ends.push(end);
        start = end + 1;
    }
    starts.iter().any(|&start| {
        ends[ends.partition_point(|&end| end <= start)..]
            .iter()
            // No spelling of an address is longer than 45 bytes.
            .take_while(|&&end| end <= start + 45)
            .any(|&end| parse_ip(&run[start..end]) == Some(ip))
    })
}

/// The command and arguments of the bundled read-only MCP server.
fn server(agent: &Agent<'_>) -> Result<Value> {
    let abot = std::env::current_exe()?;
    Ok(json!({
        "command": abot.to_str().ok_or(Error::InvalidProfile)?,
        "args": ["mcp", "--root", agent.root.to_str().ok_or(Error::InvalidProfile)?]
    }))
}

mod claude {
    use super::*;

    pub(super) fn configure(
        command: &mut Command,
        home: &Path,
        agent: &Agent<'_>,
        model: &str,
        address: SocketAddr,
        token: &str,
    ) -> Result<()> {
        let config = home.join("config");
        let servers = if agent.tools.is_empty() {
            json!({})
        } else {
            json!({"abot": server(agent)?})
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

    pub(super) fn ready(init: &Value, declared: &[String]) -> bool {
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

mod codex {
    use super::*;

    const KEY: &str = "ABOT_GATEWAY_KEY";

    pub(super) fn configure(
        command: &mut Command,
        home: &Path,
        agent: &Agent<'_>,
        model: &str,
        address: SocketAddr,
        token: &str,
    ) -> Result<()> {
        // Codex warns if this is inside TMPDIR.
        let config = home.join("config");
        // The built-in catalog changes the tools by model name, and some models
        // get a file tool. Replacing it gives every model the same tools. The
        // catalog cannot be empty, so its only entry is a name nobody requests.
        let catalog = config.join("models.json");
        fs::write(
            &catalog,
            json!({"models":[{
                "slug": "abot-unused",
                "display_name": "abot-unused",
                "supported_reasoning_levels": [],
                "shell_type": "disabled",
                "visibility": "none",
                "supported_in_api": false,
                "priority": 0,
                "support_verbosity": false,
                "truncation_policy": {"mode": "tokens", "limit": 10000},
                "experimental_supported_tools": [],
                "base_instructions": ""
            }]})
            .to_string(),
        )?;
        let mut servers = json!({});
        if !agent.tools.is_empty() {
            let mut abot = server(agent)?;
            abot["enabled_tools"] = json!(agent.tools);
            abot["required"] = json!(true);
            servers["abot"] = abot;
        }
        let settings = json!({
            "model": model,
            "model_provider": "abot",
            "model_catalog_json": catalog.to_str().ok_or(Error::InvalidProfile)?,
            "approval_policy": "never",
            "sandbox_mode": "read-only",
            "web_search": "disabled",
            "project_doc_max_bytes": 0,
            "check_for_update_on_startup": false,
            "analytics": {"enabled": false},
            "agents": {"enabled": false},
            "model_providers": {"abot": {
                "name": "abot",
                "base_url": format!("http://{address}/v1"),
                "env_key": KEY,
                "wire_api": "responses",
                "request_max_retries": 0,
                "stream_max_retries": 0
            }},
            "features": {
                "apps": false,
                "browser_use": false,
                "goals": false,
                "hooks": false,
                "image_generation": false,
                "memories": false,
                "plugins": false,
                // A snapshot would hold the exported key.
                "shell_snapshot": false,
                "shell_tool": false,
                "sleep_tool": false,
                "tool_suggest": false,
                "unified_exec": false,
                "view_image": false
            },
            "mcp_servers": servers
        });
        fs::write(
            config.join("config.toml"),
            toml::to_string(&settings).map_err(|_| Error::InvalidProfile)?,
        )?;
        command.env("CODEX_HOME", config).env(KEY, token).args([
            "exec",
            "--strict-config",
            "--ephemeral",
            "--skip-git-repo-check",
            "--ignore-rules",
            "--json",
            "-",
        ]);
        Ok(())
    }

    /// Codex without the key. It uses the account's own home if none is set,
    /// even to print its version.
    pub(super) fn command(executable: &Path, home: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .current_dir(home)
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("TMPDIR", home.join("tmp"))
            .env("CODEX_HOME", home.join("config"));
        command
    }

    /// Codex merges system and managed settings with the private ones. They can
    /// add MCP servers or replace the gateway, so refuse any before the prompt.
    pub(super) fn check_settings(
        executable: &Path,
        home: &Path,
        deadline: Instant,
        lock: &fs::File,
    ) -> Result<()> {
        let input = [
            json!({"id":1,"method":"initialize",
                "params":{"clientInfo":{"name":"abot","version":env!("CARGO_PKG_VERSION")}}}),
            json!({"method":"initialized"}),
            json!({"id":2,"method":"configRequirements/read"}),
            json!({"id":3,"method":"config/read","params":{"includeLayers":true}}),
        ]
        .map(|message| format!("{message}\n"))
        .concat();
        let (mut unmanaged, mut private) = (None, None);
        let ended = super::super::process::exchange(
            command(executable, home).args(["app-server", "--strict-config"]),
            input.as_bytes(),
            true,
            deadline,
            MAX_INPUT,
            lock,
            &mut |line| {
                let Some(line) = line else {
                    return Ok(());
                };
                let message: Value =
                    serde_json::from_slice(line).map_err(|_| Error::AgentFailed)?;
                let result = &message["result"];
                if message["id"] == 2 {
                    unmanaged = Some(result.get("requirements") == Some(&Value::Null));
                } else if message["id"] == 3 {
                    private = Some(result["layers"].as_array().is_some_and(|layers| {
                        let user = |layer: &&Value| layer["name"]["type"] == "user";
                        layers.iter().filter(user).count() == 1
                            && layers
                                .iter()
                                .all(|layer| user(&layer) || layer["config"] == json!({}))
                    }));
                }
                // The server never ends by itself. Stop it once both are known.
                match (unmanaged, private) {
                    (Some(_), Some(_)) => Err(Error::AgentFailed),
                    _ => Ok(()),
                }
            },
        );
        match (unmanaged, private, ended) {
            (Some(true), Some(true), _) => Ok(()),
            (None, _, Err(e)) | (_, None, Err(e)) => Err(e),
            _ => Err(Error::AgentFailed),
        }
    }

    /// The state of the one turn, updated with each event while the host runs.
    #[derive(Default)]
    pub(super) struct Turn {
        reply: Option<String>,
        completed: bool,
    }

    impl Turn {
        pub(super) fn event(&mut self, line: &[u8]) -> Result<()> {
            let event: Value = serde_json::from_slice(line).map_err(|_| Error::AgentFailed)?;
            // The completion must be the last event.
            if self.completed || event["type"] == "turn.failed" {
                return Err(Error::AgentFailed);
            }
            self.completed = event["type"] == "turn.completed";
            let Some(item) = event.get("item") else {
                return Ok(());
            };
            match item["type"].as_str() {
                Some("agent_message") if event["type"] == "item.completed" => {
                    self.reply = item["text"]
                        .as_str()
                        .filter(|_| matches!(item["phase"].as_str(), None | Some("final_answer")))
                        .map(str::to_owned);
                }
                Some("agent_message" | "reasoning" | "error") => {}
                // Every other item, known or not, is a tool call. Text before
                // it is a comment, not the reply.
                _ => self.reply = None,
            }
            Ok(())
        }

        pub(super) fn result(self, code: i32) -> Result<String> {
            self.reply
                .filter(|text| code == 0 && self.completed && !text.trim().is_empty())
                .ok_or(Error::AgentFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_echoes_ignore_ports_and_brackets() {
        let gateway = "10.0.0.1".parse().unwrap();
        for text in [
            "http://10.0.0.1:8080/",
            "Gateway 10.0.0.1.",
            "10.0.0.1:9090",
            "db:::ffff:a00:1",
            "::ffff:a00:1:9090",
        ] {
            assert!(mentions_gateway(text, gateway), "{text}");
        }
        for text in [
            "110.0.0.1:8080, 10.0.0.10, 10.0.0.123",
            "::ffff:a00:10, ::ffff:a00:2, ::a00:1",
        ] {
            assert!(!mentions_gateway(text, gateway), "{text}");
        }
        assert!(mentions_gateway(
            "10.0.0.1",
            "::ffff:10.0.0.1".parse().unwrap()
        ));
        let gateway = "fd00::1".parse().unwrap();
        for text in [
            "http://[fd00::1:8080](https://example.com)",
            "http://[fd00::1:8080][node]\n\n[node]: /status",
            "http://[fd00::1:8080 timed out",
            "Latency [fd00::1:8080]:120000ms",
            "abcfd00::1",
            "fd00::1error",
            "fd00::1:80800",
            "fd00::10000",
            // Longer addresses that contain the gateway are refused on purpose.
            "fd00::1:9090",
            "http://[fd00::1:8080]/",
            "ssh://git@[fd00::1:8080]/repo.git",
            "[fd00::1:8080]:8443",
            "db:fd00::1",
            "2001:db8:fd00::1",
            "2001:db8:fd00::1:8080/128",
        ] {
            assert!(mentions_gateway(text, gateway), "{text}");
        }
        for text in [
            "fd00::10, [fd00::100]:8080",
            "fd00::10:8080, fd00::10:18080, fd00::2:8080",
            "fd00::10: unavailable",
            "fd00:1::1, fd01::1, 2001:db8::1",
        ] {
            assert!(!mentions_gateway(text, gateway), "{text}");
        }
        let gateway = "::1".parse().unwrap();
        for text in [
            "node::1",
            // Malformed text that holds the literal is not taken for another address.
            "1.1::1",
            "::10::1",
            "1::1:",
            "fd00::1: unavailable",
            "fd00::1:08080",
        ] {
            assert!(mentions_gateway(text, gateway), "{text}");
        }
        for text in ["2001:db8::1, fd00::1:8080", "fd00::1.", "::10: ok"] {
            assert!(!mentions_gateway(text, gateway), "{text}");
        }
        let gateway = "fd00::".parse().unwrap();
        assert!(mentions_gateway("fd00:::8080", gateway));
        assert!(mentions_gateway("fd00::error", gateway));
        assert!(!mentions_gateway("fd00::1", gateway));
    }

    #[test]
    fn ipv6_gateway_echoes_are_found_in_every_position() {
        for (gateway, spellings, others) in [
            (
                "fd00::1",
                &["fd00::1", "FD00:0::1", "fd00:0:0:0:0:0:0:1"][..],
                &["fd00::10", "fd00::2", "fd00:1::1", "2001:db8::1"][..],
            ),
            (
                "::1",
                &["::1", "0:0::1", "0:0:0:0:0:0:0:1"],
                &["::10", "::2", "fd00::12", "2001:db8::a"],
            ),
            (
                "::ffff:a00:1",
                &["::ffff:a00:1", "::FFFF:0A00:1", "::ffff:10.0.0.1"],
                &["::ffff:a00:10", "::ffff:a00:2", "::ffff:10.0.0.10"],
            ),
            (
                "10.0.0.1",
                &["::ffff:a00:1", "0:0::ffff:a00:1", "::ffff:10.0.0.1"],
                &["::ffff:a00:10", "::ffff:a00:2", "::ffff:10.0.0.10"],
            ),
        ] {
            let gateway = gateway.parse().unwrap();
            // "node" ends in hexadecimal letters, "error" starts with one and
            // "db" and "cafe" look like address groups.
            for before in [
                "",
                "at ",
                "(",
                "[",
                "http://[",
                "ssh://git@[",
                "gateway:",
                "node:",
                "db:",
                "cafe:",
                "2001:db8:",
                "http://",
                "wait...",
                "Done...",
                "주소",
            ] {
                for after in [
                    "",
                    " ok",
                    ".",
                    ")",
                    ":",
                    ": ok",
                    ":error",
                    "...error",
                    ".:",
                    "/v1",
                    "/128",
                    "]",
                    "]/",
                    "]:8443",
                    "][node]",
                    "](/x)",
                    "입니다",
                ] {
                    for (hosts, expected) in [(spellings, true), (others, false)] {
                        for host in hosts {
                            for port in ["", ":8080", ":08080", ":9090", ":18080"] {
                                let text = format!("{before}{host}{port}{after}");
                                assert_eq!(mentions_gateway(&text, gateway), expected, "{text}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn claude_init_lists_exactly_the_declared_tools() {
        let declared = ["abot_list".to_owned(), "abot_show".to_owned()];
        let ready = |tools: &[&str]| {
            let init = serde_json::json!({
                "mcp_servers": [{"name": "abot", "status": "connected"}],
                "tools": tools,
            });
            claude::ready(&init, &declared)
        };
        assert!(ready(&["mcp__abot__abot_list", "mcp__abot__abot_show"]));
        assert!(ready(&["mcp__abot__abot_show", "mcp__abot__abot_list"]));
        assert!(!ready(&["mcp__abot__abot_show"]));
    }
}
