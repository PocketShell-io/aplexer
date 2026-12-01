//! Process-tree operations over /proc: the subreaper flag, descendant
//! enumeration, and descendant teardown.
//!
//! One reason to exist: for an unlimited session the worker's own descendant
//! tree IS the containment boundary, so signalling or killing a workload
//! means walking that tree through pidfd-held handles -- a recycled pid can
//! never be signalled in place of the process the handle was opened for --
//! and reaping adopted strays along the way.

use super::*;

/// Make the worker the reparenting boundary for daemonized workload
/// descendants. This is process-wide on Linux and must happen before the
/// workload is spawned. It does not require systemd or cgroup delegation.
#[cfg(target_os = "linux")]
pub(super) fn enable_child_subreaper() -> Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error()).context("enable child subreaper");
    }
    Ok(())
}

/// No-op: XNU has no child-subreaper. Daemonized (double-forked) workload
/// descendants reparent to launchd (pid 1) instead of the worker, so they
/// leave both the worker's descendant tree and the session process group.
/// The libproc tree walk still finds everything that stayed, and launchd
/// reaps orphaned zombies promptly, so liveness answers stay truthful;
/// only a deliberately daemonizing workload can outlive its session, the
/// same escape hatch unlimited Linux sessions document.
#[cfg(target_os = "macos")]
pub(super) fn enable_child_subreaper() -> Result<()> {
    Ok(())
}

/// The worker's own direct children, from every thread's `children` file
/// (`pidfd::direct_child_pids_in`).
#[cfg(unix)]
pub(super) fn direct_child_pids(pid: u32) -> Result<Vec<u32>> {
    direct_child_pids_in(Path::new(crate::agent_kind::DEFAULT_PROC_ROOT), pid)
}

/// The /proc root is ignored on Windows (ToolHelp parent links).
#[cfg(windows)]
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn direct_child_pids(pid: u32) -> Result<Vec<u32>> {
    direct_child_pids_in(Path::new(""), pid)
}

/// Every process under `root` that can still run code; zombies excluded
/// (see `pidfd::descendant_pids` for why that is what containment needs).
/// Windows-only after the census split: the unix teardown and
/// populated-domain checks read `census_descendants` instead, because a
/// foreign process is a *report*, never a populate-the-domain fact.
#[cfg(windows)]
pub(super) fn descendant_pids(root: u32) -> Result<Vec<u32>> {
    crate::pidfd::descendant_pids(root)
}

pub(super) type DescendantHandle = crate::pidfd::PidHandle;

/// The result of one teardown pass -- or a whole kill loop -- over the
/// containment domain: how many processes a signal reached, and which live
/// descendants refused it. A survivor is a process the kernel answered
/// `EPERM` for: another user's adopted stray (2026-11-30, gha-minutes:
/// `gha-runner`'s dirmngr/gpg-agent in a finished session's tree). It is
/// reported, never retried -- the verdict is the kernel's final answer -- and
/// never allowed to abort the rest of the teardown.
#[derive(Debug, Default)]
pub(crate) struct DescendantTeardown {
    pub(crate) signalled: usize,
    pub(crate) survivors: Vec<crate::process::ForeignProcess>,
}

impl DescendantTeardown {
    /// Record a process the kernel refused to signal. The census may have
    /// called this pid `Ours` moments earlier -- a `sudo` exec'd in between
    /// -- so the identity is captured here, at the moment the refusal is
    /// known, not from the census's stale answer. Windows never refuses:
    /// the job object reaches every member.
    #[cfg(unix)]
    fn note_survivor(&mut self, pid: u32) {
        if !self.survivors.iter().any(|known| known.pid == pid) {
            self.survivors
                .push(crate::process::ForeignProcess::capture(pid));
        }
    }

    /// Fold a later pass into this teardown, deduplicating survivors by pid:
    /// the census rediscovers the same foreign process on every pass, and
    /// the first capture is the report.
    pub(super) fn absorb(&mut self, other: DescendantTeardown) {
        self.signalled += other.signalled;
        for survivor in other.survivors {
            if !self.survivors.iter().any(|known| known.pid == survivor.pid) {
                self.survivors.push(survivor);
            }
        }
    }
}

/// The containment domain's signalable/non-signalable split, as the worker
/// logic consumes it: `ours` is what teardown acts on, `foreign` is what it
/// reports. Windows builds the same shape with everything in `ours` (see
/// `pidfd::census_descendants` there).
pub(super) fn census_descendants(root: u32) -> Result<crate::pidfd::DescendantCensus> {
    crate::pidfd::census_descendants(root, None, None)
}

pub(super) fn descendant_handles(root: u32) -> Result<Vec<DescendantHandle>> {
    crate::pidfd::census_descendants(root, None, None)?
        .ours
        .into_iter()
        .filter_map(|pid| DescendantHandle::open(pid, None).transpose())
        .collect()
}

#[cfg(unix)]
pub(super) fn signal_descendants(root: u32, signal: i32) -> Result<DescendantTeardown> {
    let handles = descendant_handles(root)?;
    let mut teardown = DescendantTeardown::default();
    for handle in &handles {
        match handle.signal(signal) {
            Ok(()) => teardown.signalled += 1,
            // EPERM says this pid is not ours to signal -- the definitive
            // verdict, not a transient failure. Recording it and continuing
            // is what makes the rest of the tree die: propagating the error
            // left every later descendant un-signalled and the session
            // wedged (the 2026-11-30 gha-minutes incident).
            Err(error) if crate::process::error_chain_is_eperm(&error) => {
                teardown.note_survivor(handle.pid());
            }
            Err(error) => return Err(error),
        }
    }
    Ok(teardown)
}

/// Repeated scans close the fork-vs-scan race: the first pass stops the
/// parents, and later passes catch children created immediately before the
/// signal arrived. pidfds make every individual signal immune to pid reuse.
/// The returned teardown is the WHOLE loop's: `signalled` accumulates across
/// passes and survivors dedupe, so the report describes the teardown, not
/// its final (empty) pass.
#[cfg(unix)]
pub(super) fn kill_descendants(root: u32, timeout: Duration) -> Result<DescendantTeardown> {
    let deadline = Instant::now() + timeout;
    let mut whole = DescendantTeardown::default();
    loop {
        let pass = signal_descendants(root, libc::SIGKILL)?;
        let converged = pass.signalled == 0;
        // Converged: nothing signalable was left to reach. Survivors cannot
        // be looped into dying -- EPERM does not wear off -- so returning
        // here is what keeps a finished teardown from spinning to the
        // timeout and surfacing as the wedged-session error.
        whole.absorb(pass);
        if converged {
            return Ok(whole);
        }
        if Instant::now() >= deadline {
            bail!("timed out killing contained workload descendants");
        }
        thread::sleep(DESCENDANT_POLL_INTERVAL);
    }
}

/// The leader has its own `Child::wait` thread. Only after that waiter has
/// reported completion may the lifecycle thread reap any other child,
/// avoiding a waitpid(-1) race that could steal the leader's exit status.
#[cfg(unix)]
pub(super) fn reap_adopted_children() -> Result<usize> {
    let mut reaped = 0;
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            reaped += 1;
            continue;
        }
        if pid == 0 {
            return Ok(reaped);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ECHILD) {
            return Ok(reaped);
        }
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error).context("reap adopted workload descendant");
    }
}

// --- Windows -------------------------------------------------------------------
//
// There is no subreaper, no SIGCHLD and no waitpid: containment is the
// session's Job Object (`sys::windows::job`), registered process-wide with
// `install_session_job` by the worker's startup. The functions below keep the
// Unix names and shapes so the lifecycle/runtime code reads the same.

/// No-op: the Job Object, not reparenting, is the containment boundary.
#[cfg(windows)]
pub(super) fn enable_child_subreaper() -> Result<()> {
    Ok(())
}

/// Deliver a wire signal to the session. Returns how many processes the
/// signal reached: the job's members for KILL, 1 for a graceful Ctrl-C, 0
/// when nothing was left to signal. Unsupported signals are errors. The job
/// object reaches every member, so a Windows teardown never reports
/// survivors.
#[cfg(windows)]
pub(super) fn signal_descendants(root: u32, signal: i32) -> Result<DescendantTeardown> {
    use crate::sys::windows::job::{session_job, KILLED_EXIT_CODE};
    use crate::sys::windows::signal::Signal;

    let reached = |count: usize| DescendantTeardown {
        signalled: count,
        survivors: Vec::new(),
    };
    match Signal::from_wire(signal)? {
        Signal::Probe => Ok(reached(descendant_pids(root)?.len())),
        Signal::Interrupt | Signal::Terminate => {
            let members = descendant_pids(root)?.len();
            if members == 0 {
                return Ok(reached(0));
            }
            crate::sys::windows::signal::write_graceful_input()
                .context("write Ctrl-C to the PTY")?;
            Ok(reached(1))
        }
        Signal::Kill => match session_job() {
            Some(job) => {
                let members = job.process_ids().context("list session job members")?.len();
                if members > 0 {
                    job.terminate(KILLED_EXIT_CODE)
                        .context("terminate session job")?;
                }
                Ok(reached(members))
            }
            None => {
                let handles = descendant_handles(root)?;
                for handle in &handles {
                    handle.signal(signal)?;
                }
                Ok(reached(handles.len()))
            }
        },
    }
}

/// Terminate the session job and wait (bounded) until it is observed empty.
#[cfg(windows)]
pub(super) fn kill_descendants(root: u32, timeout: Duration) -> Result<DescendantTeardown> {
    use crate::sys::windows::job::session_job;

    let deadline = Instant::now() + timeout;
    if let Some(job) = session_job() {
        // The count is best-effort bookkeeping; the kill itself is the job
        // being terminated until observed empty.
        let members = job.process_ids().map(|ids| ids.len()).unwrap_or(0);
        job.kill_until_empty(deadline)
            .context("timed out killing contained workload descendants")?;
        return Ok(DescendantTeardown {
            signalled: members,
            survivors: Vec::new(),
        });
    }
    loop {
        let teardown = signal_descendants(root, crate::sys::windows::signal::SIGKILL)?;
        if teardown.signalled == 0 {
            return Ok(teardown);
        }
        if Instant::now() >= deadline {
            bail!("timed out killing contained workload descendants");
        }
        thread::sleep(DESCENDANT_POLL_INTERVAL);
    }
}

/// No adopted children to reap on Windows: exited processes never linger as
/// zombies and the job's membership already excludes them.
#[cfg(windows)]
pub(super) fn reap_adopted_children() -> Result<usize> {
    Ok(0)
}

/// Real-tree teardown coverage. Unix-only: the census split and the
/// continue-past-EPERM teardown are unix behavior (the Windows job kills
/// every member and never refuses).
#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn spawn_sleeper() -> std::process::Child {
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn /bin/sleep")
    }

    /// kill_descendants converges on a real single-user tree: every live
    /// child is signalled, the loop ends on the first pass that reaches
    /// nothing new, and -- the property the 2026-11-30 wedge broke -- a
    /// teardown with nothing signalable left is Ok with no survivors, never
    /// the timeout error. Deliberately loose on the signalled count: sibling
    /// unit tests in this binary share the process, and everything each of
    /// them spawns is this process's descendant too.
    #[test]
    fn kill_descendants_converges_and_reports_no_survivors_on_our_tree() {
        let mut first = spawn_sleeper();
        let mut second = spawn_sleeper();
        let teardown = kill_descendants(std::process::id(), Duration::from_secs(10))
            .expect("teardown converges");
        assert!(
            teardown.survivors.is_empty(),
            "no survivor in a single-user tree: {:?}",
            teardown.survivors
        );
        assert!(
            teardown.signalled >= 2,
            "signalled {:?}",
            teardown.signalled
        );
        first.kill().ok();
        second.kill().ok();
        first.wait().ok();
        second.wait().ok();
    }

    /// Survivor bookkeeping dedupes by pid and Display names what it can:
    /// the closing report reads "pid N (uid U, command)" from a capture and
    /// degrades to "pid N" without readable details.
    #[test]
    fn survivor_capture_and_display() {
        let mut teardown = DescendantTeardown::default();
        teardown.note_survivor(std::process::id());
        teardown.note_survivor(std::process::id());
        assert_eq!(teardown.survivors.len(), 1, "dedup by pid");
        let rendered = teardown.survivors[0].to_string();
        // Details come from /proc, which only Linux exposes; elsewhere the
        // capture degrades to the bare pid by design (see
        // `foreign_process_details`).
        #[cfg(target_os = "linux")]
        assert!(
            rendered.starts_with(&format!("pid {} (", std::process::id())),
            "{rendered}"
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(rendered, format!("pid {}", std::process::id()));

        let bare = crate::process::ForeignProcess {
            pid: 42,
            uid: None,
            command: None,
        };
        assert_eq!(bare.to_string(), "pid 42");
    }
}
