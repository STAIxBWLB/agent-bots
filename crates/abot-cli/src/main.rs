use abot_core::{Bot, Error, Outcome, Result};
use abot_runners::OfflineChat;
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;

// Keep guidance independent of declaration values, file contents and source errors.
fn next_step(error: Error) -> &'static str {
    match error {
        Error::BotNotFound => "Check the workspace and the id in .abot/bots/<id>.toml.",
        Error::ForbiddenCommands => "Remove all entries from access.allow_cmds for chat.",
        Error::ForbiddenTools => "Remove all entries from access.mcp_tools for chat.",
        Error::InvalidDeclaration => "Check the bot id, TOML schema, chat settings and limits.",
        Error::ConfirmationRequired => {
            "Review the declaration, run abot validate and confirm its fingerprint with abot enable."
        }
        Error::PiiRequiresOnPrem => "Select an on-premises loopback profile for this run kind.",
        Error::InvalidProfile => {
            "Check the run kind and loopback profile in the suite abot/config.toml."
        }
        Error::Busy => "Retry after the current run finishes.",
        Error::StateUnavailable => "Check workspace access and the integrity of .abot/state.",
        Error::PathViolation => {
            "Check for links and overlapping or hidden paths before reconfirming."
        }
        Error::InvalidInput => "Check the input files for valid UTF-8 and the input size limit.",
        Error::SkillUnavailable => "Check that askill resolve returns a readable skill file.",
        Error::Timeout => "Check the skill resolver and stub response time against timeout_sec.",
        Error::ChatFailed => "Check the configured loopback stub and its HTTP status.",
        Error::InvalidOutput => {
            "Check for one complete assistant text response without tool calls."
        }
        Error::OutputTooLarge => "Reduce the response to fit the wire and artifact limits.",
    }
}

fn execute(args: &[&str]) -> Result<u8> {
    let root = env::current_dir()?;
    match args {
        ["validate", id] => {
            let bot = Bot::load(&root, id)?;
            println!("{}", json!({"fingerprint": bot.fingerprint()}));
        }
        ["enable", id, "--confirm", confirm] => {
            Bot::load(&root, id)?.enable(confirm)?;
            println!("{}", json!({"enabled": true}));
        }
        ["run", id] => {
            let suite = env::var_os("ASUITE_HOME")
                .map(PathBuf::from)
                .or_else(|| env::home_dir().map(|home| home.join(".agenthub/suite")))
                .ok_or(Error::InvalidProfile)?;
            let chat = OfflineChat {
                config: suite.join("abot/config.toml"),
            };
            let now = SystemTime::UNIX_EPOCH
                .elapsed()
                .map_err(|_| Error::StateUnavailable)?
                .as_secs();
            let receipt = Bot::run(&root, id, now, &chat)?;
            println!("{}", json!(receipt));
            if let Outcome::Failed { reason, .. } = receipt.outcome {
                eprintln!("{}", json!({"next":next_step(reason)}));
                return Ok(1);
            }
        }
        _ => {
            eprintln!(
                "usage: abot validate <id> | enable <id> --confirm <fingerprint> | run <id> [--json]"
            );
            return Ok(2);
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let Some(args) = args.iter().map(|s| s.to_str()).collect::<Option<Vec<_>>>() else {
        return ExitCode::from(2);
    };
    match execute(args.strip_suffix(&["--json"]).unwrap_or(&args)) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("{}", json!({"reason":error,"next":next_step(error)}));
            ExitCode::from(if error == Error::Busy { 75 } else { 1 })
        }
    }
}
