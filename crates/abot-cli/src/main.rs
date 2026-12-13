use abot_core::{Bot, Error, Outcome, Result};
use abot_runners::OfflineChat;
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;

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
            let bot = Bot::load(&root, id)?;
            let receipt = bot.run(now, &chat)?;
            println!("{}", json!(receipt));
            if matches!(receipt.outcome, Outcome::Failed { .. }) {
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
            eprintln!("{}", json!({"reason":error}));
            ExitCode::from(if error == Error::Busy { 75 } else { 1 })
        }
    }
}
