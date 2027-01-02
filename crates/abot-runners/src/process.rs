//! Bound both the pipe and exit wait, including a host that closes stdout and stalls.
use abot_core::{Error, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

struct Interrupts {
    pending: Arc<AtomicBool>,
    default_action: Arc<AtomicBool>,
}

static INTERRUPTS: OnceLock<Interrupts> = OnceLock::new();

/// Install once for the single-run CLI, before acquiring any resources.
pub fn install_interrupts() -> Result<()> {
    let flags = INTERRUPTS.get_or_init(|| Interrupts {
        pending: Arc::new(AtomicBool::new(false)),
        default_action: Arc::new(AtomicBool::new(false)),
    });
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&flags.pending))?;
        signal_hook::flag::register_conditional_default(signal, Arc::clone(&flags.default_action))?;
    }
    Ok(())
}

// The resolver has exited. Allow prompt termination during blocking HTTP.
// The next run or enable recovers the reservation and empty private home.
pub(super) fn resume_default_for_chat() -> Result<()> {
    if let Some(flags) = INTERRUPTS.get() {
        flags.default_action.store(true, Ordering::SeqCst);
    }
    check_interrupt()
}

pub(super) fn check_interrupt() -> Result<()> {
    if INTERRUPTS
        .get()
        .is_some_and(|flags| flags.pending.load(Ordering::SeqCst))
    {
        return Err(Error::Interrupted);
    }
    Ok(())
}

// Both helpers have a private stdin pipe. Rust creates the parent ends
// close-on-exec, so a running host cannot keep the guard waiting after EOF.
// The guard inherits a duplicate of the locked file description as stdout.
// Bound retries even on systems where a zombie keeps the group visible.
const GUARD: &str = r#"
read _
kill -KILL "-$0" 2>/dev/null || exit 0
/bin/sleep 0.05 &
timer=$!
# Also cap elapsed sleep if this shell defers reaping the timer until wait.
ticks=50
while [ "$ticks" -gt 0 ] && /bin/sleep 0.001 && kill -0 "$timer" 2>/dev/null; do
    kill -KILL "-$0" 2>/dev/null || break
    ticks=$((ticks-1))
done
wait "$timer"
"#;

fn helper(script: &str) -> Command {
    let mut shell = Command::new("/bin/sh");
    shell
        .env_clear()
        .args(["-c", script])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    shell
}

struct Group {
    anchor: Child,
    guard: Option<Child>,
    child: Option<Child>,
}

impl Group {
    fn start(lock: &File) -> Result<Self> {
        let mut group = Group {
            anchor: helper("read _").spawn().map_err(|_| Error::AgentFailed)?,
            guard: None,
            child: None,
        };
        let pgid = group.anchor.id();
        group.guard = Some(
            helper(GUARD)
                .arg(pgid.to_string())
                .stdout(lock.try_clone()?)
                .spawn()
                .map_err(|_| Error::AgentFailed)?,
        );
        Ok(group)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Keep the group leader waitable until the last signal. A single
        // pass can miss a descendant in the middle of fork on macOS.
        let group = Pid::from_child(&self.anchor);
        let deadline = Instant::now() + Duration::from_millis(50);
        while kill_process_group(group, Signal::KILL).is_ok() {
            std::thread::sleep(Duration::from_millis(1));
            if Instant::now() >= deadline {
                break;
            }
        }
        if let Some(child) = &mut self.child {
            let _ = child.wait();
        }
        if let Some(guard) = &mut self.guard {
            let _ = guard.kill();
            let _ = guard.wait();
        }
        let _ = self.anchor.wait();
    }
}

pub(super) fn capture(
    command: &mut Command,
    input: &[u8],
    deadline: Instant,
    limit: usize,
    lock: &File,
) -> Result<(i32, Vec<u8>)> {
    exchange(
        command,
        input,
        false,
        deadline,
        limit,
        lock,
        &mut |_| Ok(()),
    )
}

/// Like `capture`, but `watch` sees each line as soon as it is complete. It is
/// also called without a line at least every 40 ms until the process exits. An
/// error from it stops the process group. `hold` keeps the input open for a
/// server that would end with it.
pub(super) fn exchange(
    command: &mut Command,
    mut input: &[u8],
    hold: bool,
    deadline: Instant,
    limit: usize,
    lock: &File,
    watch: &mut dyn FnMut(Option<&[u8]>) -> Result<()>,
) -> Result<(i32, Vec<u8>)> {
    let remaining = || {
        check_interrupt()?;
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(Error::Timeout)
    };
    remaining()?;
    let mut group = Group::start(lock)?;
    let pgid = group.anchor.id();
    remaining()?;
    let child = group.child.insert(
        command
            .process_group(pgid as i32)
            .stdin(if input.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Error::AgentFailed)?,
    );
    let pid = Pid::from_child(child);
    let mut output = child.stdout.take();
    let mut writer = child.stdin.take();
    let mut _held = None;
    if let Some(pipe) = &writer {
        // Readiness only guarantees room for a small write, not the whole prompt.
        let flags = fcntl_getfl(pipe).map_err(|_| Error::AgentFailed)?;
        fcntl_setfl(pipe, flags | OFlags::NONBLOCK).map_err(|_| Error::AgentFailed)?;
    }
    let mut bytes = Vec::new();
    let mut line = 0;
    let mut chunk = [0; 8192];
    while output.is_some() || writer.is_some() {
        // Check the flag even if a signal arrived between the check and poll,
        // or was delivered on a different thread.
        let slice = remaining()?.min(Duration::from_millis(40));
        watch(None)?;
        let timeout = Timespec::try_from(slice).map_err(|_| Error::Timeout)?;
        let mut fds = Vec::with_capacity(2);
        if let Some(pipe) = &output {
            fds.push(PollFd::new(pipe, PollFlags::IN));
        }
        if let Some(pipe) = &writer {
            fds.push(PollFd::new(pipe, PollFlags::OUT));
        }
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(Error::AgentFailed),
            Ok(_) => (),
        }
        let readable = output.is_some() && !fds[0].revents().is_empty();
        let writable = writer.is_some() && !fds[fds.len() - 1].revents().is_empty();
        if readable && let Some(pipe) = &mut output {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    output = None;
                    if line < bytes.len() {
                        watch(Some(&bytes[line..]))?;
                    }
                }
                Ok(n) => {
                    let start = bytes.len();
                    // Watch every line within the limit first, so that the error
                    // does not depend on how the output was split into reads.
                    let over = n > limit - start;
                    bytes.extend_from_slice(&chunk[..n.min(limit - start)]);
                    for end in start..bytes.len() {
                        if bytes[end] == b'\n' {
                            watch(Some(&bytes[line..end]))?;
                            line = end + 1;
                        }
                    }
                    if over {
                        return Err(Error::OutputTooLarge);
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => (),
                Err(_) => return Err(Error::AgentFailed),
            }
        }
        if writable && let Some(pipe) = &mut writer {
            match pipe.write(input) {
                Ok(0) => return Err(Error::AgentFailed),
                Ok(n) => input = &input[n..],
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => (),
                // Drain a host's error response even if it refused the prompt.
                Err(e) if e.kind() == ErrorKind::BrokenPipe => writer = None,
                Err(_) => return Err(Error::AgentFailed),
            }
            if input.is_empty() {
                // EOF lets the host finish reading.
                _held = writer.take().filter(|_| hold);
            }
        }
    }

    // Wait for exit without reaping the child before group cleanup.
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    loop {
        let left = remaining()?;
        watch(None)?;
        match waitid(WaitId::Pid(pid), flags) {
            Ok(Some(status)) => {
                let code = status.exit_status().ok_or(Error::AgentFailed)?;
                if code == 0 && !input.is_empty() {
                    return Err(Error::AgentFailed);
                }
                return Ok((code, bytes));
            }
            Ok(None) => std::thread::sleep(left.min(Duration::from_millis(5))),
            Err(rustix::io::Errno::INTR) => continue,
            _ => return Err(Error::AgentFailed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_holds_lock_when_parent_descriptor_closes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let lock = File::open(file.path()).unwrap();
        lock.try_lock().unwrap();
        let group = Group::start(&lock).unwrap();
        // Close the parent's copy while keeping the guard's stdin open.
        drop(lock);
        assert!(matches!(
            file.as_file().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(group);
        file.as_file().try_lock().unwrap();
    }

    #[test]
    fn a_line_within_the_limit_is_watched_before_the_size_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let run = |error: bool| {
            exchange(
                Command::new("/usr/bin/printf").arg("stop\\nlonger than the limit"),
                &[],
                false,
                Instant::now() + Duration::from_secs(5),
                8,
                file.as_file(),
                &mut |line| match line {
                    Some(b"stop") if error => Err(Error::TurnLimit),
                    _ => Ok(()),
                },
            )
        };
        assert!(matches!(run(true), Err(Error::TurnLimit)));
        assert!(matches!(run(false), Err(Error::OutputTooLarge)));
    }
}
