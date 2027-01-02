mod mcp;

use abot_core::{Bot, Error, Outcome, Result};
use abot_runners::OfflineRunner;
use serde_json::json;
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

// Keep guidance independent of declaration values, file contents and source errors.
fn next_step(error: Error) -> &'static str {
    match error {
        Error::BotNotFound => "Check the workspace and the id in .abot/bots/<id>.toml.",
        Error::ForbiddenCommands => {
            "Omit access.allow_cmds or leave it empty. Bots cannot run shell commands."
        }
        Error::ForbiddenTools => "Check access.mcp_tools against the runner allowlist.",
        Error::InvalidDeclaration => "Check the bot id, TOML schema, runner settings and limits.",
        Error::ConfirmationRequired => {
            "Review the declaration, run abot validate and confirm its fingerprint with abot enable."
        }
        Error::PiiRequiresOnPrem => {
            "Private input needs a profile for this run kind with on_prem = true. Set it only if the endpoint and every model behind it are on premises."
        }
        Error::PrivateInputUnsupported => {
            "Agent hosts cannot process private input. Use an on-premises chat profile for private data."
        }
        Error::HostVersionMismatch => {
            "Check the installed host version against the profile. Run conformance checks before updating the pin."
        }
        Error::AttributionRequired => {
            "Check the native attribution marker for the selected agent host."
        }
        Error::AgentFailed => {
            "Check the host executable, gateway, credentials and tool permissions. If the bot declares tools, check that abot mcp starts in the workspace. Codex is also refused while system or managed settings exist, such as /etc/codex/config.toml."
        }
        Error::TurnLimit => "Check the model request count against max_turns.",
        Error::RelayUnavailable => {
            "Codex runs through a relay inside abot. Check that abot may listen on a free port of 127.0.0.1 and that the system can start more threads and open more files."
        }
        Error::InvalidProfile => {
            "Check the run kind and matching profile in the suite abot/config.toml. Set model, and set address to a loopback, private IPv4 or unique local IPv6 address with a port and no zone. Agents also need host, version and binary. Check the binary path, owner and permissions. The path must be absolute and point to an executable owned by you or root with no group or other write access."
        }
        Error::Busy => "Retry after the current run finishes.",
        Error::CleanupFailed => {
            "Check permissions on the directory named by private_dir in .abot/state/<id>.json before retrying."
        }
        Error::StateUnavailable => "Check workspace access and the integrity of .abot/state.",
        Error::PathViolation => {
            "Check for links, overlapping or hidden paths, and any private_dir entry in .abot/state/<id>.json before reconfirming."
        }
        Error::InvalidInput => "Check the input files for valid UTF-8 and the input size limit.",
        Error::InvalidOffset => "Use +HH:MM or -HH:MM with hours 00 to 23 and minutes 00 to 59.",
        Error::InvalidReference => {
            "Check the reference file size, JSONL fields, item paths and unique dates."
        }
        Error::SkillUnavailable => "Check that askill resolve returns a readable skill file.",
        Error::Interrupted => "Run interrupted by a signal. Check bot status before retrying.",
        Error::Timeout => "Check the skill resolver and runner response time against timeout_sec.",
        Error::ChatFailed => {
            "Check that the chat endpoint in the suite profile is reachable, accepts the credential and returns a success status."
        }
        Error::CredentialUnavailable => {
            "The key file is missing, unsafe or malformed. Set key_file in the suite profile to the absolute path of a regular file, not a link, that you own with mode 0600 and that holds 1 to 4096 visible ASCII characters."
        }
        Error::InvalidOutput => {
            "Check the response format and return nonempty text without the configured key. For agent runs, also remove the gateway address (including the IP alone) and the key file path."
        }
        Error::OutputTooLarge => "Reduce the response to fit the wire and artifact limits.",
    }
}

// One line in the field order of the documented contract.
fn manifest() -> String {
    let tools = abot_core::status::TOOLS.map(|name| json!({"name":name,"readOnly":true}));
    format!(
        r#"{{"name":"abot","version":{},"mcp":{}}}"#,
        json!(env!("CARGO_PKG_VERSION")),
        json!({"server":"abot","tools":tools})
    )
}

fn usage() -> Result<u8> {
    eprintln!(
        "usage: abot validate <id> | enable <id> --confirm <fingerprint> | run <id> [--json] | compare <id> --reference <file> --utc-offset <+HH:MM|-HH:MM> | mcp [--root <absolute-path>] | manifest --json"
    );
    Ok(2)
}

fn execute(args: &[&str]) -> Result<u8> {
    // The manifest needs its --json flag and no working directory.
    if args == ["manifest", "--json"] {
        writeln!(io::stdout().lock(), "{}", manifest())?;
        return Ok(0);
    }
    if args.iter().find(|arg| **arg != "--json") == Some(&"manifest") {
        return usage();
    }
    let args = args.strip_suffix(&["--json"]).unwrap_or(args);
    let root = env::current_dir()?;
    match args {
        ["--version"] => writeln!(io::stdout().lock(), "abot {}", env!("CARGO_PKG_VERSION"))?,
        ["mcp"] => mcp::serve(&root)?,
        ["mcp", "--root", dir] if Path::new(dir).is_absolute() => mcp::serve(Path::new(dir))?,
        ["validate", id] => {
            let bot = Bot::load(&root, id)?;
            println!("{}", json!({"fingerprint": bot.fingerprint()}));
        }
        ["enable", id, "--confirm", confirm] => {
            Bot::enable_at(&root, id, confirm)?;
            println!("{}", json!({"enabled": true}));
        }
        ["compare", id, "--reference", file, "--utc-offset", offset] => {
            let report = abot_core::compare(&root, id, Path::new(file), offset)?;
            let mut output = json!(report);
            let matches = report.matches();
            if !matches {
                output["next"] =
                    json!("Check the reference and successful receipts for each unmatched date.");
            }
            writeln!(io::stdout().lock(), "{output}")?;
            return Ok(u8::from(!matches));
        }
        ["run", id] => {
            abot_runners::install_interrupts()?;
            let suite = env::var_os("ASUITE_HOME")
                .map(PathBuf::from)
                .or_else(|| env::home_dir().map(|home| home.join(".agenthub/suite")))
                .ok_or(Error::InvalidProfile)?;
            let runner = OfflineRunner {
                config: suite.join("abot/config.toml"),
            };
            let now = SystemTime::UNIX_EPOCH
                .elapsed()
                .map_err(|_| Error::StateUnavailable)?
                .as_secs();
            let receipt = Bot::run(&root, id, now, &runner)?;
            let mut public = json!(receipt);
            if let Some(fields) = public.as_object_mut() {
                fields.remove("items");
            }
            let printed = writeln!(io::stdout().lock(), "{public}");
            if let Outcome::Failed { reason, .. } = receipt.outcome {
                let mut diagnostic = json!({"next": next_step(reason)});
                if printed.is_err() {
                    diagnostic["reason"] = json!(reason);
                }
                let _ = writeln!(io::stderr().lock(), "{diagnostic}");
                return Ok(1);
            }
        }
        _ => return usage(),
    }
    Ok(0)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let Some(args) = args.iter().map(|s| s.to_str()).collect::<Option<Vec<_>>>() else {
        eprintln!(
            "{}",
            json!({"reason":"non_utf8_argument","next":"Pass only UTF-8 arguments to abot."})
        );
        return ExitCode::from(2);
    };
    match execute(&args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("{}", json!({"reason":error,"next":next_step(error)}));
            ExitCode::from(match error {
                Error::Busy => 75,
                Error::InvalidOffset => 2,
                _ => 1,
            })
        }
    }
}
