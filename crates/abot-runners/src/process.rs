//! Bound both the pipe and exit wait, including a host that closes stdout and stalls.
use abot_core::{Error, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::io::Read;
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

// No child or private home remains once the chat resolver returns. Preserve
// normal termination during a blocking HTTP request instead of delaying it.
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

struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        let _ = kill_process_group(Pid::from_child(&self.0), Signal::KILL);
        let _ = self.0.wait();
    }
}

pub(super) fn capture(command: &mut Command, deadline: Instant, limit: usize) -> Result<Vec<u8>> {
    let remaining = || {
        check_interrupt()?;
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(Error::Timeout)
    };
    remaining()?;
    let mut group = Group(
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Error::AgentFailed)?,
    );
    let mut pipe = group.0.stdout.take().ok_or(Error::AgentFailed)?;
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        // Check the flag even if a signal arrived between the check and poll,
        // or was delivered on a different thread.
        let slice = remaining()?.min(Duration::from_millis(40));
        let timeout = Timespec::try_from(slice).map_err(|_| Error::Timeout)?;
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(Error::AgentFailed),
            Ok(_) => (),
        }
        let n = pipe.read(&mut chunk).map_err(|_| Error::AgentFailed)?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > limit {
            return Err(Error::OutputTooLarge);
        }
        bytes.extend_from_slice(&chunk[..n]);
    }

    // Keep the leader waitable so its process group ID cannot be reused before cleanup.
    let pid = Pid::from_child(&group.0);
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    loop {
        let left = remaining()?;
        match waitid(WaitId::Pid(pid), flags) {
            Ok(Some(status)) if status.exit_status() == Some(0) => return Ok(bytes),
            Ok(None) => std::thread::sleep(left.min(Duration::from_millis(5))),
            Err(rustix::io::Errno::INTR) => continue,
            _ => return Err(Error::AgentFailed),
        }
    }
}
