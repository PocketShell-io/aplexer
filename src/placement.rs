//! Process cgroup placement: recording, classification, and the per-user
//! systemd manager failure domain (issue #1).
//!
//! On 2026-08-27 a per-user systemd manager entered `exit.target` and killed
//! every aplexer worker and workload living beneath `user@1000.service` in
//! one stroke, while unlimited workers launched from plain SSH (which live in
//! logind's `session-*.scope`, a sibling of `user@.service` under the user
//! slice) survived. This module is the vocabulary for that failure domain:
//!
//! * [`read_process_cgroup`] records where a process actually is, straight
//!   from `/proc/<pid>/cgroup` -- the durable evidence the issue asks the
//!   session record to carry, because after the processes die, the exact
//!   causation can no longer be proven retrospectively (the issue's `yolo`
//!   session).
//! * [`classify_cgroup_path`] says what that placement means for survival of
//!   a `systemctl --user exit`.
//!
//! `setsid()` is *not* an escape from any of this: it creates a new session
//! and detaches from the controlling terminal, but the calling process stays
//! exactly where it was in the cgroup hierarchy and therefore stays inside
//! whichever service manager owns that subtree. Session separation is not
//! cgroup or manager durability; spec.md section 7.4 now says so too.

use crate::SessionRecord;
use serde_json::json;
#[cfg(target_os = "linux")]
use std::fs;

/// Opt-in switch for the launch path to escape the per-user manager by
/// placing the worker (and resource-limited workloads) in a *system*
/// manager scope via `systemd-run --system --scope`. Set to `system` to
/// request it; anything else keeps the default ambient placement. See
/// `system_scope_requested` and `probe_system_scope_backend` in lib.rs,
/// plus README's "Worker placement" section.
pub const LAUNCH_SYSTEM_SCOPE_ENV: &str = "APLEXER_LAUNCH_SYSTEM_SCOPE";

/// The value of [`LAUNCH_SYSTEM_SCOPE_ENV`] that requests the escape.
pub const LAUNCH_SYSTEM_SCOPE_VALUE: &str = "system";

/// Whether the ambient process explicitly opted into the system-scope
/// escape. Read once per launch by the `a start` client (worker placement)
/// and by `ScopePlan::prepare` (workload scope placement), so both ends of one
/// launch answer the same way without new plumbing between them.
pub fn system_scope_requested() -> bool {
    std::env::var(LAUNCH_SYSTEM_SCOPE_ENV).as_deref() == Ok(LAUNCH_SYSTEM_SCOPE_VALUE)
}

/// Where a process sits in the cgroup hierarchy, as far as that predicts
/// survival of a per-user systemd manager exit (issue #1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupPlacement {
    /// The root cgroup (`/`) or systemd's own `init.scope`: owned by the
    /// init/system manager itself, not by any login or user manager.
    InitOwned,
    /// A logind login-session scope
    /// (`/user.slice/user-<uid>.slice/session-<n>.scope`). Owned by the
    /// system manager: it survives `systemctl --user exit` (this is where
    /// the issue's surviving SSH-launched workers lived), but logind can
    /// reap it on session end when `KillUserProcesses=yes`.
    LoginSession,
    /// Beneath `user@<uid>.service`: the per-user manager's own subtree.
    /// Killed wholesale when that manager enters `exit.target` -- the
    /// failure domain of issue #1.
    UserManager,
    /// A system-manager service domain (`/system.slice/...`): not affected
    /// by any per-user manager exit.
    SystemSlice,
    /// A container runtime's subtree (docker, LXC, systemd-nspawn's
    /// `machine.slice`, kubernetes/crio/containerd pods).
    Container,
    /// A hierarchy location this classifier does not name. Reported
    /// honestly rather than guessed: an unknown placement must not read as
    /// safe.
    Unknown,
}

impl CgroupPlacement {
    /// Stable machine-readable name, the wire form `a status --json` /
    /// `a list --json` rows carry in `worker_placement.placement`.
    pub fn name(&self) -> &'static str {
        match self {
            CgroupPlacement::InitOwned => "init_owned",
            CgroupPlacement::LoginSession => "login_session",
            CgroupPlacement::UserManager => "user_manager",
            CgroupPlacement::SystemSlice => "system_slice",
            CgroupPlacement::Container => "container",
            CgroupPlacement::Unknown => "unknown",
        }
    }

    /// Whether a process here dies when the per-user systemd manager enters
    /// `exit.target`. Exactly one placement is: the user manager's own
    /// subtree. Login sessions are deliberately *not* flagged vulnerable to
    /// this specific failure -- the incident proved SSH session scopes
    /// survive -- but see [`CgroupPlacement::LoginSession`] for the separate
    /// `KillUserProcesses` caveat doctor mentions.
    pub fn vulnerable_to_user_manager_exit(&self) -> bool {
        matches!(self, CgroupPlacement::UserManager)
    }

    /// One line of human advice for a placement, as `a doctor` and the
    /// `a start` warning render it. `None` for placements with nothing to
    /// act on.
    pub fn advice(&self) -> Option<&'static str> {
        match self {
            CgroupPlacement::UserManager => Some(
                "start aplexer from a login session (SSH or console) instead of inside a \
                 user service/scope, or set APLEXER_LAUNCH_SYSTEM_SCOPE=system to launch \
                 workers in a system-manager scope",
            ),
            CgroupPlacement::LoginSession => Some(
                "survives `systemctl --user exit`, but `KillUserProcesses=yes` hosts reap \
                 login-session scopes at logout; a system scope \
                 (APLEXER_LAUNCH_SYSTEM_SCOPE=system) is immune to both",
            ),
            _ => None,
        }
    }
}

/// Extract the cgroup-v2 (unified hierarchy) path from the body of a
/// `/proc/<pid>/cgroup` file. The v2 line is the one whose hierarchy-id
/// fields are `0::`; older v1-only files have no such line (and a process
/// can only be moved into a cgroup namespace where that is the whole story).
/// Returns the path with its leading slash, e.g.
/// `/user.slice/user-1000.slice/session-8.scope`.
pub fn parse_cgroup_v2_path(cgroup_file_text: &str) -> Option<String> {
    cgroup_file_text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| path.trim().to_string())
        .filter(|path| path.starts_with('/'))
}

/// Best-effort read of a live process's cgroup-v2 path. `None` when the
/// process is gone, `/proc` is unreadable, or the file has no v2 line --
/// recording nothing beats recording a guess (issue #1's post-mortem could
/// not even prove causation because the dead processes' cgroups were gone).
#[cfg(target_os = "linux")]
pub fn read_process_cgroup(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_cgroup_v2_path(&text)
}

/// Windows has no cgroups: containment is the session's Job Object, which is
/// derived from the session id, so there is no placement to record.
#[cfg(windows)]
pub fn read_process_cgroup(_pid: u32) -> Option<String> {
    None
}

/// macOS has no cgroups either: containment is the session's process group,
/// derived from the workload leader pid, so there is no placement to record.
#[cfg(target_os = "macos")]
pub fn read_process_cgroup(_pid: u32) -> Option<String> {
    None
}

/// [`read_process_cgroup`] plus classification, for launch-time validation.
pub fn classify_process(pid: u32) -> Option<CgroupPlacement> {
    read_process_cgroup(pid)
        .as_deref()
        .map(classify_cgroup_path)
}

/// Extract the owning user's uid from a cgroup-v2 path, via its
/// `user-<uid>.slice` component. Used to ask the right per-user manager
/// when its own subtree dies (the crash warning's teardown attribution):
/// the uid in the slice and the `user@<uid>.service` owner always agree on
/// a normal host, and `None` (no guess) keeps the generic diagnosis.
pub fn user_manager_uid_from_cgroup(cgroup: &str) -> Option<u32> {
    cgroup.split('/').find_map(|component| {
        component
            .strip_prefix("user-")?
            .strip_suffix(".slice")?
            .parse::<u32>()
            .ok()
    })
}

/// A systemd unit (`.service` or `.scope`) owning a process's cgroup,
/// distinct from `user@<uid>.service` itself. Used to attribute a dead
/// worker's crash to a service/scope stop or restart (for example
/// `supervision.service` stopping with `KillMode=mixed` while an
/// ambient-cgroup worker still lived inside it).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SystemdUnitScope {
    /// A unit managed by the per-user systemd manager (`user@<uid>.service`).
    User { uid: u32, unit: String },
    /// A unit managed by the system systemd manager (PID 1).
    System { unit: String },
}

impl SystemdUnitScope {
    pub fn unit_name(&self) -> &str {
        match self {
            SystemdUnitScope::User { unit, .. } | SystemdUnitScope::System { unit } => unit,
        }
    }
}

/// Extract the leaf systemd unit (`.service` or `.scope`) from a cgroup-v2
/// path when that unit is distinct from `user@<uid>.service` and `init.scope`.
pub fn systemd_unit_from_cgroup(cgroup: &str) -> Option<SystemdUnitScope> {
    let path = cgroup.trim();
    let unit = path
        .split('/')
        .rev()
        .find(|component| component.ends_with(".service") || component.ends_with(".scope"))?;
    if unit == "init.scope" {
        return None;
    }
    match classify_cgroup_path(path) {
        CgroupPlacement::UserManager => {
            let uid = user_manager_uid_from_cgroup(path)?;
            if unit == format!("user@{uid}.service") {
                return None;
            }
            Some(SystemdUnitScope::User {
                uid,
                unit: unit.to_string(),
            })
        }
        CgroupPlacement::SystemSlice => Some(SystemdUnitScope::System {
            unit: unit.to_string(),
        }),
        _ => None,
    }
}

/// Classify a cgroup-v2 path (the `/proc/<pid>/cgroup` `0::` form).
///
/// The distinction that matters is *which service manager owns the subtree*:
///
/// * `user@<uid>.service` anywhere in the path means the per-user manager
///   owns it -- vulnerable (issue #1).
/// * `session-<n>.scope` directly under `user-<uid>.slice` (no
///   `user@.service` component) is logind's own login-session scope,
///   managed by the *system* manager.
/// * `/system.slice/...` is system services; the root cgroup and
///   `init.scope` are init's own.
/// * Container runtimes get their own name so a containerized aplexer is
///   not misread as init-owned (containers have their own private manager
///   topologies; honest naming beats false comfort).
pub fn classify_cgroup_path(path: &str) -> CgroupPlacement {
    let path = path.trim();
    if path == "/" {
        return CgroupPlacement::InitOwned;
    }
    if path == "/init.scope" {
        return CgroupPlacement::InitOwned;
    }
    // A single-component unit directory at the hierarchy root (e.g.
    // `/aplexer-worker-<id>.scope`) is owned by whatever manager owns that
    // root -- the system manager on a normal host, which is exactly where
    // `systemd-run --system --scope` places transient units when it works.
    if path
        .split('/')
        .filter(|component| !component.is_empty())
        .count()
        == 1
        && (path.ends_with(".scope") || path.ends_with(".service"))
    {
        return CgroupPlacement::SystemSlice;
    }
    if path == "/user.slice" || path == "/system.slice" {
        // A bare slice directory with no member subtree names no manager
        // relationship precisely enough to claim one.
        return CgroupPlacement::Unknown;
    }
    if path.starts_with("/system.slice/") {
        return CgroupPlacement::SystemSlice;
    }
    for container in [
        "/docker/",
        "/lxc/",
        "/machine.slice/",
        "/kubepods",
        "/crio-containers",
        "/systemd-container/",
    ] {
        if path.starts_with(container) {
            return CgroupPlacement::Container;
        }
    }
    if path.starts_with("/user.slice/") {
        let user_manager = path
            .split('/')
            .any(|component| component.starts_with("user@") && component.ends_with(".service"));
        if user_manager {
            return CgroupPlacement::UserManager;
        }
        let login_session = path
            .split('/')
            .any(|component| component.starts_with("session-") && component.ends_with(".scope"));
        if login_session {
            return CgroupPlacement::LoginSession;
        }
        // Something else inside the user slice (a hand-made delegation
        // subtree, user-<uid>.slice directly, ...): do not guess.
        return CgroupPlacement::Unknown;
    }
    CgroupPlacement::Unknown
}

/// The derived placement facts `a status --json` / `a list --json` /
/// `a snapshot --json` rows carry next to the recorded cgroup path, so a
/// machine consumer never has to re-implement this classification (and can
/// never disagree with `a doctor` about what is vulnerable).
pub fn placement_summary(cgroup: Option<&str>) -> serde_json::Value {
    let placement = cgroup.map(classify_cgroup_path);
    json!({
        "cgroup": cgroup,
        "placement": placement.map(|p| p.name()),
        "vulnerable_to_user_manager_exit": placement
            .map(|p| p.vulnerable_to_user_manager_exit())
            .unwrap_or(false),
    })
}

/// The one-line warning `a start` prints when the freshly started session's
/// worker landed in a systemd teardown domain. `None` when the worker's
/// placement is unknown (never warn on absent data) and it sits outside any
/// named systemd unit -- the issue asks aplexer to warn clearly, not to
/// fail, and a session that is running fine should not be talked down.
///
/// Two tethers, one warning: beneath the per-user manager (issue #1:
/// `systemctl --user exit` kills the whole subtree) and inside a named
/// systemd unit (Hub intake e097746d: `experiment-supervision` lived inside
/// `supervision.service` and died ~6d later when that unit stopped,
/// tearing down its cgroup; `setsid()` changes session, not cgroup, so the
/// worker never escapes its parent unit on its own). A user-manager session
/// inside a leaf unit names both killers; a system-slice session inside a
/// unit (previously silent) now names its unit too.
pub fn start_placement_warning(record: &SessionRecord) -> Option<String> {
    let cgroup = record.worker_cgroup.as_deref()?;
    let placement = classify_cgroup_path(cgroup);
    let unit = systemd_unit_from_cgroup(cgroup);
    if !placement.vulnerable_to_user_manager_exit() && unit.is_none() {
        return None;
    }
    let mut causes: Vec<String> = Vec::new();
    if placement.vulnerable_to_user_manager_exit() {
        causes.push(
            "beneath the per-user systemd manager (user@<uid>.service): `systemctl --user exit` \
             (e.g. at logout) will kill this session's worker and workload together"
                .to_string(),
        );
    }
    if let Some(scope) = unit.as_ref() {
        causes.push(format!(
            "inside systemd unit {}: stopping or restarting that unit will kill this \
             session's worker and workload together",
            scope.unit_name()
        ));
    }
    let advice = placement.advice().unwrap_or(
        "start aplexer outside the unit, or set APLEXER_LAUNCH_SYSTEM_SCOPE=system to launch \
         workers in a system-manager scope",
    );
    Some(format!(
        "warning: session {} worker is in cgroup {cgroup}, {}; {advice}",
        record.id,
        causes.join("; "),
    ))
}
