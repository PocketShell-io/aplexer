//! The one pidfd/procfs toolkit: process-tree walks over `/proc`, pidfd
//! handles pinned to a process identity, and pidfd signalling.
//!
//! One reason to exist: three callers (the worker's containment sweeps, the
//! launcher's startup rollback, and the recorded-worker signal path) each
//! carried their own copy of "read every thread's `children` file", "open
//! a pidfd and re-check the start time", and "`pidfd_send_signal`, ESRCH is
//! fine". A recycled numeric pid must never be signalled in place of the
//! process a handle was opened for, and that rule is easier to keep in one
//! place. Every walk takes an optional [`Deadline`] so a bounded teardown
//! stops mid-walk when its budget runs out; every walk skips zombies, which
//! cannot run code and, having already reparented their children, hide no
//! subtree.

use anyhow::{bail, Result};
#[cfg(unix)]
use std::io;
use std::time::{Duration, Instant};

/// A wall-clock budget shared by every step of a tree walk or teardown, so
/// a large or forking tree cannot multiply a timeout by phases or by the
/// number of processes it creates.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(Instant);

impl Deadline {
    pub(crate) fn after(duration: Duration) -> Self {
        Self(Instant::now() + duration)
    }

    pub(crate) fn instant(self) -> Instant {
        self.0
    }

    pub(crate) fn check(self, operation: &str) -> Result<()> {
        if Instant::now() >= self.0 {
            bail!("timed out {operation}");
        }
        Ok(())
    }

    /// Sleep one poll interval (clipped to the remaining budget), failing
    /// on either side of the sleep if the budget is gone.
    pub(crate) fn sleep_poll(self, interval: Duration, operation: &str) -> Result<()> {
        self.check(operation)?;
        let remaining = self.0.saturating_duration_since(Instant::now());
        std::thread::sleep(interval.min(remaining));
        self.check(operation)
    }
}

fn check(deadline: Option<Deadline>, operation: &str) -> Result<()> {
    deadline.map_or(Ok(()), |deadline| deadline.check(operation))
}

/// Whether a live descendant is inside this process's containment power:
/// the kernel's own `kill(pid, 0)` verdict. `Ours` means a signal can reach
/// it. `Foreign` means the process exists and belongs to another user -- the
/// sudo/setuid exec a workload ran that daemonized and was adopted by the
/// subreaper worker once its parent died (2026-11-30, gha-minutes:
/// `gha-runner`'s dirmngr and gpg-agent sat in a finished session's tree and
/// every `a kill` answered "signal process: Operation not permitted"). EPERM
/// is a verdict, not a failure: no retry, and no grace period, ever changes
/// it, so a foreign process is OUTSIDE the containment domain rather than an
/// unproven part of it.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signalability {
    Ours,
    Foreign,
}

/// One containment sweep's answer: the live descendants it found, split by
/// [`Signalability`]. Which pids end up in which class is the walk mode's
/// business ([`CensusMode`]); consumers treat `ours` as the domain teardown
/// can act on and `foreign` as the survivors it must report. In
/// [`CensusMode::All`] everything lands in `ours` and `foreign` stays empty
/// -- the unclassified walk's shape.
#[derive(Debug, Default)]
pub(crate) struct DescendantCensus {
    pub(crate) ours: Vec<u32>,
    /// Constructed empty on Windows (see `windows_impl::census_descendants`);
    /// only the unix walks produce survivors.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) foreign: Vec<u32>,
}

impl DescendantCensus {
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn len(&self) -> usize {
        self.ours.len() + self.foreign.len()
    }
}

/// Whether the walk classifies what it finds, or counts everything. Unix
/// only: Windows' Job Object boundary has no per-process uid verdict to ask
/// for (see `windows_impl::census_descendants`).
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CensusMode {
    /// Every live descendant is counted and walked, ownership ignored: the
    /// startup containment sweep's mode, which must SEE -- and loudly refuse
    /// -- what it cannot stop, never quietly exclude it.
    All,
    /// `kill(pid, 0)` splits the tree. A `Foreign` process is recorded but
    /// not walked into: its own `/proc/<pid>/task` would refuse the children
    /// read with EPERM anyway, and no process beneath it carries a signal
    /// permission its parent lacks. This is the teardown and
    /// populated-domain mode.
    Signalable,
}

/// The kernel's permission verdict for `kill(pid, 0)`, through which
/// [`CensusMode::Signalable`] walks split the tree. `ESRCH` after the walk's
/// zombie filter is the ordinary vanish race and comes back as the error the
/// walk already knows how to skip; every other failure is a failure.
#[cfg(unix)]
fn classify_signalability(pid: u32) -> io::Result<Signalability> {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return Ok(Signalability::Ours);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EPERM) => Ok(Signalability::Foreign),
        _ => Err(error),
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::{
        check, classify_signalability, CensusMode, Deadline, DescendantCensus, Signalability,
    };
    use anyhow::{bail, Context, Result};
    use std::collections::{HashSet, VecDeque};
    use std::fs::{self, File};
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};
    use std::path::Path;

    use crate::agent_kind::DEFAULT_PROC_ROOT;
    use crate::{pidfd_open, process_is_zombie, process_start_time_ticks};

    /// How many times one pid's task list is re-read after a task vanished
    /// mid-scan before the union so far is taken as its child set.
    const VANISHED_TASK_RESCANS: usize = 3;

    /// A procfs read that failed because the process or thread is gone:
    /// ENOENT after it was reaped, ESRCH while its entry is still being torn
    /// down. The latter used to fail a finishing session closed ("inspect
    /// descendants: read /proc/<pid>/task: No such process").
    fn vanished(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    /// `vanished` for an identity read that went through `anyhow`: reading
    /// `/proc/<pid>/stat` of a process that is exiting fails ESRCH ("identify
    /// process N: read /proc/N/stat: No such process" used to fail `a kill`).
    fn process_gone(error: &anyhow::Error) -> bool {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<io::Error>())
            .is_some_and(vanished)
    }

    /// Every child attached to any thread of `pid`, from
    /// `<proc_root>/<pid>/task/*/children`. Reading only the thread-group
    /// leader's file can miss children forked by another thread, which would
    /// be a containment escape for multi-threaded tools. A task that vanishes
    /// mid-read is skipped (and the task list re-read); a process that is
    /// gone has no children.
    ///
    /// `proc_root` is always the real `/proc` for containment work;
    /// `agent_kind`'s detection walk shares this exact reader so its unit tests
    /// can drive a synthetic tree instead of spawning processes.
    pub(crate) fn direct_child_pids_in(proc_root: &Path, pid: u32) -> Result<Vec<u32>> {
        read_direct_children(proc_root, pid, None)
    }

    fn read_direct_children(
        proc_root: &Path,
        pid: u32,
        deadline: Option<Deadline>,
    ) -> Result<Vec<u32>> {
        check(deadline, "scanning process tree")?;
        let tasks_path = proc_root.join(pid.to_string()).join("task");
        let mut children = HashSet::new();
        // A thread that exits mid-scan hands its children to a surviving
        // thread of the same group, possibly one this pass already read, so
        // a pass that saw a task vanish is repeated (bounded) and unioned.
        for _ in 0..VANISHED_TASK_RESCANS {
            let tasks = match fs::read_dir(&tasks_path) {
                Ok(tasks) => tasks,
                // The whole process exited between being listed as a child
                // and this read: ENOENT once reaped, ESRCH while procfs
                // still holds the dying entry. Either way it has no
                // children left -- they were reparented to the subreaper.
                Err(error) if vanished(&error) => return Ok(children.into_iter().collect()),
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", tasks_path.display()))
                }
            };
            let mut task_vanished = false;
            for task in tasks {
                check(deadline, "scanning process tree")?;
                let Ok(task) = task else { continue };
                let Some(tid) = task
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                else {
                    continue;
                };
                let path = tasks_path.join(tid.to_string()).join("children");
                let text = match fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(error) if vanished(&error) => {
                        task_vanished = true;
                        continue;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("read {}", path.display()))
                    }
                };
                children.extend(
                    text.split_whitespace()
                        .filter_map(|value| value.parse::<u32>().ok()),
                );
            }
            if !task_vanished {
                break;
            }
        }
        Ok(children.into_iter().collect())
    }

    /// Every process under `root` that can still run code, breadth-first.
    ///
    /// Zombies are deliberately excluded. A process that has exited but has not
    /// been reaped still appears in its parent's `children` file, still answers
    /// `kill(pid, 0)`, and still yields a working pidfd -- so before this filter
    /// existed one unreaped descendant made `workload_populated` report the
    /// containment domain permanently populated (the lifecycle could never prove
    /// it empty, so the worker never finished) and made `kill_descendants` spin
    /// until its timeout, because SIGKILL to a zombie changes nothing.
    ///
    /// Skipping a zombie hides no subtree: a process's children are reparented
    /// to the nearest subreaper at the moment it exits, so by the time it is a
    /// zombie it has none left to walk.
    /// The unclassified walk: every live descendant in one list. The
    /// containment consumers read [`census_descendants`] now -- the domain
    /// is the signalable one -- and the startup sweep needs the bounded
    /// [`descendant_pids_until`]; this unbounded form is kept for API
    /// symmetry with the other platforms, whose `procs` still reach it.
    #[allow(dead_code)]
    pub(crate) fn descendant_pids(root: u32) -> Result<Vec<u32>> {
        walk_descendants(root, None, None, CensusMode::All, classify_signalability).map(census_pids)
    }

    /// `descendant_pids` for a bounded teardown: checks `deadline` before every
    /// procfs read and refuses a tree larger than `max_descendants`, so a
    /// hostile or runaway tree cannot consume every descriptor the caller
    /// would pin it with.
    pub(crate) fn descendant_pids_until(
        root: u32,
        deadline: Deadline,
        max_descendants: usize,
    ) -> Result<Vec<u32>> {
        walk_descendants(
            root,
            Some(deadline),
            Some(max_descendants),
            CensusMode::All,
            classify_signalability,
        )
        .map(census_pids)
    }

    /// The containment census: every live descendant of [root] split by
    /// signalability (see [`CensusMode::Signalable`]). Teardown walks this to
    /// know what to signal; `workload_populated` walks it to know whether
    /// anything it can affect remains. `deadline`/`max_descendants` bound the
    /// sweep exactly as the unsplit walk's do.
    pub(crate) fn census_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
    ) -> Result<DescendantCensus> {
        walk_descendants(
            root,
            deadline,
            max_descendants,
            CensusMode::Signalable,
            classify_signalability,
        )
    }

    fn census_pids(census: DescendantCensus) -> Vec<u32> {
        census.ours.into_iter().chain(census.foreign).collect()
    }

    fn walk_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
        mode: CensusMode,
        probe: impl Fn(u32) -> io::Result<Signalability> + Copy,
    ) -> Result<DescendantCensus> {
        let mut pending = VecDeque::from([root]);
        let mut seen = HashSet::from([root]);
        let mut census = DescendantCensus::default();
        while let Some(parent) = pending.pop_front() {
            check(deadline, "scanning process tree")?;
            for child in read_direct_children(Path::new(DEFAULT_PROC_ROOT), parent, deadline)? {
                if !seen.insert(child)
                    || process_is_zombie(child)
                    || crate::process::worker_session_id_in_proc_environ(child).is_some()
                {
                    continue;
                }
                let walk_into = match mode {
                    CensusMode::All => {
                        census.ours.push(child);
                        true
                    }
                    CensusMode::Signalable => match probe(child) {
                        Ok(Signalability::Ours) => {
                            census.ours.push(child);
                            true
                        }
                        Ok(Signalability::Foreign) => {
                            census.foreign.push(child);
                            // Not walked into: this process's own children
                            // file would fail the read with EPERM, and no
                            // process beneath it can be signalled by us
                            // either way. Its live existence is recorded --
                            // that is what keeps the report honest -- but it
                            // never again reaches `pending`.
                            false
                        }
                        // Gone between the children read and the probe: the
                        // same vanish race the zombie filter exists for.
                        Err(error) if vanished(&error) => false,
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("classify descendant {child}"))
                        }
                    },
                };
                if max_descendants.is_some_and(|max| census.len() >= max) {
                    bail!(
                        "process tree exceeds safe descendant limit of {}",
                        max_descendants.unwrap_or(0)
                    );
                }
                if walk_into {
                    pending.push_back(child);
                }
            }
        }
        Ok(census)
    }

    /// A pidfd pinned to one process identity: the start time read before the
    /// open must match the one read after it, so a numeric pid recycled between
    /// a tree walk and the open can never redirect a signal.
    #[derive(Debug)]
    pub(crate) struct PidHandle {
        pid: u32,
        start_time_ticks: u64,
        pidfd: File,
    }

    impl PidHandle {
        /// `Ok(None)` when there is no such process by the time it is looked at
        /// -- gone from `/proc`, `ESRCH` from `pidfd_open`, or a different
        /// process (a recycled pid) behind the handle just opened. Any other
        /// failure to read the identity is an error, never a silent skip.
        pub(crate) fn open(pid: u32, deadline: Option<Deadline>) -> Result<Option<Self>> {
            check(deadline, "opening process handle")?;
            let start_time_ticks = match process_start_time_ticks(pid) {
                Ok(value) => value,
                Err(error) if process_gone(&error) => return Ok(None),
                Err(error) => return Err(error).with_context(|| format!("identify process {pid}")),
            };
            check(deadline, "opening process handle")?;
            let pidfd = match pidfd_open(pid) {
                Ok(pidfd) => pidfd,
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
                Err(error) => return Err(error).with_context(|| format!("open pidfd for {pid}")),
            };
            check(deadline, "opening process handle")?;
            // Pin first, then re-read identity.
            match process_start_time_ticks(pid) {
                Ok(current) if current == start_time_ticks => Ok(Some(Self {
                    pid,
                    start_time_ticks,
                    pidfd,
                })),
                Ok(_) => Ok(None),
                Err(error) if process_gone(&error) => Ok(None),
                Err(error) => Err(error).with_context(|| format!("recheck process {pid} identity")),
            }
        }

        pub(crate) fn pid(&self) -> u32 {
            self.pid
        }

        pub(crate) fn start_time_ticks(&self) -> u64 {
            self.start_time_ticks
        }

        /// Signal through the pidfd; a process that has already exited is not
        /// an error.
        pub(crate) fn signal(&self, signal: i32) -> Result<()> {
            send_signal(&self.pidfd, signal).with_context(|| format!("signal process {}", self.pid))
        }
    }

    impl AsRawFd for PidHandle {
        fn as_raw_fd(&self) -> RawFd {
            self.pidfd.as_raw_fd()
        }
    }

    /// `pidfd_send_signal(2)` on any pidfd. `ESRCH` -- the process exited after
    /// the handle was opened -- is success: there is nothing left to signal, and
    /// the handle guarantees the signal never reached anything else.
    pub(crate) fn send_signal(pidfd: &File, signal: i32) -> io::Result<()> {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::Command;
        use std::time::{Duration, Instant};

        #[test]
        fn a_handle_pins_and_probes_the_current_process() {
            let deadline = Deadline::after(Duration::from_secs(1));
            let handle = PidHandle::open(std::process::id(), Some(deadline))
                .expect("open current-process pidfd")
                .expect("current process is present");
            assert_eq!(handle.pid(), std::process::id());
            assert_eq!(
                handle.start_time_ticks(),
                process_start_time_ticks(std::process::id()).unwrap()
            );
            handle.signal(0).expect("probe pidfd_send_signal");
        }

        #[test]
        fn an_expired_deadline_stops_a_walk_before_procfs_io() {
            let deadline = Deadline::after(Duration::ZERO);
            let error = descendant_pids_until(std::process::id(), deadline, 16)
                .expect_err("expired scan must fail");
            assert!(error.to_string().contains("timed out"));
            let error = PidHandle::open(std::process::id(), Some(deadline))
                .expect_err("expired open must fail");
            assert!(error.to_string().contains("timed out"));
        }

        #[test]
        fn a_gone_pid_opens_to_none() {
            // A pid nobody can hold: beyond pid_max.
            assert!(PidHandle::open(u32::MAX - 1, None).unwrap().is_none());
        }

        /// A process caught mid-exit makes procfs answer ESRCH, not ENOENT;
        /// both mean "gone" to the walks and the identity reads, while any
        /// other failure stays an error (fail closed).
        #[test]
        fn esrch_from_a_dying_process_reads_as_gone() {
            let esrch = io::Error::from_raw_os_error(libc::ESRCH);
            assert!(vanished(&esrch));
            assert!(vanished(&io::Error::from(io::ErrorKind::NotFound)));
            assert!(!vanished(&io::Error::from_raw_os_error(libc::EACCES)));
            let wrapped = anyhow::Error::new(esrch).context("read /proc/1/stat");
            assert!(process_gone(&wrapped));
            let denied = anyhow::Error::new(io::Error::from_raw_os_error(libc::EACCES))
                .context("read /proc/1/stat");
            assert!(!process_gone(&denied));
        }

        fn spawn_sleeper() -> std::process::Child {
            Command::new("/bin/sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn /bin/sleep")
        }

        /// Wait (bounded) until [pid] lists [expected] among its children:
        /// a fresh fork is visible in the parent's `children` file before
        /// the child execs, so a spin here is ordering, not flakiness.
        fn wait_for_children(pid: u32, expected: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let found = read_direct_children(Path::new(DEFAULT_PROC_ROOT), pid, None)
                    .expect("read children of the test process")
                    .len();
                if found >= expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "children of {pid} never reached {expected}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// The real kernel verdict for this process's own live children is
        /// `Ours`, and the census's `foreign` class stays empty: the split
        /// never invents exclusions for processes the kernel permits
        /// signals to.
        #[test]
        fn census_classifies_live_children_of_this_process() {
            let mut first = spawn_sleeper();
            let mut second = spawn_sleeper();
            wait_for_children(std::process::id(), 2);
            let census =
                census_descendants(std::process::id(), None, None).expect("census of real tree");
            assert!(census.ours.contains(&first.id()), "ours: {:?}", census.ours);
            assert!(
                census.ours.contains(&second.id()),
                "ours: {:?}",
                census.ours
            );
            assert!(
                census.foreign.is_empty(),
                "nothing foreign in a single-user tree: {:?}",
                census.foreign
            );
            first.kill().expect("kill first sleeper");
            second.kill().expect("kill second sleeper");
            first.wait().expect("reap first");
            second.wait().expect("reap second");
        }

        /// The 2026-11-30 wedge's shape, with the foreign verdict injected:
        /// a real two-level tree whose middle process the probe answers
        /// `EPERM` for lands in `foreign`, is not walked into -- the
        /// grandchild a real walk would have surfaced never appears in
        /// either class -- and the rest of the tree classifies normally.
        #[test]
        fn a_foreign_verdict_excludes_a_subtree_from_the_census() {
            // Two-level: `sh` forks its own `sleep`, so walking INTO the
            // middle process would surface that grandchild.
            let mut middle = Command::new("/bin/sh")
                .arg("-c")
                .arg("sleep 30 & wait")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn two-level tree");
            let middle_pid = middle.id();
            wait_for_children(std::process::id(), 1);
            let deadline = Instant::now() + Duration::from_secs(5);
            let grandchildren = loop {
                let found = read_direct_children(Path::new(DEFAULT_PROC_ROOT), middle_pid, None)
                    .expect("read children of the middle process");
                if !found.is_empty() {
                    break found;
                }
                assert!(
                    Instant::now() < deadline,
                    "the middle process never forked its sleeper"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(!grandchildren.is_empty());

            let foreign = |pid: u32| {
                if pid == middle_pid {
                    // The walk's contract, not the raw syscall's: the probe
                    // ANSWERS `Foreign` for the EPERM verdict; the walk's
                    // Err arm is for real kernel failures (ESRCH, ...).
                    Ok(Signalability::Foreign)
                } else {
                    classify_signalability(pid)
                }
            };
            let census = walk_descendants(
                std::process::id(),
                None,
                None,
                CensusMode::Signalable,
                foreign,
            )
            .expect("census with injected foreign verdict");
            assert!(census.foreign.contains(&middle_pid));
            assert!(!census.ours.contains(&middle_pid));
            for grandchild in &grandchildren {
                assert!(
                    !census.ours.contains(grandchild),
                    "grandchild {grandchild} of a foreign verdict must not be walked into"
                );
                assert!(!census.foreign.contains(grandchild));
            }

            // Cleanup: the middle process and its forked sleeper, which is
            // NOT this process's child and would otherwise linger 30s.
            unsafe { libc::kill(middle_pid as libc::pid_t, libc::SIGKILL) };
            for grandchild in &grandchildren {
                unsafe { libc::kill(*grandchild as libc::pid_t, libc::SIGKILL) };
            }
            middle.wait().expect("reap middle");
        }
    }
}

/// Windows counterpart of the pidfd toolkit: process handles pinned to a
/// `{pid, creation time}` identity, and process-tree walks through the
/// session Job Object (or ToolHelp parent links when no job is installed).
/// See `sys::windows::job`.
#[cfg(windows)]
pub(crate) use windows_impl::*;

#[cfg(windows)]
mod windows_impl {
    use super::{check, Deadline, DescendantCensus};
    use crate::sys::windows::job::{self, PinnedProcess};
    use crate::sys::windows::signal::Signal;
    use anyhow::{bail, Context, Result};
    use std::collections::{HashSet, VecDeque};
    use std::path::Path;

    /// Direct children of `pid` (the `/proc` root is ignored on Windows).
    pub(crate) fn direct_child_pids_in(_proc_root: &Path, pid: u32) -> Result<Vec<u32>> {
        job::child_pids(pid).with_context(|| format!("list children of {pid}"))
    }

    /// Every live process that belongs to the session containment domain
    /// below `root`: the session job's members when a job is installed
    /// (authoritative, includes daemonized descendants), otherwise the
    /// ToolHelp parent tree.
    pub(crate) fn descendant_pids(root: u32) -> Result<Vec<u32>> {
        walk_descendants(root, None, None)
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn descendant_pids_until(
        root: u32,
        deadline: Deadline,
        max_descendants: usize,
    ) -> Result<Vec<u32>> {
        walk_descendants(root, Some(deadline), Some(max_descendants))
    }

    /// The containment census's Windows shape: everything unclassified. The
    /// Job Object is the containment boundary here, and `TerminateJobObject`
    /// reaches members no uid check would allow a per-process signal to --
    /// the Linux/macOS foreign-process split has no Windows failure mode to
    /// answer. Every pid lands in `ours`; `foreign` stays empty, and the
    /// teardown never reports survivors.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn census_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
    ) -> Result<DescendantCensus> {
        Ok(DescendantCensus {
            ours: walk_descendants(root, deadline, max_descendants)?,
            foreign: Vec::new(),
        })
    }

    fn walk_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
    ) -> Result<Vec<u32>> {
        check(deadline, "scanning process tree")?;
        let mut found = Vec::new();
        if let Some(job) = job::session_job() {
            for pid in job.process_ids().context("list session job members")? {
                if pid != root {
                    found.push(pid);
                }
            }
        } else {
            let mut pending = VecDeque::from([root]);
            let mut seen = HashSet::from([root]);
            while let Some(parent) = pending.pop_front() {
                check(deadline, "scanning process tree")?;
                for child in direct_child_pids_in(Path::new(""), parent)? {
                    if seen.insert(child) {
                        found.push(child);
                        pending.push_back(child);
                    }
                }
            }
        }
        if let Some(max) = max_descendants {
            if found.len() > max {
                bail!("process tree exceeds safe descendant limit of {max}");
            }
        }
        Ok(found)
    }

    /// A process handle pinned to one identity (see `PinnedProcess`).
    #[derive(Debug)]
    pub(crate) struct PidHandle {
        process: PinnedProcess,
    }

    impl PidHandle {
        /// `Ok(None)` when there is no such live process.
        pub(crate) fn open(pid: u32, deadline: Option<Deadline>) -> Result<Option<Self>> {
            check(deadline, "opening process handle")?;
            let process =
                PinnedProcess::open(pid).with_context(|| format!("identify process {pid}"))?;
            Ok(process.map(|process| Self { process }))
        }

        pub(crate) fn pid(&self) -> u32 {
            self.process.pid()
        }

        /// The creation FILETIME: the Windows "start time ticks".
        #[cfg_attr(windows, allow(dead_code))]
        pub(crate) fn start_time_ticks(&self) -> u64 {
            self.process.creation_time()
        }

        #[cfg_attr(windows, allow(dead_code))]
        pub(crate) fn exited(&self) -> Result<bool> {
            self.process
                .is_exited()
                .with_context(|| format!("poll process {}", self.pid()))
        }

        /// Probe (0) or KILL; other signals have no per-process meaning on
        /// Windows. An already-exited process is not an error.
        pub(crate) fn signal(&self, signal: i32) -> Result<()> {
            match Signal::from_wire(signal)? {
                Signal::Probe => Ok(()),
                Signal::Kill => self
                    .process
                    .terminate(job::KILLED_EXIT_CODE)
                    .with_context(|| format!("terminate process {}", self.pid())),
                other => bail!(
                    "signal {} cannot be sent to a bare process on Windows",
                    other.wire()
                ),
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        fn spawn_ping() -> std::process::Child {
            Command::new("cmd")
                .args(["/c", "ping -n 30 127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn cmd")
        }

        #[test]
        fn a_handle_pins_and_probes_the_current_process() {
            let handle = PidHandle::open(std::process::id(), None)
                .expect("open current process")
                .expect("current process is present");
            assert_eq!(handle.pid(), std::process::id());
            assert!(handle.start_time_ticks() > 0);
            assert!(!handle.exited().unwrap());
            handle.signal(0).expect("probe");
            assert!(handle.signal(1).is_err(), "HUP is unsupported");
        }

        #[test]
        fn an_expired_deadline_stops_open_and_walk() {
            let deadline = Deadline::after(Duration::ZERO);
            assert!(PidHandle::open(std::process::id(), Some(deadline)).is_err());
            assert!(descendant_pids_until(std::process::id(), deadline, 16).is_err());
        }

        #[test]
        fn a_gone_pid_opens_to_none() {
            assert!(PidHandle::open(u32::MAX - 1, None).unwrap().is_none());
        }

        #[test]
        fn kill_through_a_handle_ends_the_process() {
            let mut child = spawn_ping();
            let handle = PidHandle::open(child.id(), None).unwrap().unwrap();
            handle.signal(9).unwrap();
            child.wait().unwrap();
            assert!(handle.exited().unwrap());
            handle.signal(9).expect("killing an exited process is fine");
        }

        #[test]
        fn descendants_walk_finds_children_via_toolhelp() {
            let mut child = spawn_ping();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut found = false;
            while !found && Instant::now() < deadline {
                found = descendant_pids(std::process::id())
                    .unwrap()
                    .contains(&child.id());
                std::thread::sleep(Duration::from_millis(10));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(found);
        }
    }
}

/// macOS counterpart of the pidfd toolkit: process handles pinned to a
/// `{pid, libproc start time}` identity, and process-tree walks over
/// libproc parent links. See `sys::macos`.
///
/// No pidfd, no `/proc`, no subreaper on macOS: a recycled numeric pid can
/// never redirect a signal because every handle re-validates the libproc
/// start time after opening (which is only a `kill(pid, 0)` existence
/// probe) and `signal` re-checks it before signalling. A pid that was
/// recycled between the check and the `kill` can still receive a stray
/// signal in theory -- the same residual race Linux had before pidfds --
/// but the window is one syscall wide and every destructive caller
/// re-verifies identity first (see `signal_recorded_worker`).
#[cfg(target_os = "macos")]
pub(crate) use macos_impl::*;

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::{
        check, classify_signalability, CensusMode, Deadline, DescendantCensus, Signalability,
    };
    use crate::sys::macos;
    use anyhow::{bail, Context, Result};
    use std::collections::{HashSet, VecDeque};
    use std::io;
    use std::path::Path;

    /// Direct children of `pid` (the `/proc` root is ignored on macOS).
    /// How many times one pid's task list is re-read after a task vanished
    /// mid-scan before the union so far is taken as its child set.
    const VANISHED_TASK_RESCANS: usize = 3;

    /// A procfs read that failed because the process or thread is gone:
    /// ENOENT after it was reaped, ESRCH while its entry is still being torn
    /// down. The latter used to fail a finishing session closed ("inspect
    /// descendants: read /proc/<pid>/task: No such process").
    pub(crate) fn vanished(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    pub(crate) fn direct_child_pids_in(_proc_root: &Path, pid: u32) -> Result<Vec<u32>> {
        Ok(macos::direct_children_of(pid))
    }

    /// Every live non-zombie process under `root`, breadth-first over
    /// libproc parent links. Zombies are excluded for the same reason as
    /// on Linux (see `linux::walk_descendants`): an unreaped descendant
    /// reads as signalable but cannot run code, so counting it would pin
    /// `workload_populated` true forever.
    /// The unclassified walk, for API symmetry with the linux twin; the
    /// containment consumers read [`census_descendants`].
    #[allow(dead_code)]
    pub(crate) fn descendant_pids(root: u32) -> Result<Vec<u32>> {
        walk_descendants(root, None, None, CensusMode::All, classify_signalability).map(census_pids)
    }

    /// `descendant_pids` for a bounded teardown: checks `deadline` before
    /// every libproc pass and refuses a tree larger than `max_descendants`.
    pub(crate) fn descendant_pids_until(
        root: u32,
        deadline: Deadline,
        max_descendants: usize,
    ) -> Result<Vec<u32>> {
        walk_descendants(
            root,
            Some(deadline),
            Some(max_descendants),
            CensusMode::All,
            classify_signalability,
        )
        .map(census_pids)
    }

    /// The containment census: the macOS twin of `linux::census_descendants`.
    /// The snapshot's parent links are world-readable here, so a foreign
    /// process's subtree is *visible* -- and still not walked into, for the
    /// same reason as on Linux: nothing beneath a process the kernel refuses
    /// signals for can be signalled by us either way.
    pub(crate) fn census_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
    ) -> Result<DescendantCensus> {
        walk_descendants(
            root,
            deadline,
            max_descendants,
            CensusMode::Signalable,
            classify_signalability,
        )
    }

    fn census_pids(census: DescendantCensus) -> Vec<u32> {
        census.ours.into_iter().chain(census.foreign).collect()
    }

    fn walk_descendants(
        root: u32,
        deadline: Option<Deadline>,
        max_descendants: Option<usize>,
        mode: CensusMode,
        probe: impl Fn(u32) -> io::Result<Signalability> + Copy,
    ) -> Result<DescendantCensus> {
        check(deadline, "scanning process tree")?;
        // One machine-wide snapshot, then a pure in-memory walk: cheaper
        // than one `proc_listchildpids` syscall per process, and stable
        // under concurrent fork/exit.
        let mut children_of: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        for pid in macos::all_pids() {
            check(deadline, "scanning process tree")?;
            if pid == 0 || macos::proc_is_zombie(pid) {
                continue;
            }
            if let Some(ppid) = macos::proc_ppid(pid) {
                children_of.entry(ppid).or_default().push(pid);
            }
        }
        let mut pending = VecDeque::from([root]);
        let mut seen = HashSet::from([root]);
        let mut census = DescendantCensus::default();
        while let Some(parent) = pending.pop_front() {
            check(deadline, "scanning process tree")?;
            if let Some(children) = children_of.get(&parent) {
                for child in children {
                    if !seen.insert(*child)
                        || crate::process::worker_session_id_in_proc_environ(*child).is_some()
                    {
                        continue;
                    }
                    let walk_into = match mode {
                        CensusMode::All => {
                            census.ours.push(*child);
                            true
                        }
                        CensusMode::Signalable => match probe(*child) {
                            Ok(Signalability::Ours) => {
                                census.ours.push(*child);
                                true
                            }
                            Ok(Signalability::Foreign) => {
                                census.foreign.push(*child);
                                false
                            }
                            Err(error) if vanished(&error) => false,
                            Err(error) => {
                                return Err(error)
                                    .with_context(|| format!("classify descendant {child}"))
                            }
                        },
                    };
                    if max_descendants.is_some_and(|max| census.len() >= max) {
                        bail!(
                            "process tree exceeds safe descendant limit of {}",
                            max_descendants.unwrap_or(0)
                        );
                    }
                    if walk_into {
                        pending.push_back(*child);
                    }
                }
            }
        }
        Ok(census)
    }

    /// A process handle pinned to one identity: the libproc start time read
    /// before the existence probe must match the one read after it, so a
    /// numeric pid recycled between a tree walk and the open can never
    /// redirect a signal silently.
    #[derive(Debug)]
    pub(crate) struct PidHandle {
        pid: u32,
        start_time_us: u64,
    }

    impl PidHandle {
        /// `Ok(None)` when there is no such process by the time it is
        /// looked at -- a failed `kill(pid, 0)`, or a different process
        /// (a recycled pid) behind the handle just opened. Any other
        /// failure to read the identity is an error, never a silent skip.
        pub(crate) fn open(pid: u32, deadline: Option<Deadline>) -> Result<Option<Self>> {
            check(deadline, "opening process handle")?;
            let start_time_us = match macos::proc_start_time_us(pid) {
                Some(value) => value,
                None => return Ok(None),
            };
            check(deadline, "opening process handle")?;
            // Existence probe, then re-read the identity: only a process
            // that survived both with the same start time is pinned.
            let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 || io_error_is_eperm();
            if !alive {
                return Ok(None);
            }
            check(deadline, "opening process handle")?;
            match macos::proc_start_time_us(pid) {
                Some(current) if current == start_time_us => Ok(Some(Self { pid, start_time_us })),
                Some(_) => Ok(None),
                None => Ok(None),
            }
        }

        pub(crate) fn pid(&self) -> u32 {
            self.pid
        }

        pub(crate) fn start_time_ticks(&self) -> u64 {
            self.start_time_us
        }

        pub(crate) fn exited(&self) -> Result<bool> {
            let rc = unsafe { libc::kill(self.pid as libc::pid_t, 0) };
            if rc == 0 {
                return Ok(false);
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(true),
                // Exists but owned by another user: not exited.
                Some(libc::EPERM) => Ok(false),
                _ => Err(error).with_context(|| format!("probe process {}", self.pid)),
            }
        }

        /// Signal through the pinned identity: the start time is
        /// re-validated first, and an already-exited process is not an
        /// error. `0` probes without disturbing the process.
        pub(crate) fn signal(&self, signal: i32) -> Result<()> {
            match macos::proc_start_time_us(self.pid) {
                Some(current) if current == self.start_time_us => {}
                Some(_) => bail!(
                    "process {} has been reused (recorded start {}, current start {}); refusing to signal",
                    self.pid,
                    self.start_time_us,
                    macos::proc_start_time_us(self.pid).unwrap_or(0)
                ),
                None => return Ok(()),
            }
            let rc = unsafe { libc::kill(self.pid as libc::pid_t, signal) };
            if rc == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            Err(error).with_context(|| format!("signal process {}", self.pid))
        }
    }

    fn io_error_is_eperm() -> bool {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        fn spawn_sleep() -> std::process::Child {
            Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep")
        }

        #[test]
        fn a_handle_pins_and_probes_the_current_process() {
            let handle = PidHandle::open(std::process::id(), None)
                .expect("open current process")
                .expect("current process is present");
            assert_eq!(handle.pid(), std::process::id());
            assert!(handle.start_time_ticks() > 0);
            assert!(!handle.exited().unwrap());
            handle.signal(0).expect("probe");
        }

        #[test]
        fn an_expired_deadline_stops_open_and_walk() {
            let deadline = Deadline::after(Duration::ZERO);
            assert!(PidHandle::open(std::process::id(), Some(deadline)).is_err());
            assert!(descendant_pids_until(std::process::id(), deadline, 16).is_err());
        }

        #[test]
        fn a_gone_pid_opens_to_none() {
            assert!(PidHandle::open(u32::MAX - 1, None).unwrap().is_none());
        }

        #[test]
        fn kill_through_a_handle_ends_the_process() {
            let mut child = spawn_sleep();
            let handle = PidHandle::open(child.id(), None).unwrap().unwrap();
            handle.signal(9).unwrap();
            child.wait().unwrap();
            assert!(handle.exited().unwrap());
            handle.signal(9).expect("killing an exited process is fine");
        }

        #[test]
        fn descendants_walk_finds_spawned_children() {
            let mut child = spawn_sleep();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut found = false;
            while !found && Instant::now() < deadline {
                found = descendant_pids(std::process::id())
                    .unwrap()
                    .contains(&child.id());
                std::thread::sleep(Duration::from_millis(10));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(found);
        }
    }
}
