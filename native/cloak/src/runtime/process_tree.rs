//! Ownership of one Unix process group or one atomically assigned Windows job.
//! Unix groups do not contain descendants that deliberately change their group.

use super::TerminationScope;
use std::{io, process::ExitStatus};
use tokio::process::{ChildStderr, Command};

pub(super) struct OwnedChild {
    #[cfg(not(windows))]
    child: tokio::process::Child,
    #[cfg(windows)]
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    pid: u32,
    #[cfg(unix)]
    changes: tokio::signal::unix::Signal,
    #[cfg(unix)]
    reaped: bool,
    complete: bool,
}

impl OwnedChild {
    pub(super) fn spawn(command: Command) -> io::Result<Self> {
        #[cfg(not(windows))]
        let mut command = command;
        #[cfg(unix)]
        let changes = {
            use std::os::unix::process::CommandExt;
            // Register before spawning, so a short-lived leader cannot race the
            // event subscription. WNOWAIT keeps its PID reserved until cleanup.
            let changes = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
            command.as_std_mut().process_group(0);
            // Tokio's raw leader kill-on-drop cannot check a stolen/reaped
            // identity. Our Drop path checks the reservation before group kill.
            command.kill_on_drop(false);
            changes
        };
        #[cfg(not(windows))]
        let child = command.spawn()?;
        #[cfg(windows)]
        let child = {
            use process_wrap::tokio::{CommandWrap, JobObject, KillOnDrop};
            let mut wrapped = CommandWrap::from(command);
            // process-wrap 11 assigns the suspended child before resuming it.
            wrapped.wrap(KillOnDrop).wrap(JobObject).spawn()?
        };
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned child has no process ID"))?;
        Ok(Self {
            child,
            pid,
            #[cfg(unix)]
            changes,
            #[cfg(unix)]
            reaped: false,
            complete: false,
        })
    }

    pub(super) fn id(&self) -> u32 {
        self.pid
    }

    pub(super) fn scope(&self) -> TerminationScope {
        #[cfg(unix)]
        {
            TerminationScope::UnixProcessGroup
        }
        #[cfg(windows)]
        {
            TerminationScope::WindowsJob
        }
        #[cfg(not(any(unix, windows)))]
        {
            TerminationScope::LeaderOnly
        }
    }

    pub(super) fn take_stderr(&mut self) -> Option<ChildStderr> {
        #[cfg(not(windows))]
        {
            self.child.stderr.take()
        }
        #[cfg(windows)]
        {
            self.child.stderr().take()
        }
    }

    /// Observe without reaping on Unix. On Windows the job wrapper waits for
    /// ActiveProcesses == 0, not merely the leader or any completion packet.
    pub(super) async fn observe_exit(&mut self) -> io::Result<()> {
        #[cfg(all(unix, not(any(target_os = "openbsd", target_os = "redox"))))]
        {
            loop {
                if self.leader_exit_observed()? {
                    return Ok(());
                }
                self.changes
                    .recv()
                    .await
                    .ok_or_else(|| io::Error::other("child signal stream ended"))?;
            }
        }
        #[cfg(any(windows, not(any(unix, windows))))]
        {
            self.child.wait().await.map(|_| ())
        }
        #[cfg(all(unix, any(target_os = "openbsd", target_os = "redox")))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "non-reaping child observation is unavailable",
            ))
        }
    }

    #[cfg(all(unix, not(any(target_os = "openbsd", target_os = "redox"))))]
    fn leader_exit_observed(&mut self) -> io::Result<bool> {
        use rustix::process::{WaitId, WaitIdOptions, waitid};
        if self.reaped {
            return Err(io::Error::other(
                "owned leader identity is no longer reserved",
            ));
        }
        match waitid(
            WaitId::Pid(self.group()),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        ) {
            Ok(status) => Ok(status.is_some()),
            Err(rustix::io::Errno::CHILD) => {
                // A host reaper or SIGCHLD auto-reaping can steal this child.
                // Never signal its cached numeric group after that evidence.
                self.reaped = true;
                Err(io::Error::other(
                    "owned leader was reaped outside its supervisor",
                ))
            }
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(unix)]
    fn group(&self) -> rustix::process::Pid {
        rustix::process::Pid::from_raw(self.pid as i32).expect("OS supplied positive process ID")
    }

    #[cfg(unix)]
    fn kill_group(&mut self) -> io::Result<()> {
        self.signal_group(rustix::process::Signal::KILL)
    }

    #[cfg(unix)]
    fn signal_group(&mut self, signal: rustix::process::Signal) -> io::Result<()> {
        if self.reaped {
            return Err(io::Error::other(
                "owned leader identity is no longer reserved",
            ));
        }
        #[cfg(not(any(target_os = "openbsd", target_os = "redox")))]
        let _ = self.leader_exit_observed()?;
        match rustix::process::kill_process_group(self.group(), signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Forward a foreground interruption to our Unix group. Windows cancels
    /// through its owned job; it does not claim console-signal delivery.
    pub(super) fn interrupt(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.signal_group(rustix::process::Signal::INT)
        }
        #[cfg(not(unix))]
        {
            self.child.start_kill()
        }
    }

    pub(super) fn force_stop(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            if self.reaped {
                return Err(io::Error::other(
                    "leader reaped; group identity is no longer reserved",
                ));
            }
            self.kill_group()
        }
        #[cfg(not(unix))]
        {
            self.child.start_kill()
        }
    }

    /// Wait for the reserved leader and remaining owned members to finish
    /// naturally. Browser.close may let the leader exit before its helpers.
    /// This phase observes exit events only; it never sends a termination signal.
    pub(super) async fn observe_group_exit(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> io::Result<()> {
        self.observe_exit().await?;
        #[cfg(target_os = "linux")]
        loop {
            let group = self.pid;
            let members = tokio::task::spawn_blocking(move || live_group_members(group))
                .await
                .map_err(io::Error::other)??;
            if members.is_empty() {
                break;
            }
            let deadline = deadline.into_std();
            tokio::task::spawn_blocking(move || wait_members_exit(members, group, deadline, false))
                .await
                .map_err(io::Error::other)??;
        }
        #[cfg(target_os = "macos")]
        loop {
            let group = self.pid;
            let deadline = deadline.into_std();
            let watches = tokio::task::spawn_blocking(move || watch_macos_members(group, deadline))
                .await
                .map_err(io::Error::other)??;
            if watches.is_empty() {
                break;
            }
            tokio::task::spawn_blocking(move || wait_macos_members(watches, deadline))
                .await
                .map_err(io::Error::other)??;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = deadline;
        Ok(())
    }

    pub(super) async fn stop_and_verify(
        &mut self,
        observed_exit: bool,
        deadline: tokio::time::Instant,
    ) -> io::Result<(ExitStatus, bool)> {
        #[cfg(target_os = "linux")]
        {
            let mut forced = false;
            if !observed_exit {
                self.kill_group()?;
                forced = true;
            }
            self.observe_exit().await?;
            loop {
                let group = self.pid;
                let members = tokio::task::spawn_blocking(move || live_group_members(group))
                    .await
                    .map_err(io::Error::other)??;
                if members.is_empty() {
                    break;
                }
                // The unreaped group leader still reserves the group ID. No
                // numeric group signal is sent after the leader is reaped.
                self.kill_group()?;
                forced = true;
                let deadline = deadline.into_std();
                tokio::task::spawn_blocking(move || {
                    wait_members_exit(members, group, deadline, true)
                })
                .await
                .map_err(io::Error::other)??;
                // Rescan only after observed process exits to account for a
                // fork racing the initial group signal; there is no timer poll.
            }
            let status = self.child.wait().await?;
            self.reaped = true;
            self.complete = true;
            Ok((status, forced))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = observed_exit;
            let mut forced = false;
            loop {
                let group = self.pid;
                let deadline = deadline.into_std();
                let watches =
                    tokio::task::spawn_blocking(move || watch_macos_members(group, deadline))
                        .await
                        .map_err(io::Error::other)??;
                if watches.is_empty() {
                    // An empty, complete inventory proves that only exited
                    // members remain. Keep the leader reserved until then.
                    self.observe_exit().await?;
                    break;
                }
                // Register NOTE_EXIT before signalling and recheck each birth
                // identity. All signals still target only our reserved group.
                self.kill_group()?;
                forced = true;
                tokio::task::spawn_blocking(move || wait_macos_members(watches, deadline))
                    .await
                    .map_err(io::Error::other)??;
                // Repeat only after observed exits, to include a concurrent
                // fork. There is no periodic process scan or timer polling.
            }
            let status = self.child.wait().await?;
            self.reaped = true;
            self.complete = true;
            Ok((status, forced))
        }
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
        {
            let _ = deadline;
            let _ = observed_exit;
            // Without a native live-member inventory, an exited leader does
            // not prove its descendants stopped. Signal while its unreaped PID
            // still reserves the group, and report the force attempt honestly.
            self.kill_group()?;
            self.observe_exit().await?;
            let status = self.child.wait().await?;
            self.reaped = true;
            // Other Unix targets verify kernel group disappearance. If a group
            // remains, do not reuse a possibly recycled ID or release its lease.
            match rustix::process::test_kill_process_group(self.group()) {
                Err(rustix::io::Errno::SRCH) => {
                    self.complete = true;
                    Ok((status, true))
                }
                Ok(()) => Err(io::Error::other(
                    "owned process group remains after leader exit",
                )),
                Err(error) => Err(error.into()),
            }
        }
        #[cfg(windows)]
        {
            let _ = deadline;
            if !observed_exit {
                self.child.start_kill()?;
            }
            // Release is gated on the audited job wrapper's active-process
            // count, including when a prior wait future was cancelled.
            let status = self.child.wait().await?;
            self.complete = true;
            Ok((status, !observed_exit))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (observed_exit, deadline);
            self.child.start_kill()?;
            let _ = self.child.wait().await?;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "owned descendant verification is unavailable",
            ))
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.complete && !self.reaped {
            let _ = self.kill_group();
        }
        // Windows job ownership uses KillOnDrop, including assignment/resume
        // failures. The caller keeps uncertain resources quarantined.
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct Member {
    pid: u32,
    start_time: u64,
}

#[cfg(target_os = "linux")]
fn process_disappeared(error: &io::Error) -> bool {
    // procfs can report ESRCH after an entry was opened but its task exited
    // before the metadata read. It is the same snapshot race as ENOENT.
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn stat_member(pid: u32) -> io::Result<(u32, u8, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = text
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("invalid process metadata"))?;
    let fields: Vec<_> = fields.split_whitespace().collect();
    let group = fields
        .get(2)
        .ok_or_else(|| io::Error::other("missing process group"))?
        .parse::<u32>()
        .map_err(io::Error::other)?;
    let state = fields
        .first()
        .and_then(|state| state.as_bytes().first())
        .copied()
        .ok_or_else(|| io::Error::other("missing process state"))?;
    let start = fields
        .get(19)
        .ok_or_else(|| io::Error::other("missing process identity"))?
        .parse::<u64>()
        .map_err(io::Error::other)?;
    Ok((group, state, start))
}

#[cfg(target_os = "linux")]
fn live_group_members(group: u32) -> io::Result<Vec<Member>> {
    let mut members = Vec::new();
    // Read only process identity/group/state metadata to select this owned
    // group. Never inspect other processes' command lines, environments or FDs.
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        match stat_member(pid) {
            Ok((member_group, state, start_time))
                if member_group == group && !matches!(state, b'Z' | b'X' | b'x') =>
            {
                members.push(Member { pid, start_time });
            }
            Ok(_) => {}
            Err(error) if process_disappeared(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(members)
}

#[cfg(target_os = "linux")]
fn member_handle(
    member: Member,
    group: u32,
    terminate: bool,
) -> io::Result<Option<rustix::fd::OwnedFd>> {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    let pid =
        Pid::from_raw(member.pid as i32).ok_or_else(|| io::Error::other("invalid group member"))?;
    let fd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Pin identity before any per-process signal. A PID that was recycled after
    // the snapshot is never signalled through its new pidfd.
    match stat_member(member.pid) {
        Ok((member_group, state, start_time))
            if member_group == group && start_time == member.start_time =>
        {
            if matches!(state, b'Z' | b'X' | b'x') {
                return Ok(None);
            }
        }
        Ok(_) => return Ok(None),
        Err(error) if process_disappeared(&error) => return Ok(None),
        Err(error) => return Err(error),
    }
    if terminate {
        match pidfd_send_signal(&fd, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(fd))
}

#[cfg(target_os = "linux")]
fn wait_members_exit(
    members: Vec<Member>,
    group: u32,
    deadline: std::time::Instant,
    terminate: bool,
) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let handles = members
        .into_iter()
        .map(|member| member_handle(member, group, terminate))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut waiting = handles
        .iter()
        .map(|fd| PollFd::new(fd, PollFlags::IN))
        .collect::<Vec<_>>();
    while !waiting.is_empty() {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "owned group exit deadline"))?;
        let timeout = Timespec {
            tv_sec: remaining.as_secs().try_into().map_err(io::Error::other)?,
            tv_nsec: remaining.subsec_nanos().into(),
        };
        match poll(&mut waiting, Some(&timeout)) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "owned group exit deadline",
                ));
            }
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
        if waiting
            .iter()
            .any(|fd| fd.revents().intersects(PollFlags::ERR | PollFlags::NVAL))
        {
            return Err(io::Error::other("owned process exit descriptor failed"));
        }
        let before = waiting.len();
        waiting.retain(|fd| !fd.revents().intersects(PollFlags::IN | PollFlags::HUP));
        if waiting.len() == before {
            return Err(io::Error::other("unexpected owned process readiness event"));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct MacMember {
    pid: u32,
    start_seconds: u64,
    start_microseconds: u64,
}

#[cfg(target_os = "macos")]
fn macos_group_pids(group: u32) -> io::Result<Vec<u32>> {
    use libproc::processes::{ProcFilter, pids_by_type};
    // Darwin takes this filtered snapshot while holding its process-list lock.
    // libproc reserves the kernel's total process count plus headroom. A full
    // buffer may have truncated concurrent growth, so never accept it as proof.
    // libproc distinguishes an empty list from syscall failure using errno,
    // while Darwin leaves errno unchanged on success. Clear only stale state;
    // any fresh syscall error remains visible to the wrapper.
    errno::set_errno(errno::Errno(0));
    let pids = pids_by_type(ProcFilter::ByProgramGroup { pgrpid: group })?;
    if pids.len() == pids.capacity() {
        return Err(io::Error::other("owned process-group inventory truncated"));
    }
    if pids.iter().any(|pid| *pid == 0 || *pid > i32::MAX as u32) {
        return Err(io::Error::other("invalid owned process-group identity"));
    }
    Ok(pids)
}

#[cfg(target_os = "macos")]
fn macos_observation(pid: u32, group: u32) -> io::Result<Option<(MacMember, bool)>> {
    use libproc::{bsd_info::BSDInfo, proc_pid::pidinfo};
    // A nonzero argument includes zombies. Without it an unreaped leader is
    // indistinguishable from an inspection error, breaking normal clean close.
    let metadata = match pidinfo::<BSDInfo>(pid as i32, 1) {
        Ok(metadata) => metadata,
        Err(_) => {
            let process = rustix::process::Pid::from_raw(pid as i32)
                .ok_or_else(|| io::Error::other("invalid owned process identity"))?;
            if rustix::process::test_kill_process(process) == Err(rustix::io::Errno::SRCH)
                || !macos_group_pids(group)?.contains(&pid)
            {
                return Ok(None);
            }
            return Err(io::Error::other("owned process metadata unavailable"));
        }
    };
    if metadata.pbi_pid != pid {
        return Err(io::Error::other("inconsistent owned process identity"));
    }
    // BSDInfo may omit a zombie's detached session/group. It is still an
    // exited identity from the kernel-filtered snapshot and cannot touch files.
    if metadata.pbi_pgid != group && metadata.pbi_status != libc::SZOMB {
        return Ok(None);
    }
    if !(libc::SIDL..=libc::SZOMB).contains(&metadata.pbi_status)
        || metadata.pbi_start_tvsec == 0
        || metadata.pbi_start_tvusec >= 1_000_000
    {
        return Err(io::Error::other("invalid owned process metadata"));
    }
    Ok(Some((
        MacMember {
            pid,
            start_seconds: metadata.pbi_start_tvsec,
            start_microseconds: metadata.pbi_start_tvusec,
        },
        metadata.pbi_status != libc::SZOMB,
    )))
}

#[cfg(target_os = "macos")]
fn macos_member(pid: u32, group: u32) -> io::Result<Option<MacMember>> {
    Ok(macos_observation(pid, group)?.and_then(|(member, live)| live.then_some(member)))
}

#[cfg(target_os = "macos")]
fn macos_deadline_remaining(deadline: std::time::Instant) -> io::Result<std::time::Duration> {
    deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "owned group exit deadline"))
}

#[cfg(target_os = "macos")]
struct MacExitWatch {
    pid: i32,
    watcher: kqueue::Watcher,
}

#[cfg(target_os = "macos")]
fn watch_macos_members(group: u32, deadline: std::time::Instant) -> io::Result<Vec<MacExitWatch>> {
    use kqueue::{EventFilter, FilterFlag, Watcher};
    loop {
        macos_deadline_remaining(deadline)?;
        let mut members = Vec::new();
        let mut exited = Vec::new();
        for pid in macos_group_pids(group)? {
            match macos_observation(pid, group)? {
                Some((member, true)) => members.push(member),
                Some((member, false)) => exited.push(member),
                None => {}
            }
        }
        if members.is_empty() {
            // Metadata reads follow the kernel snapshot. A member can fork and
            // then exit between those steps. Accept only a fresh group snapshot
            // containing those same already-exited identities (or no members).
            // They cannot create another child after the earlier observation.
            let mut only_exited = true;
            for pid in macos_group_pids(group)? {
                match macos_observation(pid, group)? {
                    Some((member, false)) if exited.contains(&member) => {}
                    _ => {
                        only_exited = false;
                        break;
                    }
                }
            }
            if only_exited {
                return Ok(Vec::new());
            }
            continue;
        }
        let mut watches = Vec::with_capacity(members.len());
        for member in members {
            macos_deadline_remaining(deadline)?;
            let mut watcher = Watcher::new()?;
            watcher.add_pid(
                member.pid as i32,
                EventFilter::EVFILT_PROC,
                FilterFlag::NOTE_EXIT,
            )?;
            let registration = watcher.watch();
            // Registration can race exit or PID reuse. Only keep a watch when
            // a second scoped metadata read confirms the same live identity.
            if macos_member(member.pid, group)? != Some(member) {
                continue;
            }
            registration?;
            watches.push(MacExitWatch {
                pid: member.pid as i32,
                watcher,
            });
        }
        if !watches.is_empty() {
            return Ok(watches);
        }
        // All candidates exited or left the group while registering. Rescan
        // after that observed change; a candidate may have forked before exit.
    }
}

#[cfg(target_os = "macos")]
fn wait_macos_members(watches: Vec<MacExitWatch>, deadline: std::time::Instant) -> io::Result<()> {
    use kqueue::{EventData, Ident, Proc};
    for watch in watches {
        loop {
            let remaining = macos_deadline_remaining(deadline)?;
            let event = watch.watcher.poll(Some(remaining)).ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "owned group exit deadline")
            })?;
            match event.data {
                EventData::Proc(Proc::Exit(_)) if event.ident == Ident::Pid(watch.pid) => break,
                EventData::Error(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                EventData::Error(error) => return Err(error),
                _ => return Err(io::Error::other("unexpected owned process exit event")),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn graceful_group_drain_preserves_a_live_helper_until_its_exit_event() {
        use std::{io::Write, time::Duration};
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let fifo = root.path().join("helper-gate");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let mut gate = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let done = root.path().join("helper-completed");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "(read token; printf '%s' \"$token\" > \"$2\") < \"$1\" & exit 0",
                "fixture",
            ])
            .arg(&fifo)
            .arg(&done);
        let mut child = OwnedChild::spawn(command).unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.observe_exit())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !done.exists(),
            "the helper is still gated after the leader exited"
        );
        let release = tokio::spawn(async move {
            tokio::task::yield_now().await;
            gate.write_all(b"completed\n").unwrap();
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        tokio::time::timeout_at(deadline, child.observe_group_exit(deadline))
            .await
            .unwrap()
            .unwrap();
        release.await.unwrap();
        let (status, forced) =
            tokio::time::timeout_at(deadline, child.stop_and_verify(true, deadline))
                .await
                .unwrap()
                .unwrap();
        assert!(
            status.success() && !forced,
            "natural helper completion must remain graceful"
        );
        assert_eq!(std::fs::read_to_string(done).unwrap(), "completed");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_empty_owned_group_inventory_does_not_inherit_stale_errno() {
        use std::time::Duration;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut child = OwnedChild::spawn(command).unwrap();
        let group = child.id();
        tokio::time::timeout(Duration::from_secs(5), child.observe_exit())
            .await
            .unwrap()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (_, forced) = tokio::time::timeout_at(deadline, child.stop_and_verify(true, deadline))
            .await
            .unwrap()
            .unwrap();
        assert!(!forced);
        // The fixture created no descendants. Its reaped group is now empty.
        // Keep the errno injection and native query on this same OS thread.
        errno::set_errno(errno::Errno(libc::ESRCH));
        assert!(macos_group_pids(group).unwrap().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_clean_leader_exit_is_verified_without_forced_termination() {
        use std::time::Duration;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut child = OwnedChild::spawn(command).unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.observe_exit())
            .await
            .unwrap()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (status, forced) =
            tokio::time::timeout_at(deadline, child.stop_and_verify(true, deadline))
                .await
                .unwrap()
                .unwrap();
        assert!(status.success());
        assert!(!forced, "clean close must not send a group kill");
        assert!(child.complete && child.reaped);
        assert_eq!(child.scope(), TerminationScope::UnixProcessGroup);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_exited_leader_keeps_live_descendant_owned_until_verified_stop() {
        use std::{process::Stdio, time::Duration};
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & printf '%s\\n' \"$!\"; exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = OwnedChild::spawn(command).unwrap();
        let group = child.id();
        let mut output = BufReader::new(child.child.stdout.take().unwrap());
        let mut descendant = String::new();
        tokio::time::timeout(Duration::from_secs(5), output.read_line(&mut descendant))
            .await
            .unwrap()
            .unwrap();
        let descendant: u32 = descendant.trim().parse().unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.observe_exit())
            .await
            .unwrap()
            .unwrap();
        assert!(!child.reaped, "the leader must still reserve our group ID");
        assert!(macos_member(descendant, group).unwrap().is_some());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (status, forced) =
            tokio::time::timeout_at(deadline, child.stop_and_verify(true, deadline))
                .await
                .unwrap()
                .unwrap();
        assert!(status.success(), "the leader itself exited normally");
        assert!(forced, "the still-live descendant required a group kill");
        assert!(child.complete && child.reaped);
        assert!(macos_member(descendant, group).unwrap().is_none());
    }

    #[cfg(all(unix, not(any(target_os = "openbsd", target_os = "redox"))))]
    #[tokio::test]
    async fn external_reaping_invalidates_every_numeric_group_signal_path() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]).kill_on_drop(true);
        let mut child = OwnedChild::spawn(command).unwrap();
        let pid = child.group();
        // Reap only this test-owned child. No process-global signal disposition
        // or subreaper setting is changed, and unrelated child status is untouched.
        tokio::task::spawn_blocking(move || {
            rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())
        })
        .await
        .unwrap()
        .unwrap();
        assert!(child.observe_exit().await.is_err());
        assert!(child.reaped, "ECHILD must invalidate the reserved identity");
        assert!(child.force_stop().is_err());
        assert!(child.kill_group().is_err());
        assert!(!child.complete);
        drop(child); // Both our group guard and Tokio's raw leader kill are disabled.
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_wait_cancellation_preserves_real_descendant_ownership() {
        use std::{process::Stdio, time::Duration};
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!(
            "$p=Start-Process -FilePath (Join-Path $env:SystemRoot 'System32\\ping.exe') -ArgumentList '-t','127.0.0.1' -WindowStyle Hidden -PassThru; \
             $c=[Net.Sockets.TcpClient]::new('127.0.0.1',{port}); $s=$c.GetStream(); \
             $b=[Text.Encoding]::ASCII.GetBytes([string]$p.Id); $s.Write($b,0,$b.Length); $s.Dispose(); $c.Dispose(); exit 0"
        );
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = OwnedChild::spawn(command).unwrap();
        assert_eq!(child.scope(), TerminationScope::WindowsJob);
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut descendant = String::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_to_string(&mut descendant),
        )
        .await
        .unwrap()
        .unwrap();
        let descendant: u32 = descendant.parse().unwrap();
        // The leader exits, but its real ping descendant is still running.
        // Cancelling this wait must not cache leader exit as job completion.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), child.observe_exit())
                .await
                .is_err()
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let (_, forced) = tokio::time::timeout_at(deadline, child.stop_and_verify(false, deadline))
            .await
            .unwrap()
            .unwrap();
        assert!(forced);
        let mut probe = Command::new("powershell.exe");
        probe.args([
            "-NoProfile", "-NonInteractive", "-Command",
            &format!("if (Get-Process -Id {descendant} -ErrorAction SilentlyContinue) {{ exit 1 }} else {{ exit 0 }}"),
        ]).kill_on_drop(true);
        let status = tokio::time::timeout(Duration::from_secs(10), probe.status())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "job descendant survived verified shutdown"
        );
    }
}
