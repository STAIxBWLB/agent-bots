use super::{Error, MAX_INPUT, Receipt, Result, State};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use tempfile::{Builder, NamedTempFile, TempDir};

pub(super) fn validate_relative(path: &Path) -> Result<()> {
    let text = path.to_str().ok_or(Error::PathViolation)?;
    if text.split('/').any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
    }) {
        return Err(Error::PathViolation);
    }
    Ok(())
}

// Walk every component, including dangling links. Only a missing leaf is allowed.
pub(super) fn checked(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = root.to_owned();
    let mut parts = relative.components().peekable();
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            return Err(Error::PathViolation);
        };
        path.push(name);
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Ok(m) if m.is_file() && m.nlink() == 1 && parts.peek().is_none() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && parts.peek().is_none() => (),
            _ => return Err(Error::PathViolation),
        }
    }
    Ok(path)
}

fn directory(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = root.to_owned();
    for part in relative.components() {
        path = checked(&path, Path::new(part.as_os_str()))?;
        match fs::create_dir(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !path.symlink_metadata()?.is_dir() {
                    return Err(Error::PathViolation);
                }
            }
            other => other?,
        }
    }
    Ok(path)
}

pub(super) fn read_text(path: &Path, limit: usize) -> Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| Error::InvalidInput)?;
    if text.len() > limit {
        return Err(Error::InvalidInput);
    }
    Ok(text)
}

pub(super) const MAX_ENTRIES: usize = 1024;

// Validated paths have no control characters. Quotes can double their bytes,
// plus two delimiters and a comma per ID, brackets and the old receipt budget.
pub(super) const MAX_RECEIPT: usize = 2 * MAX_INPUT + 3 * MAX_ENTRIES + 2 + 4096;

pub(super) struct Inputs {
    pub json: String,
    pub items: Vec<String>,
}

pub(super) fn inputs(root: &Path, paths: &[PathBuf]) -> Result<Option<Inputs>> {
    // A declared directory gives each child its own ID. Descendants keep that
    // ID, but only a file that enters the checkpoint contributes an item.
    let mut pending: Vec<_> = paths.iter().cloned().map(|p| (p, None)).collect();
    let mut items = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut remaining = MAX_INPUT;
    // Bound traversal as well as payload size, including empty directories.
    let mut entries = MAX_ENTRIES;
    while let Some((relative, item)) = pending.pop() {
        entries = entries.checked_sub(1).ok_or(Error::InvalidInput)?;
        validate_relative(&relative)?;
        let path = checked(root, &relative)?;
        if path.is_dir() {
            for child in fs::read_dir(path)? {
                if pending.len() >= entries {
                    return Err(Error::InvalidInput);
                }
                let child = relative.join(child?.file_name());
                let id = item.clone().unwrap_or_else(|| child.clone());
                pending.push((child, Some(id)));
            }
        } else {
            let text = read_text(&path, remaining).map_err(|_| Error::InvalidInput)?;
            remaining = remaining
                .checked_sub(relative.as_os_str().len() + text.len())
                .ok_or(Error::InvalidInput)?;
            let id = item.as_ref().unwrap_or(&relative);
            items.insert(id.to_str().ok_or(Error::PathViolation)?.to_owned());
            files.insert(relative, text);
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    let json = serde_json::to_string(&files).map_err(|_| Error::InvalidInput)?;
    if json.len() > MAX_INPUT {
        return Err(Error::InvalidInput);
    }
    Ok(Some(Inputs {
        json,
        items: items.into_iter().collect(),
    }))
}

// Compare actual ancestors so case folding and normalization cannot feed an
// artifact back into the bot. Check existing prefixes before creating anything.
fn identities(root: &Path, path: &Path) -> Result<Vec<(u64, u64)>> {
    let mut current = root.to_owned();
    let mut ids = Vec::new();
    for part in path.components() {
        current = checked(&current, Path::new(part.as_os_str()))?;
        match current.symlink_metadata() {
            Ok(m) => ids.push((m.dev(), m.ino())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(ids)
}

pub(super) fn output(root: &Path, access: &super::Access, id: &str) -> Result<Option<PathBuf>> {
    let Some(dir) = access.write_paths.first() else {
        return Ok(None);
    };
    let writes = identities(root, dir)?;
    for read in &access.read_paths {
        let reads = identities(root, read)?;
        let read_contains_write = reads.len() == read.components().count()
            && reads.last().is_some_and(|id| writes.contains(id));
        let write_contains_read = writes.len() == dir.components().count()
            && writes.last().is_some_and(|id| reads.contains(id));
        if read_contains_write || write_contains_read {
            return Err(Error::PathViolation);
        }
    }
    let dir = directory(root, dir)?;
    let path = checked(&dir, Path::new(&format!("{id}.md")))?;
    if path.is_dir() {
        return Err(Error::PathViolation);
    }
    Ok(Some(path))
}

// The caller holds this bot's lock. Never truncate an existing file or follow
// a link at a staging name, even when cleaning up after an interrupted write.
fn discard(dir: &Path, name: &str) -> Result<()> {
    let path = checked(dir, Path::new(name))?;
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

fn stage(dir: &Path, name: &str, bytes: &[u8]) -> Result<NamedTempFile> {
    discard(dir, name)?;
    let mut tmp = Builder::new().prefix(name).rand_bytes(0).tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

pub(super) fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or(Error::PathViolation)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(Error::PathViolation)?;
    stage(dir, &format!(".{name}.tmp"), bytes)?
        .persist(path)
        .map_err(|_| Error::StateUnavailable)?;
    Ok(())
}

struct BotLock(File);

impl Drop for BotLock {
    fn drop(&mut self) {
        // A concurrent fork may retain the open file description until exec.
        // Release the lock now, even if that child still has a descriptor.
        let _ = self.0.unlock();
    }
}

// Only a launch can reserve an attempt. A skip cannot settle one.
#[derive(Deserialize)]
struct RecordedReceipt {
    bot: String,
    at: u64,
    #[serde(rename = "elapsed_ms")]
    _elapsed_ms: u64,
    #[serde(flatten)]
    outcome: RecordedOutcome,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum RecordedOutcome {
    Failed {
        reason: String,
        paused: bool,
    },
    Success {
        checkpoint: String,
        // The field is required even for observe mode, which writes null.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        artifact_sha256: Option<String>,
        items: Vec<String>,
    },
}

fn reserved_name(bot: &str, at: u64, path: &Path) -> String {
    let suffix = super::digest(path.as_os_str().as_encoded_bytes());
    format!("{bot}-{at}-{suffix}.json")
}

pub(super) struct Store {
    _lock: BotLock,
    state: PathBuf,
    root: PathBuf,
}

impl Store {
    pub fn lock(root: &Path, id: &str) -> Result<(Self, State)> {
        let dir = directory(root, Path::new(".abot/state"))?;
        let lock_path = checked(&dir, Path::new(&format!("{id}.lock")))?;
        let lock = File::options().create(true).append(true).open(lock_path)?;
        lock.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => Error::Busy,
            _ => Error::StateUnavailable,
        })?;
        let lock = BotLock(lock);
        let state = checked(&dir, Path::new(&format!("{id}.json")))?;
        let mut data = match File::open(&state) {
            Ok(file) => serde_json::from_reader(file).map_err(|_| Error::StateUnavailable)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e.into()),
        };
        let store = Self {
            _lock: lock,
            state,
            root: root.to_owned(),
        };
        data.protect_pending(&store, store.remove_private(id, &data))?;
        Ok((store, data))
    }

    pub fn lock_handle(&self) -> &File {
        &self._lock.0
    }

    pub fn private_dir(&self, id: &str) -> Result<TempDir> {
        let mut dir = std::env::temp_dir().canonicalize()?;
        // A caller may set TMPDIR to the project itself. Keep host settings
        // and private input out of the workspace even in that case.
        if dir.starts_with(&self.root) {
            dir = Path::new("/tmp").canonicalize()?;
            if dir.starts_with(&self.root) {
                return Err(Error::PathViolation);
            }
        }
        Ok(Builder::new()
            .prefix(&format!("abot-{id}-"))
            .rand_bytes(16)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(dir)?)
    }

    // A scheduled run and its recovery can have different temp roots.
    // Validate the recorded directory itself, never a link or a relative path.
    pub fn remove_private(&self, id: &str, state: &State) -> Result<()> {
        let Some(path) = &state.private_dir else {
            return Ok(());
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(Error::PathViolation)?;
        let valid = name
            .strip_prefix(&format!("abot-{id}-"))
            .is_some_and(|suffix| {
                suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            });
        if !valid || !path.is_absolute() {
            return Err(Error::PathViolation);
        }
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() && m.mode() & 0o077 == 0 => {
                // The owner of a freshly created anonymous file is our effective
                // user, even when another user created the workspace or lock.
                let state_dir = checked(&self.root, Path::new(".abot/state"))?;
                let uid = tempfile::tempfile_in(state_dir)?.metadata()?.uid();
                if m.uid() != uid || path.canonicalize()?.as_os_str() != path.as_os_str() {
                    return Err(Error::PathViolation);
                }
                fs::remove_dir_all(path).map_err(|_| Error::CleanupFailed)
            }
            Ok(_) => Err(Error::PathViolation),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Error::CleanupFailed),
        }
    }

    pub fn discard_pending(&self, id: &str, access: &super::Access) -> Result<()> {
        let dir = checked(&self.root, Path::new(".abot/state"))?;
        discard(&dir, &format!(".{id}.json.tmp"))?;
        discard(&self.runs()?, &format!(".{id}.receipt.tmp"))?;
        if let Some(file) = output(&self.root, access, id)? {
            discard(
                file.parent().ok_or(Error::PathViolation)?,
                &format!(".{id}.md.tmp"),
            )?;
        }
        Ok(())
    }

    pub fn runs(&self) -> Result<PathBuf> {
        directory(&self.root, Path::new(".abot/state/runs"))
    }

    pub fn save(&self, state: &State) -> Result<()> {
        let state_path = self
            .state
            .strip_prefix(&self.root)
            .map_err(|_| Error::PathViolation)?;
        checked(&self.root, state_path)?;
        let bytes = serde_json::to_vec(state).map_err(|_| Error::StateUnavailable)?;
        // Keep every state readable by the bounded status projection.
        if bytes.len() > 4096 {
            return Err(Error::StateUnavailable);
        }
        atomic(&self.state, &bytes)
    }

    pub fn reserved_receipt(
        &self,
        id: &str,
        at: u64,
        path: &Path,
    ) -> Result<Option<RecordedOutcome>> {
        let target = checked(&self.runs()?, Path::new(&reserved_name(id, at, path)))?;
        if !target.try_exists()? {
            return Ok(None);
        }
        let raw = read_text(&target, MAX_RECEIPT).map_err(|_| Error::StateUnavailable)?;
        let saved: RecordedReceipt =
            serde_json::from_str(&raw).map_err(|_| Error::StateUnavailable)?;
        if saved.bot != id || saved.at != at {
            return Err(Error::StateUnavailable);
        }
        let valid = match &saved.outcome {
            // Deserialize from a string explicitly. Serde also accepts an
            // externally tagged object for a unit variant of Error.
            RecordedOutcome::Failed { reason, paused } => {
                serde_json::from_value::<Error>(reason.clone().into())
                    .is_ok_and(|error| error != Error::PathViolation || *paused)
            }
            RecordedOutcome::Success {
                checkpoint,
                artifact_sha256,
                items,
            } => {
                super::status::hash(checkpoint)
                    && artifact_sha256.as_deref().is_none_or(super::status::hash)
                    && (1..=MAX_ENTRIES).contains(&items.len())
                    && items.iter().map(String::len).sum::<usize>() <= MAX_INPUT
                    && items.windows(2).all(|pair| pair[0] < pair[1])
                    && items
                        .iter()
                        .all(|item| validate_relative(Path::new(item)).is_ok())
            }
        };
        if !valid {
            return Err(Error::StateUnavailable);
        }
        Ok(Some(saved.outcome))
    }

    pub fn record(&self, receipt: &Receipt<'_>, reservation: Option<&Path>) -> Result<()> {
        let dir = self.runs()?;
        let bytes = serde_json::to_vec(receipt).map_err(|_| Error::StateUnavailable)?;
        let tmp = stage(&dir, &format!(".{}.receipt.tmp", receipt.bot), &bytes)?;
        let name = match reservation {
            Some(path) => reserved_name(receipt.bot, receipt.at, path),
            None => {
                let ino = tmp.as_file().metadata()?.ino();
                format!("{}-{}-{ino}.json", receipt.bot, receipt.at)
            }
        };
        let target = checked(&dir, Path::new(&name))?;
        tmp.persist_noclobber(target)
            .map_err(|_| Error::StateUnavailable)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t2_lock_ends_with_run_even_if_a_descriptor_survives() {
        let root = tempfile::tempdir().unwrap();
        let (store, _) = Store::lock(root.path(), "brief").unwrap();
        // Stand in for a sibling thread forking before the child closes descriptors on exec.
        let inherited = store._lock.0.try_clone().unwrap();
        assert!(matches!(
            Store::lock(root.path(), "brief"),
            Err(Error::Busy)
        ));
        drop(store);
        let next = Store::lock(root.path(), "brief").unwrap();
        drop(inherited);
        assert!(matches!(
            Store::lock(root.path(), "brief"),
            Err(Error::Busy)
        ));
        drop(next);
    }
}
