//! Bound both the pipe and exit wait, including a host that closes stdout and stalls.
use abot_core::{Error, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        let _ = kill_process_group(Pid::from_child(&self.0), Signal::KILL);
        let _ = self.0.wait();
    }
}

pub(super) fn capture(command: &mut Command, deadline: Instant, limit: usize) -> Result<Vec<u8>> {
    let remaining = || {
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
        let timeout = Timespec::try_from(remaining()?).map_err(|_| Error::Timeout)?;
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(Error::Timeout),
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
