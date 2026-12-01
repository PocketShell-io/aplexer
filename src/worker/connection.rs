//! One client connection: the request handshake, the session binding
//! check, and the dispatch of every non-streaming operation.

use super::*;
use serde_json::Value;

/// The peer is the request's first credential: control connections get IO
/// deadlines, and a uid that is not ours never reaches an operation.
fn authorize_peer(stream: &Stream) -> Result<()> {
    stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;
    // Windows: the pipe DACL already admits only our user; this re-checks the
    // connected client's process token SID (the SO_PEERCRED analogue).
    #[cfg(windows)]
    {
        if !stream.peer_is_current_user()? {
            bail!("peer is not the current user; not authorized");
        }
    }
    #[cfg(unix)]
    {
        let uid = peer_uid(stream.as_raw_fd())?;
        if uid != unsafe { libc::geteuid() } {
            bail!("peer uid {uid} is not authorized");
        }
    }
    Ok(())
}

/// The protocol prelude every operation runs behind: version match and
/// session binding. Returns the error message to send (and stop with) when
/// the prelude fails, None when the request may proceed.
fn handshake_rejection(request: &Request, worker_session_id: Uuid) -> Option<String> {
    if request.version != PROTOCOL_VERSION {
        return Some("unsupported protocol version".into());
    }
    match request.session_id {
        Some(expected) if expected == worker_session_id => None,
        Some(expected) => Some(format!(
            "request targets session {expected}, but this worker owns {worker_session_id}"
        )),
        None => Some("request omitted session_id; upgrade the aplexer client".into()),
    }
}

pub(super) fn handle_connection(mut stream: Stream, runtime: Arc<WorkerRuntime>) -> Result<()> {
    authorize_peer(&stream)?;
    let frame = read_frame(&mut stream)?.ok_or_else(|| anyhow!("empty request"))?;
    let request: Request = frame_json(frame)?;
    if let Some(message) = handshake_rejection(&request, runtime.id) {
        return write_json(&mut stream, &Response::error(request.request_id, message));
    }
    let id = request.request_id.clone();
    dispatch_operation(stream, &runtime, request, id)
}

/// One JSON response folding an operation's `Result`: ok carries the
/// payload, error carries the formatted anyhow chain.
fn write_result(stream: &mut Stream, id: &str, result: Result<Value>) -> Result<()> {
    match result {
        Ok(value) => write_json(stream, &Response::ok(id.to_owned(), value)),
        Err(e) => write_json(stream, &Response::error(id.to_owned(), format!("{e:#}"))),
    }
}

/// Capture and CaptureScreen share the response shape exactly (design doc
/// section 8): a count frame, then one Data frame of the payload.
fn respond_with_data(stream: &mut Stream, id: &str, data: Vec<u8>) -> Result<()> {
    write_json(
        stream,
        &Response::ok(id.to_owned(), json!({"bytes": data.len()})),
    )?;
    write_frame(stream, FrameKind::Data, &data)
}

/// Read the data frame a Send request promised and hand it to the workload.
fn handle_send(
    stream: &mut Stream,
    runtime: &Arc<WorkerRuntime>,
    id: &str,
    bytes: usize,
) -> Result<()> {
    let next = read_frame(stream)?.ok_or_else(|| anyhow!("missing data frame"))?;
    if next.kind != FrameKind::Data || next.payload.len() != bytes {
        return write_json(
            stream,
            &Response::error(id.to_owned(), "data length mismatch"),
        );
    }
    match runtime.send(&next.payload) {
        Ok(()) => write_json(
            stream,
            &Response::ok(
                id.to_owned(),
                json!({"bytes": bytes, "status": "pty_written", "consumed": null}),
            ),
        ),
        Err(e) => write_json(stream, &Response::error(id.to_owned(), format!("{e:#}"))),
    }
}

/// The dispatch of every non-streaming operation; Attach takes the stream
/// because it upgrades the connection into the streaming paths.
fn dispatch_operation(
    stream: Stream,
    runtime: &Arc<WorkerRuntime>,
    request: Request,
    id: String,
) -> Result<()> {
    let mut stream = stream;
    match request.operation {
        Operation::Ping => write_json(
            &mut stream,
            &Response::ok(id, json!({"pong":true,"id":runtime.id})),
        )?,
        Operation::Status => write_json(&mut stream, &Response::ok(id, status_value(runtime)?))?,
        Operation::Send { bytes } => handle_send(&mut stream, runtime, &id, bytes)?,
        Operation::SubmitStrict {
            operation_id,
            expected_tag,
            expected_workspace,
            expected_created_at_ms,
            deadline_ms,
            text,
        } => {
            let receipt = runtime.submit_strict(
                operation_id,
                &expected_tag,
                &expected_workspace,
                expected_created_at_ms,
                deadline_ms,
                &text,
            )?;
            write_json(&mut stream, &Response::ok(id, receipt))?;
        }
        Operation::Capture { max_bytes } => {
            respond_with_data(&mut stream, &id, runtime.output.snapshot(max_bytes)?)?
        }
        Operation::CaptureScreen { plain } => {
            // Mirrors Operation::Capture's response+Data shape exactly
            // (design doc section 8) -- just a different source for the
            // bytes: the rendered current-screen snapshot, or its
            // plain-text contents.
            let data = if plain {
                runtime.output.screen_contents()?.into_bytes()
            } else {
                runtime.output.screen_snapshot()?
            };
            respond_with_data(&mut stream, &id, data)?
        }
        Operation::Attach {
            history_bytes,
            want_screen,
            want_record,
            rows,
            cols,
        } => handle_attach(
            stream,
            runtime.clone(),
            id,
            history_bytes,
            want_screen,
            want_record,
            rows,
            cols,
        )?,
        Operation::Resize { rows, cols } => write_result(
            &mut stream,
            &id,
            runtime.resize(rows, cols).map(|_| json!({})),
        )?,
        Operation::Kill { signal, grace_ms } => match runtime.kill(signal, grace_ms) {
            // Accepted before the response is written: from here the
            // lifecycle finalization owns removing this session's
            // durable record (see run_lifecycle), so `a kill` leaves
            // nothing behind in `a list`. The record also already says
            // `phase: exiting` by this point -- `runtime.kill` persists
            // that before teardown, so a client that gets this ok and
            // immediately snapshots sees a dying session, never the
            // pre-kill phase (issue #18). A failed kill never reaches
            // that path -- the record stays as evidence for the
            // client-side recovery paths. `survivors` lists the foreign
            // processes the kernel refused signals for (empty for the
            // ordinary session); an old client's serde ignores the field.
            Ok(teardown) => write_json(
                &mut stream,
                &Response::ok(
                    id,
                    json!({
                        "signalled": true,
                        "survivors": teardown
                            .survivors
                            .iter()
                            .map(|survivor| json!({
                                "pid": survivor.pid,
                                "uid": survivor.uid,
                                "command": survivor.command,
                            }))
                            .collect::<Vec<_>>(),
                    }),
                ),
            )?,
            Err(e) => write_json(&mut stream, &Response::error(id, format!("{e:#}")))?,
        },
        Operation::Rename { workspace, tag } => match runtime.rename(workspace, tag) {
            Ok(record) => write_json(
                &mut stream,
                &Response::ok(id, serde_json::to_value(record)?),
            )?,
            Err(e) => write_json(&mut stream, &Response::error(id, format!("{e:#}")))?,
        },
        Operation::ReportState {
            state,
            event_ms,
            engine_session_id,
            hook_event,
        } => match runtime.report_state(state, event_ms, engine_session_id, hook_event) {
            Ok(record) => write_json(
                &mut stream,
                &Response::ok(id, serde_json::to_value(record)?),
            )?,
            Err(e) => write_json(&mut stream, &Response::error(id, format!("{e:#}")))?,
        },
        Operation::SetAgent { agent } => match runtime.set_agent(agent) {
            Ok(record) => write_json(
                &mut stream,
                &Response::ok(id, serde_json::to_value(record)?),
            )?,
            Err(e) => write_json(&mut stream, &Response::error(id, format!("{e:#}")))?,
        },
    }
    Ok(())
}

/// The Status payload: the public record plus the live-only facts a
/// persisted record cannot carry (persistence errors, cgroup stats, the
/// foreground command).
pub(super) fn status_value(runtime: &WorkerRuntime) -> Result<Value> {
    // One clone (inside public_session_record), not a second one to
    // get the record out of its mutex first.
    let mut value = {
        let record = lock(&runtime.record)?;
        serde_json::to_value(public_session_record(&record))?
    };
    // Live-only overlays follow: facts a persisted record cannot carry
    // faithfully. First, activity. The PTY reader's `last_activity_ms`
    // atomic advances on every read with no I/O, while the record's field
    // only moves when a `persist_activity_checkpoint` disk write lands.
    // While those writes fail (a full disk under the state dir), the served
    // field freezes and every recency consumer reads the session wrong: the
    // running/waiting heuristic sees eternal quiet, and worse, an `idle`
    // push can never be retracted (`watch::fresh_reported_state` retracts
    // it only on `last_activity_ms` newer than the push) -- the attach bar
    // wore IDLE straight through live agent turns for exactly this reason.
    // Never persisted: this writes into the Status payload only. The record
    // value wins whenever the atomic is not ahead of it (no output seen
    // yet, e.g. right after a worker restart).
    let live_activity = runtime.last_activity_ms.load(Ordering::Relaxed);
    let persisted_activity = value
        .get("last_activity_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if live_activity > persisted_activity {
        value["last_activity_ms"] = json!(live_activity);
    }
    if let Some(error) = runtime.output.history_persistence_error() {
        value["history_persistence_error"] = json!(error);
    }
    if let Some(error) = lock(&runtime.record_persistence_error)?.clone() {
        value["record_persistence_error"] = json!(error);
    }
    if let Some(cgroup) = lock(&runtime.cgroup)?.as_ref() {
        value["cgroup"] = cgroup.stats();
    }
    // Live-only, never persisted (see foreground_command's doc
    // comment on WorkerRuntime -- deliberately not a SessionRecord
    // field): what's actually in the foreground of the pty right
    // now, which can differ from `engine`/`command` the moment the
    // workload execs or forks something new (e.g. a plain `shell`
    // session where the user manually ran another program). Merged
    // into the Status response the same way `cgroup` is above,
    // rather than added to the persisted record, so this never
    // costs a disk write and an old client's `serde_json` simply
    // ignores the unrecognized field.
    #[cfg(unix)]
    if let Some(fd) = lock(&runtime.pty_write)?.as_ref().map(|f| f.as_raw_fd()) {
        if let Some(cmd) = foreground_command(fd) {
            value["foreground_command"] = json!(cmd);
        }
    }
    // Windows has no foreground process group on a ConPTY: the deepest/newest
    // live process of the session's Job under the workload leader stands in.
    #[cfg(windows)]
    let leader = lock(&runtime.record)?.workload_pid;
    #[cfg(windows)]
    if let Some(leader) = leader {
        let members =
            crate::sys::windows::job::session_job().and_then(|job| job.process_ids().ok());
        if let Some(cmd) =
            crate::sys::windows::procinfo::foreground_command(leader, members.as_deref())
        {
            value["foreground_command"] = json!(cmd);
        }
    }
    Ok(value)
}
