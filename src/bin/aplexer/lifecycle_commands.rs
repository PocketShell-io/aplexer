use super::*;

pub(crate) fn remove_session_state(paths: &Paths, record: &SessionRecord) -> Result<()> {
    // The tombstone goes in before the removal so a kill that resolves its
    // target after this point answers "already finished" instead of
    // "no matching session" (issue #2665). Best-effort: a missing tombstone
    // only degrades that later kill back to today's failure. Preserve the
    // worker's diagnosis in both the warning and tombstone before deleting
    // the last live record (intake 7cc124d9).
    aplexer::warnings::record_warning_best_effort(paths, record);
    let diagnostic_error = aplexer::warnings::diagnostic_error_for_record(record);
    aplexer::retired::write_finished_tombstone_with_error(
        paths,
        record.id,
        &record.workspace,
        &record.tag,
        aplexer::retired::TombstoneCause::Finished,
        record.exit.as_ref(),
        diagnostic_error.as_deref(),
    );
    let _registry = FileLock::exclusive(&paths.registry_lock(), false)?;
    fs::remove_dir_all(paths.state_session(record.id))?;
    let _ = fs::remove_dir_all(paths.runtime_session(record.id));
    Ok(())
}

/// How long `cmd_kill` waits, after an accepted kill RPC, for the worker to
/// remove the killed session's durable record itself. Normal finalization
/// lands within milliseconds (bounded above by the worker's attach-drain
/// window), so this is a settling pause, not a retry campaign; the deadline
/// only bounds the pathological cases, which are reported, never looped on.
pub(crate) const KILL_RECORD_REMOVAL_WAIT: Duration = Duration::from_secs(5);

/// Outcome of waiting for a killed session's record to disappear. The
/// worker that accepted the kill RPC removes the record during
/// finalization, but only when finalization ran clean and proved the
/// containment domain empty -- so `Kept` (worker exited, record stayed)
/// means the worker had something to say about this exit, and `Pending`
/// (worker still alive at the deadline) means the removal is still in
/// flight or the worker is holding the evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillRecordOutcome {
    Removed,
    Kept,
    Pending,
}

/// After an accepted kill RPC, watch the record directory until the worker
/// deletes it (or until [`KILL_RECORD_REMOVAL_WAIT`] runs out). Only the
/// worker may remove a record whose worker process is still finishing --
/// deleting it client-side would race the worker's own final record write
/// into a persist-error retry loop -- so this observes instead of acting.
pub(crate) fn wait_for_kill_record_removal(paths: &Paths, id: Uuid) -> KillRecordOutcome {
    let deadline = Instant::now() + KILL_RECORD_REMOVAL_WAIT;
    // Polled at 5 ms, not 25 ms: the worker's fast-path finalization for an
    // accepted kill (benchmark PLAN P0.2) removes the record in tens of
    // milliseconds, so a 25 ms quantum here is a large fraction of the whole
    // `a kill` latency. Short-lived and infrequent -- one wait per kill.
    while Instant::now() < deadline {
        if !paths.record(id).exists() {
            return KillRecordOutcome::Removed;
        }
        thread::sleep(Duration::from_millis(5));
    }
    match read_record(&paths.record(id)) {
        Ok(record) if record.worker_alive() => KillRecordOutcome::Pending,
        _ => KillRecordOutcome::Kept,
    }
}

/// A worker pid may still exist even though its control socket is gone.
/// Only this one rare case counts as "force-cleanable": a live, reachable
/// worker can also fail an RPC, but then it must not be signalled directly.
/// ESRCH is success because the process may exit between checks.
pub(crate) fn force_kill_stale_worker(record: &SessionRecord) -> Result<()> {
    signal_recorded_worker(record, SIGNAL_KILL).context("force-kill unreachable worker")
}

/// The kill RPC did not reach a working worker. Classify why, then take
/// exactly one of four client-side paths: return transient failures, stop
/// a provably-unreachable worker, finalize a broken workload, or remove a
/// record whose worker already finished.
fn handle_failed_kill_rpc(
    paths: &Paths,
    record: &SessionRecord,
    error: anyhow::Error,
    signal: i32,
    grace_ms: u64,
    json_output: bool,
) -> Result<()> {
    let worker_alive = record.worker_alive();
    // A missing socket file, or a leftover socket with no listener
    // (SIGKILL leaves the file; connect then fails with
    // ConnectionRefused), proves an "alive" pid is unreachable. A
    // mere RPC timeout/reset can be transient, so those still return.
    let socket_missing = worker_alive && !record.socket_path.exists();
    let stale_socket = error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|cause| cause.kind() == io::ErrorKind::ConnectionRefused)
    });
    if worker_alive && !socket_missing && !stale_socket {
        return Err(error);
    }
    if socket_missing || stale_socket {
        return stop_unreachable_worker(paths, record, signal, grace_ms, json_output);
    }
    if !record.worker_finished() {
        return finalize_broken_workload(paths, record, signal, grace_ms, json_output);
    }
    remove_finished_record(paths, record, signal, grace_ms, json_output)
}

/// The worker pid is provably unreachable (socket gone or refusing):
/// stop it directly, then either remove the state (containment already
/// proven empty) or recover the containment client-side and mark the
/// record as the evidence.
fn stop_unreachable_worker(
    paths: &Paths,
    record: &SessionRecord,
    signal: i32,
    grace_ms: u64,
    json_output: bool,
) -> Result<()> {
    preflight_broken_containment_recovery(record)?;
    force_kill_stale_worker(record)?;
    if record.containment_proven_empty() {
        remove_session_state(paths, record)
            .with_context(|| format!("remove stale session {}", record.id))?;
        eprintln!(
            "a: removed session {} after stopping unreachable worker pid {}",
            record.id,
            record.worker_pid.unwrap_or(0),
        );
    } else {
        recover_broken_containment(record, signal, grace_ms)?;
        mark_broken_workload_killed(paths, record)?;
        eprintln!(
            "a: killed session {} (worker pid {} was unreachable; containment cleanup confirmed)",
            record.id,
            record.worker_pid.unwrap_or(0),
        );
    }
    if json_output {
        println!("{}", json!({"id":record.id,"signal":signal}));
    }
    Ok(())
}

/// The worker is gone but never recorded the workload's exit: recover the
/// containment client-side and mark the record Failed as evidence.
fn finalize_broken_workload(
    paths: &Paths,
    record: &SessionRecord,
    signal: i32,
    grace_ms: u64,
    json_output: bool,
) -> Result<()> {
    recover_broken_containment(record, signal, grace_ms)?;
    mark_broken_workload_killed(paths, record)?;
    // That finalization was client-side and deliberately kept the
    // evidence for a broken workload; the worker is already gone,
    // so there is no worker-side removal to wait for below.
    if json_output {
        println!(
            "{}",
            json!({"id":record.id,"signal":signal,"record_removed":false})
        );
    }
    Ok(())
}

/// The record already says the worker finished: recover any missing
/// containment proof, then remove the durable state.
fn remove_finished_record(
    paths: &Paths,
    record: &SessionRecord,
    signal: i32,
    grace_ms: u64,
    json_output: bool,
) -> Result<()> {
    if !record.containment_proven_empty() {
        recover_broken_containment(record, signal, grace_ms)?;
    }
    remove_session_state(paths, record)
        .with_context(|| format!("remove finished session {}", record.id))?;
    eprintln!("a: removed {} session {}", record.phase.name(), record.id);
    if json_output {
        println!(
            "{}",
            json!({"id":record.id,"signal":signal,"record_removed":true})
        );
    }
    Ok(())
}

/// The RPC was accepted, so the worker removes the record itself during
/// finalization. Give it a moment so `a kill` returns with the session
/// already gone from `a list` (a client that kills-then-lists must never
/// observe the exited corpse the old behavior left behind), and say so
/// plainly on the two outcomes where the record is still there. The worker's
/// `survivors` -- foreign processes the kernel refused signals for -- go to
/// stderr rather than the JSON alone, for the same reason `a forget` prints
/// its workload-may-survive line there: closing a session must not need a
/// flag to learn the tree was not fully contained.
fn report_kill_outcome(
    paths: &Paths,
    record: &SessionRecord,
    signal: i32,
    survivors: &[serde_json::Value],
    json_output: bool,
) {
    let removed = wait_for_kill_record_removal(paths, record.id);
    match removed {
        KillRecordOutcome::Removed => {}
        KillRecordOutcome::Kept => eprintln!(
            "a: killed session {}, but its worker kept the record (a finalize failure worth inspecting: `a status {}`)",
            record.id, record.id
        ),
        KillRecordOutcome::Pending => eprintln!(
            "a: killed session {}; its worker is still finalizing, the record disappears on its own unless the worker failed",
            record.id
        ),
    }
    if !survivors.is_empty() {
        eprintln!(
            "a: killed session {}, but {} process(es) owned by another user are still running and were not signalled: {}",
            record.id,
            survivors.len(),
            survivors
                .iter()
                .map(survivor_summary)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if json_output {
        println!(
            "{}",
            json!({
                "id": record.id,
                "signal": signal,
                "record_removed": removed == KillRecordOutcome::Removed,
                "survivors": survivors,
            })
        );
    }
}

/// `pid NNN (command)` for the human survivor list, `pid NNN` when the
/// worker could not read a command line.
fn survivor_summary(survivor: &serde_json::Value) -> String {
    let pid = survivor.get("pid").and_then(serde_json::Value::as_u64);
    let command = survivor.get("command").and_then(serde_json::Value::as_str);
    match (pid, command) {
        (Some(pid), Some(command)) => format!("pid {pid} ({command})"),
        (Some(pid), None) => format!("pid {pid}"),
        (None, _) => String::new(),
    }
}

pub(crate) fn cmd_kill(paths: &Paths, args: KillArgs, json_output: bool) -> Result<()> {
    let record = match resolve(paths, &args.target) {
        Ok(record) => record,
        Err(error) => return kill_already_finished(paths, &args.target, error, json_output),
    };
    if args.keep_record {
        return stop_retaining_record(paths, record, args, json_output);
    }
    let signal = parse_signal(&args.signal)?;
    let grace = kill_grace_duration(args.grace_ms)?;
    let rpc = rpc_call_within(
        &record,
        Operation::Kill {
            signal,
            grace_ms: args.grace_ms,
        },
        None,
        aplexer::api::kill_response_timeout(grace),
    )
    .map(|(_, result)| result);
    let result = match rpc {
        Ok(result) => result,
        Err(error) => {
            return handle_failed_kill_rpc(
                paths,
                &record,
                error,
                signal,
                args.grace_ms,
                json_output,
            )
        }
    };
    let survivors = result
        .get("survivors")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    report_kill_outcome(paths, &record, signal, &survivors, json_output);
    Ok(())
}

/// The one resolve failure `a kill` reinterprets: when the live registry
/// has no match but a finished-tombstone does, the kill's outcome was
/// already achieved by whoever removed the session, and success is the
/// honest answer -- an actor that resolved the tag from an earlier listing
/// must not be told its kill failed (issue #2665, hit in #2661's probe
/// cleanup). Every other failure -- ambiguity, unresolvable paths, a
/// selector nothing ever matched -- comes back untouched, so a mistyped
/// tag still fails loudly.
fn kill_already_finished(
    paths: &Paths,
    target: &TargetArgs,
    error: anyhow::Error,
    json_output: bool,
) -> Result<()> {
    // "No matching session" is the ordinary miss. ENOENT is its uglier
    // sibling: canonicalizing a --workspace whose directory is already gone
    // fails with io NotFound before any registry comparison happens, and a
    // vanished workspace is precisely the post-cleanup shape a tombstone
    // exists to answer.
    let not_found = error
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound);
    if error.to_string() != aplexer::NO_MATCHING_SESSION && !not_found {
        return Err(error);
    }
    let cwd_workspace = resolve_message_workspace(None).ok();
    let Some(tombstone) = aplexer::retired::lookup_finished_tombstone(
        paths,
        target.selector.as_deref(),
        target.workspace.as_deref(),
        target.tag.as_deref(),
        cwd_workspace.as_deref(),
    ) else {
        return Err(error);
    };
    if json_output {
        println!("{}", aplexer::retired::tombstone_kill_json(&tombstone));
    } else {
        println!(
            "session {}:{} already finished ({}); nothing to kill",
            tombstone.workspace.display(),
            tombstone.tag,
            tombstone.cause.as_str(),
        );
    }
    Ok(())
}

/// Windows: the session Job Object (KILL_ON_JOB_CLOSE) is the containment
/// domain and is addressable by name, so there is no locator to validate.
#[cfg(windows)]
pub(crate) fn preflight_broken_containment_recovery(_record: &SessionRecord) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn preflight_broken_containment_recovery(record: &SessionRecord) -> Result<()> {
    if record.containment_proven_empty() {
        return Ok(());
    }
    let Some(locator) = record.containment_cgroup.as_deref() else {
        bail!(
            "session {} has no authoritative containment locator; refusing to stop its worker or remove runtime evidence",
            record.id
        );
    };
    validate_recorded_cgroup_locator(
        record.id,
        locator,
        record.containment_cgroup_identity.as_ref(),
    )
    .context("validate recorded cgroup before stopping unreachable worker")
}

/// Record that the client killed an orphaned workload after its worker died.
pub(crate) fn mark_broken_workload_killed(paths: &Paths, record: &SessionRecord) -> Result<()> {
    let _registry = FileLock::exclusive(&paths.registry_lock(), false)?;
    let mut current = read_record(&paths.record(record.id)).unwrap_or_else(|_| record.clone());
    current.phase = Phase::Failed;
    current.containment_empty = Some(true);
    current.error =
        Some("worker died without recording workload exit; workload killed by `a kill`".into());
    current.updated_at_ms = now_ms();
    atomic_write_json(&paths.record(record.id), &current)?;
    let _ = fs::remove_dir_all(paths.runtime_session(record.id));
    Ok(())
}

/// Recover a session whose worker can no longer perform containment cleanup.
/// A leader PID or process group is intentionally insufficient: a workload
/// may daemonize through `setsid`, and after the subreaper worker dies there
/// is no complete process-tree root left to inspect. Resource-limited
/// sessions retain an authoritative cgroup locator; every other broken
/// session is preserved for manual investigation rather than reporting a
/// false cleanup success.
///
/// That preservation is `a kill`'s rule and is unchanged. It is NOT a
/// promise that the record survives forever: once the workload leader is
/// also gone, `a prune` reaps such a record on the grounds that no
/// programmatic handle to a survivor remains (see
/// `aplexer::containment_reap_verdict`, and
/// `tests/prune_dead_records.rs::prune_reaps_a_record_whose_setsid_descendant_escaped`,
/// which pins the case where an escaped `setsid` descendant outlives the
/// reap). `a kill` never does that: it still refuses, and still preserves
/// both directories, because unlike prune it would be claiming a cleanup.
/// Windows: reopen the session's named job. A job that no longer exists means
/// every handle closed and KILL_ON_JOB_CLOSE already ended its members.
#[cfg(windows)]
pub(crate) fn recover_broken_containment(
    record: &SessionRecord,
    _signal: i32,
    grace_ms: u64,
) -> Result<()> {
    // The grace window only validates the request: a job kill has no
    // graceful phase.
    kill_grace_duration(grace_ms)?;
    let Some(job) =
        aplexer::sys::windows::job::Job::open(record.id).context("open session job object")?
    else {
        return Ok(());
    };
    job.kill_until_empty(Instant::now() + Duration::from_secs(5))
        .context("recover session job containment")
}

#[cfg(unix)]
pub(crate) fn recover_broken_containment(
    record: &SessionRecord,
    signal: i32,
    grace_ms: u64,
) -> Result<()> {
    let grace = kill_grace_duration(grace_ms)?;
    if record.containment_proven_empty() {
        return Ok(());
    }
    let Some(locator) = record.containment_cgroup.as_deref() else {
        bail!(
            "session {} has no authoritative containment locator; refusing to claim cleanup or remove its runtime evidence",
            record.id
        );
    };
    cleanup_recorded_cgroup(
        record.id,
        locator,
        record.containment_cgroup_identity.as_ref(),
        signal,
        grace,
    )
    .context("recover recorded cgroup containment")
}

/// Compatibility with already-running workers: they finalize clean exits by
/// deleting durable state. Snapshot native evidence before requesting their
/// existing containment kill, then retain a terminal record only AFTER the
/// worker has exited and the containment kill has succeeded. No workspace
/// operations occur here. The retention marker also prevents list's sweep.
fn stop_retaining_record(
    paths: &Paths,
    mut record: SessionRecord,
    args: KillArgs,
    json_output: bool,
) -> Result<()> {
    let stopped_signal = parse_signal(&args.signal)?;
    let marker = paths
        .state_root
        .join("retained-stops")
        .join(record.id.to_string());
    atomic_write_json(
        &marker,
        &json!({"id":record.id,"created_at_ms":record.created_at_ms}),
    )?;
    let history = rpc_capture(&record, Some(record.history_bytes))
        .ok()
        .or_else(|| fs::read(&record.history_path).ok());
    let screen_path = paths.state_session(record.id).join("screen.txt");
    let screen = fs::read(&screen_path).ok();
    let grace = kill_grace_duration(args.grace_ms)?;
    match rpc_call_within(
        &record,
        Operation::Kill {
            signal: stopped_signal,
            grace_ms: args.grace_ms,
        },
        None,
        aplexer::api::kill_response_timeout(grace),
    ) {
        Ok((_, result)) => {
            if result.get("signalled").and_then(serde_json::Value::as_bool) != Some(true) {
                bail!("stop_exit_unverified: native kill omitted containment confirmation");
            }
        }
        Err(error) => {
            handle_failed_kill_rpc(paths, &record, error, stopped_signal, args.grace_ms, false)?
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while record.worker_alive() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if record.worker_alive() || record.workload_leader_alive() {
        bail!("stop_exit_unverified: native process survives; record not marked exited");
    }
    let _registry = FileLock::exclusive(&paths.registry_lock(), false)?;
    if let Ok(current) = read_record(&paths.record(record.id)) {
        if current.created_at_ms != record.created_at_ms {
            bail!("stop_generation_changed: record retention refused");
        }
        record = current;
    }
    record.phase = Phase::Exited;
    record.containment_empty = Some(true);
    record.updated_at_ms = now_ms();
    if record.exit.is_none() {
        record.exit = Some(ExitInfo {
            code: None,
            signal: Some(stopped_signal),
            oom_killed: false,
            exited_at_ms: now_ms(),
        });
    }
    atomic_write_json(&paths.record(record.id), &record)?;
    if let Some(bytes) = history {
        if !paths.history(record.id).exists() {
            atomic_write_bytes(&paths.history(record.id), &bytes)?;
        }
    }
    if let Some(bytes) = screen {
        if !screen_path.exists() {
            atomic_write_bytes(&screen_path, &bytes)?;
        }
    }
    if json_output {
        println!(
            "{}",
            json!({"id":record.id,"state":"exited","record_removed":false,
            "containment_empty":true})
        );
    }
    Ok(())
}
