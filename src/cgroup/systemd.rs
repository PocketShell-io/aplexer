//! The systemd side of containment: trusted helper resolution, the opt-in
//! system-manager scope escape, transient scope commands, and bounded
//! `systemctl` queries for a scope's cgroup path.

use anyhow::{anyhow, bail, Context, Result};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::{validate_recorded_cgroup, CGROUP_V2_ROOT, TRUSTED_HELPER_DIRS};
use crate::CgroupIdentity;

pub(crate) fn validate_trusted_helper(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("helper path is not absolute: {}", path.display());
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("resolve helper executable {}", path.display()))?;
    let metadata = fs::metadata(&canonical)
        .with_context(|| format!("inspect helper executable {}", canonical.display()))?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o111 == 0
        || metadata.mode() & 0o022 != 0
    {
        bail!(
            "untrusted helper executable {} (must be root-owned, executable, and not group/world writable)",
            canonical.display()
        );
    }
    let mut parent = canonical.parent();
    while let Some(directory) = parent {
        let metadata = fs::metadata(directory)
            .with_context(|| format!("inspect helper directory {}", directory.display()))?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            bail!(
                "untrusted helper directory {} (must be root-owned and not group/world writable)",
                directory.display()
            );
        }
        parent = directory.parent();
    }
    Ok(canonical)
}

pub(crate) fn trusted_system_helper(name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') {
        bail!("invalid system helper name {name:?}");
    }
    let mut failures = Vec::new();
    for directory in TRUSTED_HELPER_DIRS {
        let candidate = Path::new(directory).join(name);
        match validate_trusted_helper(&candidate) {
            Ok(path) => return Ok(path),
            Err(error) => failures.push(format!("{}: {error:#}", candidate.display())),
        }
    }
    bail!(
        "no trusted absolute {name} helper was found; {}",
        failures.join("; ")
    )
}

/// `systemd-run <bus> --scope --collect [--quiet] --unit=<unit>` from the
/// trusted helper, ready for unit properties and the `-- argv` tail.
pub(super) fn systemd_run_scope(
    systemd_run: PathBuf,
    bus_flag: &str,
    unit: &str,
    quiet: bool,
) -> Command {
    let mut command = Command::new(systemd_run);
    command.arg(bus_flag).arg("--scope").arg("--collect");
    if quiet {
        command.arg("--quiet");
    }
    command.arg(format!("--unit={unit}"));
    command
}

/// End-to-end probe of the system-manager scope backend behind the
/// `APLEXER_LAUNCH_SYSTEM_SCOPE=system` escape (issue #1): resolves the same
/// trusted helpers the real launch path resolves, then creates and collects
/// one trivial transient scope (`-- true`) on the system manager. This is
/// the only way to know the backend actually works -- as a regular user it
/// usually does not (`org.freedesktop.systemd1.manage-units` needs root or
/// a polkit authorization), and guessing would turn the opt-in escape into
/// a broken start. Probing creates no lasting state: the scope runs `true`,
/// exits, and `--collect` garbage-collects it. Never called unless the env
/// opt-in is set.
pub fn probe_system_scope_backend() -> Result<()> {
    probe_scope_backend("--system")
}

pub(crate) fn probe_user_scope_backend() -> Result<()> {
    probe_scope_backend("--user")
}

fn probe_scope_backend(bus_flag: &str) -> Result<()> {
    let systemd_run = trusted_system_helper("systemd-run")?;
    let true_binary = trusted_system_helper("true")?;
    let unit = format!("aplexer-escape-probe-{}", Uuid::new_v4().simple());
    let mut command = systemd_run_scope(systemd_run, bus_flag, &unit, true);
    command
        .arg("--")
        .arg(&true_binary)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut probe = command.spawn().with_context(|| {
        format!(
            "spawn {bus_flag} scope probe from {}",
            true_binary.display()
        )
    })?;
    // Same discipline as every other helper child: register the pid so the
    // worker's descendant reaper cannot consume its status, and always reap
    // it here before dropping.
    let probe_pid = probe.id();
    crate::worker::own_child_pid(probe_pid);
    let probe_result = (|| -> Result<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match probe.try_wait()? {
                Some(status) => return Ok(status),
                None if Instant::now() >= deadline => {
                    let _ = probe.kill();
                    let _ = probe.wait();
                    bail!("systemd-run {bus_flag} --scope probe timed out after 10s");
                }
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    })();
    crate::worker::disown_child_pid(probe_pid);
    let status = probe_result?;
    if !status.success() {
        bail!(
            "systemd-run {bus_flag} --scope probe exited with {status}; creating manager \
             scopes failed"
        );
    }
    Ok(())
}

/// Decide, once per launch, whether the opt-in escape backend is usable.
/// `Ok(true)`/`Ok(false)` mean "system scope"/"user manager fallback" for
/// the caller's placement decision; the error is the probe failure, for the
/// caller to report honestly instead of silently pretending the escape
/// happened (issue #1: warn or fail clearly).
pub fn system_scope_escape_decision() -> Result<bool> {
    if !crate::placement::system_scope_requested() {
        return Ok(false);
    }
    probe_system_scope_backend().map(|()| true)
}

/// Best-effort wall-clock start of one per-user systemd manager, in
/// milliseconds since the Unix epoch. `None` on any failure: no systemd,
/// no such user, an unreadable bus, a wedged manager, or an unparseable
/// answer. Reads `ActiveEnterTimestampMonotonic` (microseconds since boot,
/// trivially parseable, no locale-dependent date format) off the *system*
/// bus -- `show` is a read-only property fetch, no privileges needed -- and
/// adds the kernel boot time from `/proc/stat`'s `btime`.
///
/// Used by the crash warning's teardown attribution: when a dead worker's
/// recorded cgroup sits beneath `user@<uid>.service` and that manager
/// started *after* the session, the worker did not crash on its own --
/// systemd tore the whole domain down together (Hub intake 8c03677f: 94
/// sessions SIGKILLed in one user-slice teardown, one more in a service
/// stop timeout). A `0`/missing timestamp means the unit never ran, and a
/// timestamp impossibly in the future means the clocks disagree: both read
/// as `None`, and the warning falls back to the generic diagnosis rather
/// than attributing on bad data.
pub fn user_manager_started_ms(uid: u32) -> Option<u64> {
    let monotonic_us = manager_active_enter_monotonic_us(uid)?;
    monotonic_us_to_epoch_ms(monotonic_us)
}

/// Resolve the most recent stop or start timestamp (in ms since epoch) of a
/// systemd unit (`.service` or `.scope`) from `ActiveEnterTimestampMonotonic`
/// and `InactiveEnterTimestampMonotonic`. Used to attribute a dead worker
/// whose cgroup sat inside a service/scope unit that stopped or restarted
/// after the session started. Returns `None` when the unit is unknown, has
/// never entered active/inactive, belongs to another user's manager, or
/// `systemctl` fails/times out.
pub fn systemd_unit_teardown_ms(scope: &crate::placement::SystemdUnitScope) -> Option<u64> {
    let text = match scope {
        crate::placement::SystemdUnitScope::User { uid, unit } => {
            // `systemctl --user` talks to the calling user's manager only.
            if *uid != unsafe { libc::geteuid() } {
                return None;
            }
            run_systemctl_show(&[
                "--user",
                "show",
                unit,
                "--property=ActiveEnterTimestampMonotonic,InactiveEnterTimestampMonotonic",
            ])?
        }
        crate::placement::SystemdUnitScope::System { unit } => run_systemctl_show(&[
            "show",
            unit,
            "--property=ActiveEnterTimestampMonotonic,InactiveEnterTimestampMonotonic",
        ])?,
    };
    let max_us = text
        .lines()
        .filter_map(|line| {
            let (_, value) = line.trim().split_once('=')?;
            value.trim().parse::<u64>().ok()
        })
        .max()?;
    monotonic_us_to_epoch_ms(max_us)
}

/// One kernel OOM kill the systemd journal recorded: when it happened and
/// which unit owned the victim. `unit` is `None` for the manager-wide
/// summary lines (`-.slice:`, `app.slice:`) that name a slice rather than
/// the victim's own unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalOomKill {
    pub at_ms: u64,
    pub unit: Option<String>,
}

/// The most recent epoch-ms at which the systemd journal recorded a kernel
/// OOM kill inside `scope`'s unit at or after `since_ms` (session start:
/// the worker cannot have been killed before it existed). Used by the
/// crash warning's kill-source attribution: a worker that died with no
/// exit while its own unit carries an OOM-killer line was OOM-killed, even
/// though nobody was left to write `exit.oom_killed`. `None` when the unit
/// has no such line, the journal is unreadable, the manager belongs to
/// another user, or the query exceeds its deadline -- a missed attribution
/// falls back to the generic diagnosis, never fails a sweep.
pub fn systemd_unit_oom_kill_ms(
    scope: &crate::placement::SystemdUnitScope,
    since_ms: u64,
) -> Option<u64> {
    let unit = scope.unit_name().to_string();
    let bus = match scope {
        // `journalctl --user` talks to the calling user's journal only.
        crate::placement::SystemdUnitScope::User { uid, .. } => {
            if *uid != unsafe { libc::geteuid() } {
                return None;
            }
            "--user"
        }
        crate::placement::SystemdUnitScope::System { .. } => "--system",
    };
    systemd_journal_oom_kills(bus, Some(&unit), since_ms, crate::now_ms())
        .last()
        .map(|kill| kill.at_ms)
}

/// OOM-killer kill lines from the per-user manager `user@<uid>.service`'s
/// journal between `since_ms` and `until_ms`, oldest first. Pressure
/// evidence for the kill-source attribution: a dead worker with no exit
/// whose own unit names no OOM kill may still have been a victim of a
/// manager-wide memory storm (kernel OOM kills cross unit boundaries).
/// `uid` must be the calling user's; other managers are unreadable. Empty
/// on any failure, like every attribution lookup.
pub fn user_manager_oom_kills(uid: u32, since_ms: u64, until_ms: u64) -> Vec<JournalOomKill> {
    if uid != unsafe { libc::geteuid() } {
        return Vec::new();
    }
    systemd_journal_oom_kills("--user", None, since_ms, until_ms)
}

/// Query the trusted `journalctl` for lines whose message says a process
/// was killed by the OOM killer, optionally narrowed to one unit
/// (`-u`), parsed from `--output=short-unix` (epoch seconds first token,
/// no locale-dependent dates). Mirrors [`run_systemctl_show`]'s helper
/// discipline: never while the descendant reaper is armed (the SIGCHLD
/// race), registered and reaped off the caller's critical path, hard
/// deadline so a wedged journal client cannot stall a listing sweep.
fn systemd_journal_oom_kills(
    bus_flag: &str,
    unit: Option<&str>,
    since_ms: u64,
    until_ms: u64,
) -> Vec<JournalOomKill> {
    let mut args: Vec<String> = vec![
        bus_flag.to_string(),
        "--quiet".to_string(),
        "--no-pager".to_string(),
        "--output=short-unix".to_string(),
        "--grep=killed by the OOM killer".to_string(),
        format!("--since=@{}", since_ms / 1_000),
        format!("--until=@{}", until_ms / 1_000),
    ];
    if let Some(unit) = unit {
        args.push("--unit".to_string());
        args.push(unit.to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some(text) = run_journalctl(&arg_refs) else {
        return Vec::new();
    };
    systemd_journal_oom_kill_lines(&text)
}

/// Parse `--output=short-unix` journal text into the OOM kills it records.
/// Split out for tests: the shape is `<epoch>.<usec> <host> <ident>[<pid>]:
/// <message>`, the kill lines say `killed by the OOM killer`, and the
/// victim's unit (when systemd could name one) opens the message as
/// `<unit>: A process of this unit has been killed by the OOM killer.`.
pub fn systemd_journal_oom_kill_lines(text: &str) -> Vec<JournalOomKill> {
    let mut kills = Vec::new();
    for line in text.lines() {
        let message = match line.split_once("]: ") {
            Some((_, message)) => message,
            None => continue,
        };
        if !message.contains("killed by the OOM killer") {
            continue;
        }
        let Some(ts_text) = line.split_whitespace().next() else {
            continue;
        };
        let Ok(secs) = ts_text.parse::<f64>() else {
            continue;
        };
        if !secs.is_finite() || secs <= 0.0 {
            continue;
        }
        let unit = message
            .split_once(": ")
            .map(|(unit, _)| unit.to_string())
            .filter(|unit| {
                unit.ends_with(".scope") || unit.ends_with(".service") || unit.ends_with(".slice")
            });
        kills.push(JournalOomKill {
            at_ms: (secs * 1_000.0) as u64,
            unit,
        });
    }
    kills
}

/// Run the trusted `journalctl` with a tight deadline, same discipline as
/// [`run_systemctl_show`]. `None` on any failure or deadline miss.
fn run_journalctl(args: &[&str]) -> Option<String> {
    run_trusted_helper_stdout("journalctl", args)
}

/// Run a trusted system helper (`journalctl`, `systemctl`) with a tight 2s
/// deadline, draining stdout on a background thread so a large response cannot
/// deadlock on a full pipe buffer before `try_wait` observes exit.
fn run_trusted_helper_stdout(helper: &str, args: &[&str]) -> Option<String> {
    if crate::worker::reaper_is_armed() {
        return None;
    }
    let bin = trusted_system_helper(helper).ok()?;
    let mut child = Command::new(&bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    crate::worker::own_child_pid(pid);
    let stdout_handle = child.stdout.take().map(|mut stdout| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        })
    });
    let exited_ok = (|| -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(_) => return false,
            }
        }
    })();
    crate::worker::disown_child_pid(pid);
    let bytes = stdout_handle.and_then(|handle| handle.join().ok());
    if !exited_ok {
        return None;
    }
    String::from_utf8(bytes?).ok()
}

fn monotonic_us_to_epoch_ms(monotonic_us: u64) -> Option<u64> {
    if monotonic_us == 0 {
        return None;
    }
    let boot_ms = boot_time_ms()?;
    let epoch_ms = boot_ms.saturating_add(monotonic_us / 1_000);
    // Refuse impossible data: a timestamp that supposedly occurred in the
    // future is a clock disagreement, not evidence of a teardown.
    if epoch_ms > crate::now_ms().saturating_add(60_000) {
        return None;
    }
    Some(epoch_ms)
}

/// Run the trusted `systemctl show` for one user manager with a tight
/// deadline, mirroring the descendant-reaper discipline of
/// [`probe_system_scope_backend`]: the caller's `SIGCHLD` handling must
/// never eat this child's status, and a wedged bus must never stall a
/// listing sweep (this runs inside `sweep_warnings`).
fn manager_active_enter_monotonic_us(uid: u32) -> Option<u64> {
    let unit = format!("user@{uid}.service");
    let text = run_systemctl_show(&["show", &unit, "--property=ActiveEnterTimestampMonotonic"])?;
    let (_, value) = text.trim().split_once('=')?;
    value.trim().parse::<u64>().ok()
}

fn run_systemctl_show(args: &[&str]) -> Option<String> {
    run_trusted_helper_stdout("systemctl", args)
}

/// Kernel boot time from `/proc/stat`'s `btime`, in milliseconds since the
/// Unix epoch. `None` when the file is unreadable or has no `btime` line.
fn boot_time_ms() -> Option<u64> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    for line in stat.lines() {
        if let Some(secs) = line.strip_prefix("btime ") {
            let secs = secs.trim().parse::<u64>().ok()?;
            return Some(secs.saturating_mul(1_000));
        }
    }
    None
}

/// Rewrite `worker` (already carrying the worker program and its initial
/// argv from `worker_command`) so spawning it creates the worker inside a
/// system-manager scope (`systemd-run --system --scope --collect
/// --unit=aplexer-worker-<id>`) instead of bare `setsid()` in the ambient
/// cgroup (issue #1). Everything configured on the command afterwards --
/// per-session env, `--rows/--cols` -- lands on the systemd-run wrapper and
/// is passed through to the worker child: systemd-run shares its own
/// environment with the scope's process, and argv after `--` is the
/// worker's argv verbatim.
///
/// The `pre_exec` closure the caller installs afterwards (setsid + signal
/// blocking) then applies to systemd-run itself; the worker inherits the
/// blocked-signal baseline it unblocks at startup and needs no session of
/// its own (the workload's spawn does its own `setsid` + `TIOCSCTTY`).
/// The wrapper stays the worker's parent for the worker's whole life --
/// one extra small process per escaped session -- and `--collect` removes
/// the scope as soon as the worker exits.
///
/// `Ok(())` means the command now spawns into the escape scope; the error
/// is the reason the escape was not applied, for the caller to surface.
/// The caller falls back to the plain (setsid-only, ambient-cgroup) spawn
/// in that case: the issue asks for honest degradation with a warning,
/// never for a broken start.
pub(crate) fn wrap_worker_in_system_scope(id: Uuid, worker: &mut Command) -> Result<()> {
    wrap_worker_in_scope(id, "--system", worker)
}

pub(crate) fn wrap_worker_in_user_scope(id: Uuid, worker: &mut Command) -> Result<()> {
    wrap_worker_in_scope(id, "--user", worker)
}

fn wrap_worker_in_scope(id: Uuid, bus_flag: &str, worker: &mut Command) -> Result<()> {
    let systemd_run = trusted_system_helper("systemd-run")?;
    let program = worker.get_program().to_os_string();
    let worker_args: Vec<OsString> = worker.get_args().map(|arg| arg.to_os_string()).collect();
    let mut command =
        systemd_run_scope(systemd_run, bus_flag, &format!("aplexer-worker-{id}"), true);
    command.arg("--").arg(&program).args(&worker_args);
    *worker = command;
    Ok(())
}

pub(crate) fn control_group_locator(id: Uuid, value: &str) -> Result<PathBuf> {
    let value = value.trim();
    let reported = Path::new(value);
    if value.is_empty() || value == "/" || !reported.is_absolute() {
        bail!("systemd returned invalid ControlGroup value {value:?}");
    }
    let mut relative = PathBuf::new();
    for component in reported.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => relative.push(value),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                bail!("systemd ControlGroup escapes cgroup root: {value:?}")
            }
        }
    }
    let expected = format!("aplexer-workload-{id}.scope");
    if relative.file_name() != Some(OsStr::new(&expected)) {
        bail!("systemd ControlGroup does not belong to session {id}: {value:?}");
    }
    Ok(Path::new(CGROUP_V2_ROOT).join(relative))
}

pub(crate) fn wait_for_scope_cgroup(
    id: Uuid,
    unit: &str,
    identity: &CgroupIdentity,
    systemctl: &Path,
    bus_flag: &str,
    timeout: Duration,
    supervisor: Option<&mut std::process::Child>,
) -> Result<PathBuf> {
    wait_for_scope_cgroup_with(id, unit, systemctl, bus_flag, timeout, supervisor, |path| {
        validate_recorded_cgroup(id, path, Some(identity))
    })
}

/// How long a capped start waits for the user manager to publish the new
/// scope's ControlGroup (Hub intake d8c8082e): 5s was too tight under burst
/// starts -- the manager can take longer to process StartTransientUnit while
/// concurrent `a start`s pile on, and every miss failed the whole start
/// closed. 30s still fits comfortably inside the 120s startup timeout.
pub(crate) const SCOPE_APPEAR_TIMEOUT: Duration = Duration::from_secs(30);
/// One `systemctl show` may wedge past any bound while the manager is busy;
/// cap each query at 5s and retry with the remaining budget instead of
/// failing the start on a single stuck helper.
pub(crate) const SCOPE_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Scope polls back off instead of hammering the manager every 20ms (up to
/// ~250 `systemctl` spawns per start under the old loop -- self-inflicted
/// load in exactly the burst that is already slow).
pub(crate) const SCOPE_POLL_INITIAL: Duration = Duration::from_millis(50);
pub(crate) const SCOPE_POLL_MAX: Duration = Duration::from_secs(1);
/// Teardown gets the same patience as appearance: a scope that was slow to
/// publish is slow to query back, and giving up after one 5s query leaves a
/// possibly-live scope behind with no locator to kill it by.
pub(crate) const SCOPE_TEARDOWN_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn wait_for_scope_cgroup_with(
    id: Uuid,
    unit: &str,
    systemctl: &Path,
    bus_flag: &str,
    timeout: Duration,
    supervisor: Option<&mut std::process::Child>,
    validate: impl FnMut(&Path) -> Result<Option<PathBuf>>,
) -> Result<PathBuf> {
    wait_for_scope_cgroup_with_budget(
        id,
        unit,
        systemctl,
        bus_flag,
        timeout,
        SCOPE_QUERY_TIMEOUT,
        supervisor,
        validate,
    )
}

/// [`wait_for_scope_cgroup_with`] with an explicit per-query cap, so tests
/// can prove the retry without waiting out the production 5s helper bound.
/// A wedged or failed `systemctl show` never fails the wait on its own: it
/// costs at most one `query_timeout` and the remaining overall budget buys
/// the next poll. Only hostile evidence (a malformed, escaping, or
/// wrong-session ControlGroup, or a failed validation) fails fast -- that
/// must stay fail-closed, never retried. A dead wrapper also fails fast
/// with its own exit: nothing else can publish the scope (Hub triage
/// b4d47037).
#[allow(clippy::too_many_arguments)] // one identity + two budgets + liveness + verdict per poll
pub(crate) fn wait_for_scope_cgroup_with_budget(
    id: Uuid,
    unit: &str,
    systemctl: &Path,
    bus_flag: &str,
    overall_timeout: Duration,
    query_timeout: Duration,
    mut supervisor: Option<&mut std::process::Child>,
    mut validate: impl FnMut(&Path) -> Result<Option<PathBuf>>,
) -> Result<PathBuf> {
    let deadline = Instant::now() + overall_timeout;
    let mut poll = SCOPE_POLL_INITIAL;
    loop {
        // The wrapper is the only thing that can bring the scope into
        // being. When it is already gone, no amount of further polling will
        // publish a ControlGroup: fail fast with the wrapper's own exit
        // instead of burning the whole budget and misreporting a timeout.
        if let Some(child) = supervisor.as_deref_mut() {
            match child.try_wait() {
                Ok(Some(status)) => bail!(
                    "systemd-run scope wrapper exited with {status} before scope {unit}.scope appeared; the scope was never created"
                ),
                Ok(None) => {}
                // A transient inspect error must not fail the wait; the
                // next poll re-checks.
                Err(_) => {}
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for systemd scope {unit}.scope to appear");
        }
        let query_deadline = (Instant::now() + query_timeout).min(deadline);
        let mut command = Command::new(systemctl);
        command.args([
            bus_flag,
            "show",
            &format!("{unit}.scope"),
            "-p",
            "ControlGroup",
            "--value",
        ]);
        match command_output_until(&mut command, query_deadline, "query systemd scope") {
            Ok(output) => {
                if output.status.success() {
                    let value = std::str::from_utf8(&output.stdout)
                        .context("decode systemd ControlGroup output")?;
                    // systemd may publish the unit before assigning its ControlGroup.
                    // Empty and root are transient "not assigned yet" values; every
                    // other malformed, escaping, or wrong-session value is hostile
                    // evidence and must fail closed rather than being retried.
                    if !matches!(value.trim(), "" | "/") {
                        let path = control_group_locator(id, value)?;
                        if let Some(path) = validate(&path)? {
                            return Ok(path);
                        }
                    }
                }
                // A failed or not-yet-assigned query is transient under a
                // busy manager: poll again inside the overall budget.
            }
            Err(_) => {
                // A wedged or failed helper costs one query cap, never the
                // start: the loop-top deadline check either retries or bails.
            }
        }
        thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
        poll = (poll * 2).min(SCOPE_POLL_MAX);
    }
}

/// Reap a startup helper off the caller's critical path. The pid stays
/// registered as worker-owned (see `worker::OWNED_CHILD_PIDS`) until this
/// thread's `wait` returns, so the worker's descendant reaper cannot take
/// the status out from under it and cannot be handed a recycled pid early.
pub(crate) fn reap_helper_child_async(mut child: std::process::Child) {
    let pid = child.id();
    thread::spawn(move || {
        let _ = child.wait();
        crate::worker::disown_child_pid(pid);
    });
}

/// Give up on a helper: kill it, reap it off the critical path (see
/// `reap_helper_child_async`), and hand back `error`.
fn abandon_helper<T>(mut child: std::process::Child, error: anyhow::Error) -> Result<T> {
    let _ = child.kill();
    reap_helper_child_async(child);
    Err(error)
}

/// Move everything currently readable from a nonblocking `reader` into
/// `buffer`: `Ok(true)` at EOF, `Ok(false)` once a read would block, and an
/// error if the total ever exceeds `limit` bytes.
fn drain_nonblocking(reader: &mut impl Read, buffer: &mut Vec<u8>, limit: usize) -> Result<bool> {
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(true),
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.len() > limit {
                    bail!("output exceeds {} KiB", limit / 1024);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Run a small setup query without allowing a wedged helper to defeat the
/// caller's wall-clock timeout. Stdout is intentionally bounded: systemctl's
/// ControlGroup value is one short path, and anything larger is malformed.
pub(crate) fn command_output_until(
    command: &mut Command,
    deadline: Instant,
    operation: &str,
) -> Result<std::process::Output> {
    if Instant::now() >= deadline {
        bail!("timed out before {operation}");
    }
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn helper to {operation}"))?;
    // This helper's status belongs to this function (or to the detached
    // waiter `reap_helper_child_async` starts), never to the worker's
    // descendant reaper.
    let helper_pid = child.id();
    crate::worker::own_child_pid(helper_pid);
    let Some(mut child_stdout) = child.stdout.take() else {
        return abandon_helper(child, anyhow!("{operation} helper has no stdout"));
    };
    let fd = child_stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let error = anyhow::Error::from(io::Error::last_os_error());
        return abandon_helper(
            child,
            error.context(format!("make {operation} output nonblocking")),
        );
    }
    let mut stdout = Vec::new();
    let mut stdout_eof = false;
    let mut status = None;
    loop {
        match drain_nonblocking(&mut child_stdout, &mut stdout, 64 * 1024) {
            Ok(eof) => stdout_eof |= eof,
            Err(error) => {
                return abandon_helper(
                    child,
                    error.context(format!("read output from {operation}")),
                )
            }
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(result)) => status = Some(result),
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    return abandon_helper(child, error.context(format!("wait for {operation}")));
                }
            }
        }
        if let (Some(status), true) = (status, stdout_eof) {
            crate::worker::disown_child_pid(helper_pid);
            return Ok(std::process::Output {
                status,
                stdout,
                stderr: Vec::new(),
            });
        }

        if Instant::now() >= deadline {
            if status.is_none() {
                // A helper stuck in uninterruptible sleep must not extend the
                // startup deadline; abandoning reaps it once the kernel permits.
                return abandon_helper(child, anyhow!("timed out waiting to {operation}"));
            }
            crate::worker::disown_child_pid(helper_pid);
            bail!("timed out waiting to {operation}");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(Duration::from_millis(20).min(remaining));
    }
}
