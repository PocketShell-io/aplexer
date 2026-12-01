//! Process primitives: the SIGCHLD contract for child management,
//! kill-grace validation, `/proc` liveness and identity probing (pid reuse,
//! zombies, boot id), pidfd creation, session-id discovery from ancestor
//! environments, and the PTY/exec helpers used to spawn workers.

#[cfg(unix)]
use anyhow::{anyhow, Context};
use anyhow::{bail, Result};
use std::env;
#[cfg(unix)]
use std::ffi::CString;
use std::fmt;
#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

#[cfg(windows)]
pub use self::windows_impl::*;

/// Long enough for graceful shutdown, but bounded so an authenticated local
/// client cannot monopolize a worker's serialized kill path indefinitely.
pub const MAX_KILL_GRACE_MS: u64 = 30_000;

/// Restore the standalone process contract needed by `std::process::Child`.
/// This changes a process-wide disposition and is therefore reserved for the
/// CLI and worker binaries, never the embeddable Rust/Python API.
#[cfg(unix)]
pub fn normalize_sigchld_for_child_management() -> Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("restore SIGCHLD default disposition");
        }
    }
    Ok(())
}

/// Validate, without changing it, the embedding process's SIGCHLD contract.
/// Custom handlers remain installed. SIG_IGN and SA_NOCLDWAIT are rejected
/// because either may auto-reap a worker before the API can wait for it.
#[cfg(unix)]
pub fn ensure_sigchld_compatible_for_child_management() -> Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) != 0 {
            return Err(io::Error::last_os_error()).context("inspect SIGCHLD disposition");
        }
        if action.sa_sigaction == libc::SIG_IGN {
            bail!(
                "SIGCHLD disposition is SIG_IGN; in-process session startup requires child wait ownership"
            );
        }
        if action.sa_flags & libc::SA_NOCLDWAIT != 0 {
            bail!(
                "SIGCHLD disposition uses SA_NOCLDWAIT; in-process session startup requires child wait ownership"
            );
        }
    }
    Ok(())
}

pub fn kill_grace_duration(grace_ms: u64) -> Result<Duration> {
    if grace_ms > MAX_KILL_GRACE_MS {
        bail!("kill grace exceeds maximum of {MAX_KILL_GRACE_MS} ms");
    }
    Ok(Duration::from_millis(grace_ms))
}

/// Session identity for `a whoami` / bare `a transcript` / messaging.
///
/// Prefer `APLEXER_SESSION_ID` on this process (the worker stamps it on the
/// workload). If a tool subprocess cleared its environment, walk parent
/// `/proc/<pid>/environ` until we find the stamp -- agent CLIs often spawn
/// `bash`/`env -i` without passing the aplexer vars through.
pub fn discover_session_id() -> Option<Uuid> {
    let direct = parse_session_id_env(env::var_os("APLEXER_SESSION_ID"));
    #[cfg(unix)]
    {
        direct.or_else(session_id_from_ancestor_environ)
    }
    // Windows: the same ancestor walk, over ToolHelp parent links and each
    // ancestor's PEB environment block.
    #[cfg(windows)]
    {
        direct.or_else(windows_impl::session_id_from_ancestor_environ)
    }
}

pub(crate) fn parse_session_id_env(raw: Option<std::ffi::OsString>) -> Option<Uuid> {
    let raw = raw?.into_string().ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse().ok()
}

#[cfg(unix)]
pub(crate) fn session_id_from_ancestor_environ() -> Option<Uuid> {
    let mut pid = proc_ppid(std::process::id())?;
    for _ in 0..64 {
        if pid == 0 {
            break;
        }
        if let Some(id) = session_id_in_proc_environ(pid) {
            return Some(id);
        }
        let next = proc_ppid(pid)?;
        if next == pid {
            break;
        }
        pid = next;
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_ppid(pid: u32) -> Option<u32> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// Parent pid via libproc: no `/proc/<pid>/status` on macOS.
#[cfg(target_os = "macos")]
pub(crate) fn proc_ppid(pid: u32) -> Option<u32> {
    crate::sys::macos::proc_ppid(pid)
}

#[cfg(target_os = "linux")]
fn env_uuid_in_proc_environ(pid: u32, key: &str) -> Option<Uuid> {
    let prefix = format!("{key}=");
    let bytes = fs::read(format!("/proc/{pid}/environ")).ok()?;
    for entry in bytes.split(|b| *b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(val) = s.strip_prefix(&prefix) {
            if let Ok(id) = val.parse() {
                return Some(id);
            }
        }
    }
    None
}

/// Ancestor environment via `KERN_PROCARGS2`: no `/proc/<pid>/environ` on
/// macOS. Same `<key>=` lookup over the NUL-separated block.
#[cfg(target_os = "macos")]
fn env_uuid_in_proc_environ(pid: u32, key: &str) -> Option<Uuid> {
    let block = crate::sys::macos::proc_environ_bytes(pid)?;
    let value = crate::sys::macos::environ_lookup(&block, key)?;
    value.parse().ok()
}

#[cfg(unix)]
pub(crate) fn session_id_in_proc_environ(pid: u32) -> Option<Uuid> {
    env_uuid_in_proc_environ(pid, "APLEXER_SESSION_ID")
}

#[cfg(unix)]
pub(crate) fn worker_session_id_in_proc_environ(pid: u32) -> Option<Uuid> {
    env_uuid_in_proc_environ(pid, "APLEXER_WORKER_SESSION_ID")
}

/// Whether `pid` names a process that can still run code.
///
/// `kill(pid, 0)` alone is NOT that question. It succeeds for a zombie: an
/// exited process whose parent has not yet reaped it still occupies its pid
/// slot and still accepts (and discards) signals. Every liveness decision in
/// aplexer -- `worker_alive`, `workload_leader_alive`, and through them
/// `reap_verdict` and `a prune` -- is really asking "is there anything left
/// that could act", and a zombie's answer is no.
///
/// This matters because aplexer workers are child subreapers
/// (`PR_SET_CHILD_SUBREAPER`), so a session started from inside another
/// aplexer session reparents to that outer worker when its own parent goes
/// away. If the outer worker does not reap it, the dead session's pid stays
/// signalable indefinitely and every probe here reported it alive forever:
/// `a prune` retained records it should have removed, and tests that wait
/// for a pid to die failed with "pid NNNN did not die".
///
/// Uncertainty still fails closed: an unreadable `/proc/<pid>/stat` (a
/// hardened procfs, a racing exit) leaves the answer at the signalable
/// result, so a live process is never mistaken for a dead one.
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    if !is_signalable_pid(pid) {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let signalable = rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    signalable && !process_is_zombie(pid)
}

/// A live descendant the kernel refuses signals for: another user's process
/// (the sudo/setuid exec a workload ran, daemonized, adopted by the
/// subreaper worker when its parent died). It was never containable -- the
/// EPERM proves no signal can ever reach it from this process -- so a
/// session carrying one is closed around it, and this struct is what the
/// report says about what survived.
#[derive(Debug, Clone)]
pub struct ForeignProcess {
    pub pid: u32,
    /// Real uid, where the platform exposes it world-readably
    /// (`/proc/<pid>/status` on Linux).
    pub uid: Option<u32>,
    /// The command line's first argument, truncated for a one-line report.
    pub command: Option<String>,
}

impl ForeignProcess {
    /// Capture what is world-readable about `pid` at this instant. Nothing
    /// here can fail the caller: an unreadable detail stays `None`, and the
    /// pid alone still names the survivor.
    pub fn capture(pid: u32) -> Self {
        let (uid, command) = foreign_process_details(pid);
        Self { pid, uid, command }
    }
}

impl fmt::Display for ForeignProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.uid, &self.command) {
            (Some(uid), Some(command)) => write!(f, "pid {} (uid {}, {})", self.pid, uid, command),
            (Some(uid), None) => write!(f, "pid {} (uid {})", self.pid, uid),
            (None, Some(command)) => write!(f, "pid {} ({})", self.pid, command),
            (None, None) => write!(f, "pid {}", self.pid),
        }
    }
}

/// Longest command prefix a survivor report carries. Enough to recognize
/// `dirmngr --homedir ...`; a report line is not a `ps` dump.
#[cfg(target_os = "linux")]
const FOREIGN_COMMAND_MAX_CHARS: usize = 120;

#[cfg(target_os = "linux")]
fn foreign_process_details(pid: u32) -> (Option<u32>, Option<String>) {
    let uid = fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("Uid:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
        });
    let command = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|bytes| {
            let first = bytes.split(|b| *b == 0).next()?;
            let text = String::from_utf8_lossy(first).into_owned();
            Some(
                text.chars()
                    .take(FOREIGN_COMMAND_MAX_CHARS)
                    .collect::<String>(),
            )
        });
    (uid, command)
}

#[cfg(not(target_os = "linux"))]
fn foreign_process_details(_pid: u32) -> (Option<u32>, Option<String>) {
    (None, None)
}

/// Whether any cause in `error`'s chain is `EPERM`: the teardown verdict
/// that means "this process exists and is not ours to signal", as opposed
/// to a transport or procfs failure worth retrying.
#[cfg(unix)]
pub fn error_chain_is_eperm(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .is_some_and(|cause| cause.raw_os_error() == Some(libc::EPERM))
}

/// Whether an `ESRCH` from `kill(pid, 0)` in this process proves the pid is
/// gone from the machine. It does only from the initial PID namespace: a
/// process confined to a nested one -- a sandboxed helper or a container
/// sharing the state directory -- gets `ESRCH` for *every* host pid at
/// once, and believing that reported 41 live sessions crashed within
/// 750 ms (2026-10-08). Detected from `NSpid` in `/proc/self/status`,
/// which lists the process's id once per enclosing pid namespace: exactly
/// one value at the root, more under confinement. An unreadable status, or
/// one without the line, cannot answer and fails closed: the absence is
/// not proven, so record-level callers (`worker_alive`,
/// `workload_leader_alive`) must stay on the alive side.
#[cfg(target_os = "linux")]
pub fn kill_esrch_proves_absence() -> bool {
    match fs::read_to_string("/proc/self/status") {
        Ok(status) => initial_pid_namespace_from_status(&status),
        Err(_) => false,
    }
}

/// No pid namespaces on macOS: an `ESRCH` names the machine, never a
/// sandbox, so absence is always proven (see the Linux twin for the
/// incident that earned this question).
#[cfg(target_os = "macos")]
pub fn kill_esrch_proves_absence() -> bool {
    true
}

/// The `NSpid` line of a `/proc/<pid>/status` text, without the `/proc`
/// read: exactly one listed id means the initial pid namespace, more than
/// one means confinement, no line means the answer is unknown.
#[cfg(target_os = "linux")]
pub(crate) fn initial_pid_namespace_from_status(status: &str) -> bool {
    match status.lines().find(|line| line.starts_with("NSpid:")) {
        Some(line) => line["NSpid:".len()..].split_whitespace().count() == 1,
        None => false,
    }
}

/// Windows has no pid namespaces: whatever opens or fails to open for a
/// recorded pid, the answer is about the machine, not about the caller's
/// sandbox (see the unix twin for the incident that earned this question).
#[cfg(windows)]
pub fn kill_esrch_proves_absence() -> bool {
    true
}

/// The single-character run state from field 3 of `/proc/<pid>/stat`
/// (`R` running, `S`/`D` sleeping, `T` stopped, `Z` zombie, `X` dead).
#[cfg(target_os = "linux")]
pub fn process_state(pid: u32) -> Result<char> {
    process_state_in(Path::new(crate::agent_kind::DEFAULT_PROC_ROOT), pid)
}

/// Single-character run state via libproc `pbi_status`, in the same
/// `/proc/<pid>/stat` alphabet (`R`/`S`/`T`/`Z`). `None` (gone or
/// unreadable) is an error, matching the Linux "could not tell" contract.
#[cfg(target_os = "macos")]
pub fn process_state(pid: u32) -> Result<char> {
    crate::sys::macos::proc_state_char(pid).ok_or_else(|| anyhow!("no such process: {pid}"))
}

#[cfg(target_os = "linux")]
pub(crate) fn process_state_in(proc_root: &Path, pid: u32) -> Result<char> {
    let (stat_path, after_comm) = proc_stat_after_comm(proc_root, pid)?;
    after_comm
        .split_whitespace()
        .next()
        .and_then(|state| state.chars().next())
        .ok_or_else(|| anyhow!("malformed {}", stat_path.display()))
}

/// `<proc_root>/<pid>/stat` from field 3 (the state) onwards, with the
/// file's path for error messages. The parenthesized comm field may itself
/// contain spaces or `)`, so the fields after it are located from its final
/// close-paren, never by a naive whitespace split of the whole line.
#[cfg(target_os = "linux")]
fn proc_stat_after_comm(proc_root: &Path, pid: u32) -> Result<(PathBuf, String)> {
    let stat_path = proc_root.join(pid.to_string()).join("stat");
    let stat =
        fs::read_to_string(&stat_path).with_context(|| format!("read {}", stat_path.display()))?;
    let after_comm = stat
        .rfind(')')
        .and_then(|end| stat.get(end + 1..))
        .ok_or_else(|| anyhow!("malformed {}", stat_path.display()))?
        .to_owned();
    Ok((stat_path, after_comm))
}

/// Whether `pid` has exited but has not been reaped by its parent.
///
/// The `Z` in `/proc/<pid>/stat` is necessary but not sufficient. A thread
/// group leader that called `pthread_exit` (or bare `exit(2)`) while its
/// sibling threads keep running also reads as `Z`, and that process is very
/// much still executing code -- measured, not assumed: such a leader shows
/// `state=Z` with two entries under `/proc/<pid>/task`. Calling it dead
/// would let a multi-threaded workload be declared contained while its
/// threads ran on. So the thread group must also be down to nothing but the
/// leader's corpse, which is exactly the state `waitpid` will return for.
///
/// Every unreadable answer is reported as "not a zombie": callers use this
/// to subtract the dead from a liveness answer, and an unknown state must
/// never subtract a process that may still be running.
#[cfg(target_os = "linux")]
pub fn process_is_zombie(pid: u32) -> bool {
    process_is_zombie_in(Path::new(crate::agent_kind::DEFAULT_PROC_ROOT), pid)
}

/// Zombie state via libproc `pbi_status`: on macOS the status is per
/// process and a zombie holds no subtree (its children were reparented at
/// exit), so no thread-group second opinion is needed. Unknown reads as
/// "not a zombie", same as on Linux.
#[cfg(target_os = "macos")]
pub fn process_is_zombie(pid: u32) -> bool {
    crate::sys::macos::proc_is_zombie(pid)
}

#[cfg(target_os = "linux")]
pub(crate) fn process_is_zombie_in(proc_root: &Path, pid: u32) -> bool {
    matches!(process_state_in(proc_root, pid), Ok('Z'))
        && thread_group_holds_only_the_leader(proc_root, pid)
}

/// Whether `<proc>/<pid>/task` contains exactly one entry, i.e. no sibling
/// thread of `pid` is left. Any read failure answers `false`, keeping the
/// caller on the "may still be running" side.
#[cfg(target_os = "linux")]
pub(crate) fn thread_group_holds_only_the_leader(proc_root: &Path, pid: u32) -> bool {
    let Ok(tasks) = fs::read_dir(proc_root.join(pid.to_string()).join("task")) else {
        return false;
    };
    let mut seen = 0_usize;
    for task in tasks {
        if task.is_err() {
            return false;
        }
        seen += 1;
        if seen > 1 {
            return false;
        }
    }
    seen == 1
}

/// Linux process start time (field 22 of `/proc/<pid>/stat`), measured in
/// clock ticks since boot. Combined with the pid, this distinguishes a
/// persisted process from a later process that reused its numeric pid.
#[cfg(target_os = "linux")]
pub fn process_start_time_ticks(pid: u32) -> Result<u64> {
    process_start_time_ticks_in(Path::new(crate::agent_kind::DEFAULT_PROC_ROOT), pid)
}

/// macOS process start time via libproc, in microseconds since the epoch.
/// Equality is the only operation callers need (pid-reuse pinning), so the
/// unit differs deliberately from Linux's ticks: records never cross
/// operating systems.
#[cfg(target_os = "macos")]
pub fn process_start_time_ticks(pid: u32) -> Result<u64> {
    crate::sys::macos::proc_start_time_us(pid).ok_or_else(|| anyhow!("no such process: {pid}"))
}

/// `process_start_time_ticks` against an arbitrary `/proc` root, the same
/// split `process_state_in` has, so the field arithmetic can be pinned on a
/// synthetic stat line.
#[cfg(target_os = "linux")]
pub(crate) fn process_start_time_ticks_in(proc_root: &Path, pid: u32) -> Result<u64> {
    let (stat_path, after_comm) = proc_stat_after_comm(proc_root, pid)?;
    after_comm
        .split_whitespace()
        .nth(19) // field 3 is index 0 here; starttime is field 22
        .ok_or_else(|| anyhow!("{} has no process start time", stat_path.display()))?
        .parse()
        .with_context(|| format!("parse process start time from {}", stat_path.display()))
}

/// Machine boot identity for worker-identity pinning: the Linux boot id
/// (`/proc/sys/kernel/random/boot_id`), the macOS boot time
/// (`kern.boottime`), the Windows boot time. A boot that changed proves a
/// recorded pid identity stale, wherever the record was written.
#[cfg(target_os = "linux")]
pub fn linux_boot_id() -> Result<String> {
    // Cached: the boot id cannot change without a reboot, and every
    // `worker_alive` probe (i.e. every `a list` row, twice per row in the old
    // plain rendering) read it from disk. Benchmark PLAN P1.1: `a list` with
    // dozens of sessions did dozens of redundant reads of this one tiny
    // file; cache it process-wide after the first successful read.
    static CACHED_BOOT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(cached) = CACHED_BOOT_ID.get() {
        return Ok(cached.clone());
    }
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .context("read Linux boot identity")?;
    let boot_id = boot_id.trim();
    if boot_id.is_empty() {
        bail!("Linux boot identity is empty");
    }
    let owned = boot_id.to_owned();
    let _ = CACHED_BOOT_ID.set(owned.clone());
    Ok(owned)
}

/// macOS boot identity: `kern.boottime` as microseconds since the epoch,
/// cached process-wide like the Linux boot id. Same role in the worker
/// identity comparison (a boot that changed proves a recorded pid identity
/// stale); only the source differs, since macOS has no
/// `/proc/sys/kernel/random/boot_id`.
#[cfg(target_os = "macos")]
pub fn linux_boot_id() -> Result<String> {
    static CACHED_BOOT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(cached) = CACHED_BOOT_ID.get() {
        return Ok(cached.clone());
    }
    let boot_us = crate::sys::macos::boot_time_us().context("read kern.boottime")?;
    let owned = boot_us.to_string();
    let _ = CACHED_BOOT_ID.set(owned.clone());
    Ok(owned)
}

/// Whether `pid` can name one process to `kill(2)`/`pidfd_open(2)`. Pid 0
/// means "my process group" to `kill`, and anything above `i32::MAX` wraps
/// to a negative `pid_t`, which addresses a whole group (or every process)
/// instead of the persisted pid it came from.
#[cfg(unix)]
fn is_signalable_pid(pid: u32) -> bool {
    pid != 0 && pid <= i32::MAX as u32
}

#[cfg(target_os = "linux")]
pub(crate) fn pidfd_open(pid: u32) -> io::Result<File> {
    if !is_signalable_pid(pid) {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub fn command_exists(command: &[String]) -> bool {
    command
        .first()
        .map(|p| executable_available(p))
        .unwrap_or(false)
}

pub fn worker_executable() -> Result<PathBuf> {
    if let Some(path) = env::var_os("APLEXER_WORKER") {
        return Ok(PathBuf::from(path));
    }
    // One executable is both the user-facing CLI and the worker: re-exec
    // this same binary as `<self> worker --id â€¦`. current_exe resolves
    // symlinks, so reaching it through the `a` alias still lands on the
    // real aplexer binary. When this code runs embedded in another program
    // (the Python bindings), the host executable is not aplexer -- fall
    // back to the sibling `aplexer` next to it, then to PATH.
    let current = env::current_exe()?;
    match current.file_name().and_then(|name| name.to_str()) {
        Some("aplexer") | Some("a") => return Ok(current),
        // Exact names published by release.yml. A downloaded CLI must not
        // silently delegate to an older sibling/PATH worker. Keep embedded
        // Python and other host executables on the fallback path below.
        #[cfg(target_os = "linux")]
        Some("aplexer-linux-amd64" | "aplexer-linux-arm64" | "a-linux-amd64" | "a-linux-arm64") => {
            return Ok(current);
        }
        #[cfg(windows)]
        Some(
            "aplexer.exe"
            | "a.exe"
            | "aplexer-windows-amd64.exe"
            | "aplexer-windows-arm64.exe"
            | "a-windows-amd64.exe"
            | "a-windows-arm64.exe",
        ) => return Ok(current),
        _ => {}
    }
    if let Some(parent) = current.parent() {
        let sibling = parent.join(if cfg!(windows) {
            "aplexer.exe"
        } else {
            "aplexer"
        });
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    Ok(PathBuf::from("aplexer"))
}

#[cfg(unix)]
pub fn set_cloexec(fd: RawFd, enabled: bool) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let next = if enabled {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, next) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(unix)]
pub fn open_pty(rows: u16, cols: u16) -> Result<(File, File)> {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master < 0 {
        return Err(io::Error::last_os_error()).context("posix_openpt");
    }
    let cleanup_master = || unsafe {
        libc::close(master);
    };
    if unsafe { libc::grantpt(master) } != 0 {
        let e = io::Error::last_os_error();
        cleanup_master();
        return Err(e).context("grantpt");
    }
    if unsafe { libc::unlockpt(master) } != 0 {
        let e = io::Error::last_os_error();
        cleanup_master();
        return Err(e).context("unlockpt");
    }
    // `libc::c_char` is unsigned on some Linux architectures (including
    // aarch64), so keep the buffer's element type aligned with libc rather
    // than assuming x86_64's signed `char`.
    #[cfg(target_os = "linux")]
    let name: Vec<libc::c_char> = {
        let mut name = vec![0 as libc::c_char; 256];
        if unsafe { libc::ptsname_r(master, name.as_mut_ptr(), name.len()) } != 0 {
            let e = io::Error::last_os_error();
            cleanup_master();
            return Err(e).context("ptsname_r");
        }
        name
    };
    // macOS has no `ptsname_r`: `ptsname` returns a static buffer, so copy
    // the path out before any other libc call can disturb it.
    #[cfg(target_os = "macos")]
    let name: std::ffi::CString = {
        let raw = unsafe { libc::ptsname(master) };
        if raw.is_null() {
            let e = io::Error::last_os_error();
            cleanup_master();
            return Err(e).context("ptsname");
        }
        unsafe { std::ffi::CStr::from_ptr(raw) }.to_owned()
    };
    let slave = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave < 0 {
        let e = io::Error::last_os_error();
        cleanup_master();
        return Err(e).context("open PTY slave");
    }
    // The initial size is best-effort; the worker applies the attaching
    // client's real size with `set_winsize` as soon as it knows it.
    let _ = set_winsize(master, rows, cols);
    Ok(unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) })
}

#[cfg(unix)]
pub fn set_winsize(fd: RawFd, rows: u16, cols: u16) -> Result<()> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) } < 0 {
        return Err(io::Error::last_os_error()).context("TIOCSWINSZ");
    }
    Ok(())
}

/// The name (from `/proc/<pgid>/comm`) of whatever is currently in the
/// foreground of the pty referred to by `fd` -- the same mechanism tmux
/// uses for `pane_current_command`: `tcgetpgrp(fd)` to get the foreground
/// process group of the pty (this updates automatically as the shell
/// forks/foregrounds jobs, standard POSIX job control -- no polling of the
/// workload itself needed), then read that pgid's name straight out of
/// procfs. `comm` is used over parsing `/proc/<pid>/stat`'s second field
/// because it's already a single line stripped of parens and args.
///
/// `fd` need not be `fd`'s own controlling terminal -- this is exactly how
/// tmux's server (which is not part of the pane's session) queries a pty
/// it merely holds the master side of. Best-effort throughout: any failure
/// (no foreground group yet, the process exited between the two syscalls,
/// procfs unmounted) yields `None` rather than an error, since this is a
/// cosmetic status-bar signal, never something worth failing a request or
/// blocking a hot loop over.
#[cfg(target_os = "linux")]
pub fn foreground_command(fd: RawFd) -> Option<String> {
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    if pgid <= 0 {
        return None;
    }
    let comm = fs::read_to_string(format!("/proc/{pgid}/comm")).ok()?;
    let trimmed = comm.trim_end_matches('\n');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Foreground process-group name via libproc: `tcgetpgrp(fd)` for the
/// group, then `proc_name` for the leader's short name. Same best-effort
/// contract as the Linux `/proc/<pgid>/comm` read.
#[cfg(target_os = "macos")]
pub fn foreground_command(fd: RawFd) -> Option<String> {
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    if pgid <= 0 {
        return None;
    }
    crate::sys::macos::proc_name_of(pgid as u32)
}

#[cfg(target_os = "linux")]
pub fn peer_uid(fd: RawFd) -> Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut _,
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("SO_PEERCRED");
    }
    Ok(cred.uid)
}

/// Peer credentials via `LOCAL_PEERCRED`: macOS has no `SO_PEERCRED`/`ucred`.
/// `SOL_LOCAL` + `LOCAL_PEERCRED` fills an `xucred` whose `cr_uid` is the
/// connecting process's uid (no pid is exposed; the control socket's
/// file-permission check in `trusted_socket_identity` stays the primary
/// gate, same as on Linux).
#[cfg(target_os = "macos")]
pub fn peer_uid(fd: RawFd) -> Result<u32> {
    let mut cred: libc::xucred = unsafe { std::mem::zeroed() };
    cred.cr_version = libc::XUCRED_VERSION;
    let mut len = std::mem::size_of::<libc::xucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERCRED,
            (&mut cred as *mut libc::xucred).cast::<libc::c_void>(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("LOCAL_PEERCRED");
    }
    Ok(cred.cr_uid)
}

pub fn shell_quote(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_./:-".contains(&b))
    {
        value.to_owned()
    } else if cfg!(windows) {
        // PowerShell single-quote rule: only `'` needs doubling.
        format!("'{}'", value.replace('\'', "''"))
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(unix)]
pub fn c_string(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).context("path contains NUL")
}

#[cfg(unix)]
pub fn executable_available(program: &str) -> bool {
    fn is_executable_file(path: &Path) -> bool {
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
    }

    let candidate = Path::new(program);
    if candidate.components().count() > 1 {
        return is_executable_file(candidate);
    }
    env::var_os("PATH")
        .map(|path| env::split_paths(&path).any(|dir| is_executable_file(&dir.join(program))))
        .unwrap_or(false)
}

/// Windows counterparts of the Linux-only probes above. PTY work lives in
/// `crate::sys::windows::pty` (`PtyMaster`, `spawn_workload`); there is no fd
/// based `open_pty`/`set_winsize`/`foreground_command` on Windows.
#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub use crate::sys::windows::pty::{
        spawn_detached_worker, spawn_workload as spawn_conpty_workload, PtyMaster, WorkerChild,
        Workload,
    };

    /// No SIGCHLD on Windows: nothing to normalize or validate.
    pub fn normalize_sigchld_for_child_management() -> Result<()> {
        Ok(())
    }

    /// No SIGCHLD on Windows: nothing to normalize or validate.
    pub fn ensure_sigchld_compatible_for_child_management() -> Result<()> {
        Ok(())
    }

    /// Whether `pid` names a process that has not exited. Fails closed: when
    /// the process cannot be opened for a reason other than "no such pid"
    /// (access denied) it is reported alive.
    pub fn process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // ERROR_INVALID_PARAMETER (87): no such process.
                return io::Error::last_os_error().raw_os_error() != Some(87);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            !ok || code == STILL_ACTIVE as u32
        }
    }

    /// No zombies on Windows: an exited process is simply not alive.
    pub fn process_is_zombie(_pid: u32) -> bool {
        false
    }

    /// Process identity token: the creation FILETIME (100 ns ticks since 1601)
    /// from `GetProcessTimes`. With the pid it distinguishes pid reuse.
    pub fn process_start_time_ticks(pid: u32) -> Result<u64> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
            let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
            let err = io::Error::last_os_error();
            CloseHandle(h);
            if !ok {
                return Err(err.into());
            }
            Ok(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
        }
    }

    /// Ancestors that cannot be inspected (32-bit, elevated, other user,
    /// already exited) are skipped, not fatal: the walk continues upward.
    pub(crate) fn session_id_from_ancestor_environ() -> Option<Uuid> {
        session_id_from_ancestors_of(std::process::id())
    }

    pub(crate) fn session_id_from_ancestors_of(pid: u32) -> Option<Uuid> {
        use crate::sys::windows::procinfo;
        procinfo::ancestors(pid, 64).into_iter().find_map(|pid| {
            procinfo::environ_var(pid, "APLEXER_SESSION_ID")
                .and_then(|v| parse_session_id_env(Some(v.into())))
        })
    }

    /// Boot identity: system boot time (FILETIME) rendered as a string,
    /// from `NtQuerySystemInformation(SystemTimeOfDayInformation)`. Cached.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn linux_boot_id() -> Result<String> {
        #[repr(C)]
        struct TimeOfDay {
            boot_time: i64,
            current_time: i64,
            _rest: [u8; 32],
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
        }
        static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        if let Some(c) = CACHED.get() {
            return Ok(c.clone());
        }
        let mut info = TimeOfDay {
            boot_time: 0,
            current_time: 0,
            _rest: [0; 32],
        };
        let mut ret = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                3, // SystemTimeOfDayInformation
                &mut info as *mut _ as *mut u8,
                std::mem::size_of::<TimeOfDay>() as u32,
                &mut ret,
            )
        };
        if status < 0 || info.boot_time == 0 {
            bail!(
                "query Windows boot time failed (NTSTATUS 0x{:08x})",
                status as u32
            );
        }
        let id = format!("boot-{}", info.boot_time);
        let _ = CACHED.set(id.clone());
        Ok(id)
    }

    /// Whether `program` (bare name via PATH x PATHEXT, or explicit path)
    /// resolves to an existing file.
    pub fn executable_available(program: &str) -> bool {
        crate::sys::windows::pty::find_executable(program).is_some()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn self_is_alive_with_stable_identity() {
            let pid = std::process::id();
            assert!(process_alive(pid));
            assert!(!process_is_zombie(pid));
            assert_eq!(
                process_start_time_ticks(pid).unwrap(),
                process_start_time_ticks(pid).unwrap()
            );
            assert!(!linux_boot_id().unwrap().is_empty());
        }

        /// A grandchild whose own and parent environments were cleared still
        /// finds the session through the outermost ancestor's PEB environment.
        #[test]
        fn nested_session_found_through_cleared_ancestors() {
            use crate::sys::windows::procinfo;
            let id = Uuid::new_v4();
            let mut outer = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "cmd",
                    "/c",
                    "set APLEXER_SESSION_ID=& ping -n 12 127.0.0.1 >nul",
                ])
                .env("APLEXER_SESSION_ID", id.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut found = None;
            let mut leaf = None;
            for _ in 0..80 {
                let mut tree = vec![outer.id()];
                let mut i = 0;
                while i < tree.len() {
                    let kids = procinfo::children(tree[i]);
                    tree.extend(kids);
                    i += 1;
                }
                leaf = tree
                    .iter()
                    .copied()
                    .find(|p| procinfo::image_name(*p).as_deref() == Some("ping"));
                if let Some(leaf) = leaf {
                    // The leaf itself must NOT carry the variable (cleared).
                    assert!(procinfo::environ_var(leaf, "APLEXER_SESSION_ID").is_none());
                    found = session_id_from_ancestors_of(leaf);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = outer.kill();
            let _ = outer.wait();
            assert!(leaf.is_some(), "ping never appeared");
            assert_eq!(found, Some(id));
        }

        #[test]
        fn cmd_resolves() {
            assert!(executable_available("cmd"));
            assert!(!executable_available("definitely-not-a-program-xyz"));
        }
    }
}
