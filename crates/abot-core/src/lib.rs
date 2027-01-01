//! One confirmed, locked bot run. Only the core chooses artifact paths.
mod compare;
pub mod status;
mod storage;

pub use compare::{Comparison, compare};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use storage::{RecordedOutcome, Store, inputs, output, read_text};

pub type Result<T> = std::result::Result<T, Error>;

// Diagnostics cross the CLI and receipt boundary. Never attach source errors or payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    InvalidDeclaration,
    BotNotFound,
    ForbiddenCommands,
    ForbiddenTools,
    ConfirmationRequired,
    PiiRequiresOnPrem,
    PrivateInputUnsupported,
    HostVersionMismatch,
    InvalidProfile,
    Busy,
    StateUnavailable,
    CleanupFailed,
    PathViolation,
    InvalidInput,
    InvalidOffset,
    InvalidReference,
    SkillUnavailable,
    Timeout,
    Interrupted,
    ChatFailed,
    CredentialUnavailable,
    AttributionRequired,
    AgentFailed,
    TurnLimit,
    InvalidOutput,
    OutputTooLarge,
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::StateUnavailable
    }
}

pub const MAX_OUTPUT: usize = 256 * 1024;
pub const MAX_INPUT: usize = 1024 * 1024;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    schema: u8,
    id: String,
    name: String,
    enabled: bool,
    mode: Mode,
    task: String,
    run: Run,
    skills: Skills,
    access: Access,
    limits: Limits,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Observe,
    Report,
    Draft,
    Propose,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    runner: String,
    kind: String,
    pii: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Skills {
    #[serde(rename = "use")]
    names: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    read_paths: Vec<PathBuf>,
    write_paths: Vec<PathBuf>,
    #[serde(default)]
    allow_cmds: Vec<String>,
    #[serde(default)]
    mcp_tools: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_turns: u32,
    timeout_sec: u32,
    max_runs_per_day: u32,
    cooldown_sec: u32,
    pause_after_failures: u32,
}

fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

impl Declaration {
    fn validate(&self, id: &str) -> Result<()> {
        let a = &self.access;
        let l = &self.limits;
        let agent = self.run.runner == "agent";
        if !a.allow_cmds.is_empty() {
            return Err(Error::ForbiddenCommands);
        }
        if a.mcp_tools
            .iter()
            .any(|tool| !agent || !status::TOOLS.contains(&tool.as_str()))
        {
            return Err(Error::ForbiddenTools);
        }
        if self.schema != 1
            || self.id != id
            || self.name.trim().is_empty()
            || self.task.trim().is_empty()
            || !(agent || self.run.runner == "chat")
            || !identifier(&self.run.kind)
            || self.skills.names.len() != 1
            || !identifier(&self.skills.names[0])
            || a.read_paths.is_empty()
            || a.write_paths.len() != usize::from(self.mode != Mode::Observe)
            || l.max_turns == 0
            || l.timeout_sec == 0
            || l.max_runs_per_day == 0
            || l.pause_after_failures == 0
        {
            return Err(Error::InvalidDeclaration);
        }
        for p in a.read_paths.iter().chain(&a.write_paths) {
            storage::validate_relative(p)?;
        }
        if a.read_paths.iter().any(|r| {
            a.write_paths
                .iter()
                .any(|w| r.starts_with(w) || w.starts_with(r))
        }) {
            return Err(Error::PathViolation);
        }
        Ok(())
    }
}

pub struct Agent<'a> {
    pub max_turns: u32,
    pub tools: &'a [String],
    pub commands: &'a [String],
}

pub struct Request<'a> {
    pub agent: Option<Agent<'a>>,
    pub lock: &'a std::fs::File,
    pub private_dir: &'a Path,
    pub kind: &'a str,
    pub pii: bool,
    pub skill: &'a str,
    pub task: &'a str,
    pub input: &'a str,
    pub timeout: Duration,
}

pub use Runner as Chat;

pub trait Runner {
    fn complete(&self, request: Request<'_>) -> Result<String>;
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct State {
    confirmed: String,
    paused: bool,
    failures: u32,
    last_attempt: Option<u64>,
    attempts: u32,
    checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private_dir: Option<PathBuf>,
}

impl State {
    fn protect_pending<T>(&mut self, store: &Store, result: Result<T>) -> Result<T> {
        if self.private_dir.is_some() && matches!(result, Err(Error::PathViolation)) {
            self.paused = true;
            store.save(self)?;
        }
        result
    }

    fn failed(&mut self, limits: &Limits) {
        self.failures = self.failures.saturating_add(1);
        self.paused |= self.failures >= limits.pause_after_failures;
    }

    fn skip(&self, now: u64, limits: &Limits) -> Option<&'static str> {
        if self.paused {
            return Some("paused");
        }
        let last = self.last_attempt?;
        if now / 86400 <= last / 86400 && self.attempts >= limits.max_runs_per_day {
            return Some("quota");
        }
        if now < last.saturating_add(limits.cooldown_sec.into()) {
            return Some("cooldown");
        }
        None
    }
}

#[derive(Serialize)]
pub struct Receipt<'a> {
    bot: &'a str,
    at: u64,
    elapsed_ms: u128,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Skipped {
        reason: &'static str,
    },
    Failed {
        reason: Error,
        paused: bool,
    },
    Success {
        checkpoint: String,
        artifact_sha256: Option<String>,
        items: Vec<String>,
    },
}

pub struct Bot {
    root: PathBuf,
    declaration: Declaration,
    fingerprint: String,
}

impl Bot {
    pub fn load(root: &Path, id: &str) -> Result<Self> {
        if !identifier(id) {
            return Err(Error::InvalidDeclaration);
        }
        let root = root.canonicalize()?;
        let mut file = root.clone();
        for part in [".abot", "bots", &format!("{id}.toml")] {
            file = storage::checked(&file, Path::new(part))?;
            if !file.try_exists()? {
                return Err(Error::BotNotFound);
            }
        }
        let raw = read_text(&file, 64 * 1024).map_err(|_| Error::InvalidDeclaration)?;
        let declaration: Declaration =
            toml::from_str(&raw).map_err(|_| Error::InvalidDeclaration)?;
        declaration.validate(id)?;
        Ok(Self {
            root,
            declaration,
            fingerprint: digest(raw.as_bytes()),
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn verify(&self, confirm: &str) -> Result<()> {
        if confirm != self.fingerprint
            || Self::load(&self.root, &self.declaration.id)?.fingerprint != self.fingerprint
        {
            return Err(Error::ConfirmationRequired);
        }
        Ok(())
    }

    fn prepare(
        root: &Path,
        id: &str,
        store: &Store,
        state: &mut State,
        confirm: Option<&str>,
    ) -> Result<Self> {
        let result = Self::load(root, id).and_then(|bot| {
            if bot.fingerprint != confirm.unwrap_or(&state.confirmed) {
                return Err(Error::ConfirmationRequired);
            }
            bot.recover(store, state)?;
            Ok(bot)
        });
        state.protect_pending(store, result)
    }

    fn recover(&self, store: &Store, state: &mut State) -> Result<()> {
        let Some(path) = &state.private_dir else {
            return Ok(());
        };
        let d = &self.declaration;
        let at = state.last_attempt.ok_or(Error::StateUnavailable)?;
        let recorded = store.reserved_receipt(&d.id, at, path)?;
        store.discard_pending(&d.id, &d.access)?;
        // A path refusal must preserve the reservation and original count.
        let mut recovered = state.clone();
        recovered.private_dir = None;
        match recorded {
            Some(RecordedOutcome::Success { checkpoint, .. }) => {
                recovered.checkpoint = Some(checkpoint);
                recovered.failures = 0;
            }
            Some(RecordedOutcome::Failed { .. }) => recovered.failed(&d.limits),
            None => {
                recovered.failed(&d.limits);
                let receipt = Receipt {
                    bot: &d.id,
                    at,
                    elapsed_ms: 0,
                    outcome: Outcome::Failed {
                        reason: Error::Interrupted,
                        paused: recovered.paused,
                    },
                };
                store.record(&receipt, Some(path))?;
            }
        }
        store.save(&recovered)?;
        *state = recovered;
        Ok(())
    }

    pub fn enable(&self, confirm: &str) -> Result<()> {
        Self::enable_checked(
            &self.root,
            &self.declaration.id,
            confirm,
            Some(&self.fingerprint),
        )
    }

    pub fn enable_at(root: &Path, id: &str, confirm: &str) -> Result<()> {
        Self::enable_checked(root, id, confirm, None)
    }

    fn enable_checked(root: &Path, id: &str, confirm: &str, loaded: Option<&str>) -> Result<()> {
        if !identifier(id) {
            return Err(Error::InvalidDeclaration);
        }
        let root = root.canonicalize()?;
        let (store, mut state) = Store::lock(&root, id)?;
        if loaded.is_some_and(|prior| prior != confirm) {
            return Err(Error::ConfirmationRequired);
        }
        Self::prepare(&root, id, &store, &mut state, Some(confirm))?;
        store.runs()?;
        if state.confirmed != confirm {
            state.checkpoint = None;
        }
        state.confirmed = confirm.into();
        state.paused = false;
        state.failures = 0;
        store.save(&state)
    }

    pub fn run<'a>(
        root: &Path,
        id: &'a str,
        now: u64,
        runner: &impl Runner,
    ) -> Result<Receipt<'a>> {
        if !identifier(id) {
            return Err(Error::InvalidDeclaration);
        }
        let start = Instant::now();
        // Lock the trusted state first so a bad declaration path can still pause the bot.
        let root = root.canonicalize()?;
        let (store, mut state) = Store::lock(&root, id)?;
        let prepared = Self::prepare(&root, id, &store, &mut state, None);
        let attempt = match &prepared {
            Ok(bot) => store
                .runs()
                .and_then(|_| bot.attempt(&store, &mut state, now, runner)),
            Err(Error::PathViolation) if state.private_dir.is_none() => Err(Error::PathViolation),
            Err(error) => return Err(*error),
        };
        // A cleanup failure or a kill during receipt publication must not
        // let a path violation bypass reconfirmation.
        if matches!(attempt, Err(Error::PathViolation)) {
            state.paused = true;
            store.save(&state)?;
        }
        // Publish the real outcome even if cleanup needs another try. Keep
        // the reservation and its original count until both steps succeed.
        let cleanup = store.remove_private(id, &state);
        let mut settled = state.clone();
        settled.private_dir = None;
        if let Ok(bot) = prepared
            && attempt.is_err()
        {
            settled.failed(&bot.declaration.limits);
        }
        let outcome = match attempt {
            Ok(outcome) => outcome,
            Err(reason) => Outcome::Failed {
                reason,
                paused: settled.paused,
            },
        };
        let receipt = Receipt {
            bot: id,
            at: now,
            elapsed_ms: start.elapsed().as_millis(),
            outcome,
        };
        if let Err(error) = store.record(&receipt, state.private_dir.as_deref()) {
            if cleanup.is_err() {
                return state.protect_pending(&store, Err(error));
            }
            settled.paused |= error == Error::PathViolation;
            store.save(&settled)?;
            return Err(error);
        }
        state.protect_pending(&store, cleanup)?;
        // A missing receipt must never cause a retry to skip an uncommitted input.
        if let Outcome::Success { checkpoint, .. } = &receipt.outcome {
            settled.checkpoint = Some(checkpoint.clone());
            settled.failures = 0;
        }
        if state.private_dir.is_some() || matches!(receipt.outcome, Outcome::Failed { .. }) {
            store.save(&settled)?;
        }
        Ok(receipt)
    }

    fn attempt(
        &self,
        store: &Store,
        state: &mut State,
        now: u64,
        runner: &impl Runner,
    ) -> Result<Outcome> {
        let d = &self.declaration;
        if !d.enabled {
            return Ok(Outcome::Skipped { reason: "disabled" });
        }
        if let Some(reason) = state.skip(now, &d.limits) {
            return Ok(Outcome::Skipped { reason });
        }
        let destination = || output(&self.root, &d.access, &d.id);
        destination()?;
        let Some(input) = inputs(&self.root, &d.access.read_paths)? else {
            return Ok(Outcome::Skipped { reason: "empty" });
        };
        let checkpoint = digest(input.json.as_bytes());
        if state.checkpoint.as_ref() == Some(&checkpoint) {
            return Ok(Outcome::Skipped {
                reason: "unchanged",
            });
        }
        let home = store.private_dir(&d.id)?;
        // Reserve an attempt before crossing the runner boundary, including on timeout.
        if state
            .last_attempt
            .is_none_or(|last| now / 86400 > last / 86400)
        {
            state.attempts = 0;
        }
        state.attempts = state.attempts.saturating_add(1);
        state.last_attempt = Some(now);
        state.private_dir = Some(home.path().to_owned());
        store.save(state)?;
        let timeout = Duration::from_secs(d.limits.timeout_sec.into());
        let start = Instant::now();
        let result = runner.complete(Request {
            lock: store.lock_handle(),
            private_dir: home.path(),
            agent: (d.run.runner == "agent").then_some(Agent {
                max_turns: d.limits.max_turns,
                tools: &d.access.mcp_tools,
                commands: &d.access.allow_cmds,
            }),
            kind: &d.run.kind,
            pii: d.run.pii,
            task: &d.task,
            skill: &d.skills.names[0],
            input: &input.json,
            timeout,
        });
        // Recheck even on runner failure. A swapped link must suspend immediately.
        store.runs()?;
        let file = destination()?;
        self.verify(&state.confirmed)?;
        let reply = result?;
        if start.elapsed() > timeout {
            return Err(Error::Timeout);
        }
        if reply.len() > MAX_OUTPUT {
            return Err(Error::OutputTooLarge);
        }
        if reply.trim().is_empty()
            || reply
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(Error::InvalidOutput);
        }
        let artifact_sha256 = if let Some(file) = file {
            storage::atomic(&file, reply.as_bytes())?;
            let actual = read_text(&destination()?.ok_or(Error::PathViolation)?, MAX_OUTPUT)?;
            if actual != reply {
                return Err(Error::InvalidOutput);
            }
            Some(digest(actual.as_bytes()))
        } else {
            None
        };
        Ok(Outcome::Success {
            checkpoint,
            artifact_sha256,
            items: input.items,
        })
    }
}
