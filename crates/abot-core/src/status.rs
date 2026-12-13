//! Read-only projections. Do not return raw declarations, state, filenames or log text.
use super::{Bot, Error, Result, State, digest, identifier, storage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const TOOLS: [&str; 4] = ["abot_list", "abot_show", "abot_runs", "abot_logs"];

pub fn list(root: &Path) -> Result<Value> {
    let dir = storage::checked(root, Path::new(".abot/bots"))?;
    let mut ids = Vec::new();
    for file in fs::read_dir(dir)? {
        let path = file?.path();
        if path.extension().is_some_and(|ext| ext == "toml")
            && let Some(id) = path.file_stem().and_then(|s| s.to_str())
            && identifier(id)
            && Bot::load(root, id).is_ok()
        {
            ids.push(id.to_owned());
        }
    }
    ids.sort();
    Ok(json!({"bots":ids}))
}

fn state_dir(root: &Path) -> Result<Option<PathBuf>> {
    let dir = storage::checked(root, Path::new(".abot/state"))?;
    Ok(dir.try_exists()?.then_some(dir))
}

pub fn show(root: &Path, id: &str) -> Result<Value> {
    let bot = Bot::load(root, id)?;
    let mut state = State::default();
    if let Some(dir) = state_dir(root)? {
        let path = storage::checked(&dir, Path::new(&format!("{id}.json")))?;
        if path.try_exists()? {
            state = serde_json::from_str(&storage::read_text(&path, 4096)?)
                .map_err(|_| Error::StateUnavailable)?;
        }
    }
    Ok(json!({"id":id,"enabled":bot.declaration.enabled,
        "confirmed":state.confirmed == bot.fingerprint(),"paused":state.paused,
        "attempts":state.attempts,"failures":state.failures,"last_attempt":state.last_attempt}))
}

#[derive(Deserialize)]
struct Run {
    bot: String,
    at: u64,
    elapsed_ms: u64,
    status: String,
    reason: Option<String>,
    paused: Option<bool>,
    artifact_sha256: Option<String>,
}

fn hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Run {
    fn project(&self, run_id: &str, detail: bool) -> Result<Value> {
        if !identifier(&self.bot)
            || !matches!(self.status.as_str(), "success" | "failed" | "skipped")
        {
            return Err(Error::StateUnavailable);
        }
        let mut view = json!({"run_id":run_id,"bot":self.bot,"at":self.at,"status":self.status});
        if detail {
            view["elapsed_ms"] = json!(self.elapsed_ms);
            view["paused"] = json!(self.paused);
            view["artifact_sha256"] = json!(self.artifact_sha256.as_deref().filter(|s| hash(s)));
            if let Some(reason) = &self.reason {
                let known = matches!(
                    reason.as_str(),
                    "quota" | "cooldown" | "paused" | "disabled" | "unchanged" | "empty"
                ) || serde_json::from_value::<Error>(json!(reason)).is_ok();
                if known {
                    view["reason"] = json!(reason);
                }
            }
        }
        Ok(view)
    }
}

pub fn runs(root: &Path, bot: Option<&str>, run_id: Option<&str>) -> Result<Value> {
    if bot.is_some_and(|id| !identifier(id)) || run_id.is_some_and(|id| !hash(id)) {
        return Err(Error::InvalidInput);
    }
    let mut rows = BTreeMap::new();
    if let Some(state) = state_dir(root)? {
        let dir = storage::checked(&state, Path::new("runs"))?;
        if dir.try_exists()? {
            for entry in fs::read_dir(&dir)? {
                let name = entry?.file_name();
                let path = Path::new(&name);
                if path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let key = digest(name.as_encoded_bytes());
                if run_id.is_some_and(|requested| requested != key) {
                    continue;
                }
                let file = storage::checked(&dir, path)?;
                let run: Run = serde_json::from_str(&storage::read_text(&file, 4096)?)
                    .map_err(|_| Error::StateUnavailable)?;
                if bot.is_some_and(|id| id != run.bot) {
                    continue;
                }
                let view = run.project(&key, run_id.is_some())?;
                if run_id.is_some() {
                    return Ok(view);
                }
                rows.insert((run.at, key), view);
                if rows.len() > 100 {
                    rows.pop_first();
                }
            }
        }
    }
    if run_id.is_some() {
        return Err(Error::InvalidInput);
    }
    Ok(json!({"runs":rows.into_values().rev().collect::<Vec<_>>()}))
}
