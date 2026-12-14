fn mk_record(workspace: &str, tag: &str, phase: Phase) -> SessionRecord {
    let id = Uuid::new_v4();
    SessionRecord {
        parent_session: None,
        schema_version: SCHEMA_VERSION,
        id,
        workspace: PathBuf::from(workspace),
        tag: tag.to_string(),
        engine: "shell".to_string(),
        profile: None,
        command: vec![],
        cwd: PathBuf::from(workspace),
        env: Default::default(),
        env_unset: Default::default(),
        limits: Default::default(),
        history_bytes: 0,
        deadline_ms: None,
        deadline_exceeded: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_activity_ms: None,
        last_accessed_ms: None,
        reported_state: None,
        reported_state_at_ms: None,
        reported_state_event_ms: None,
        reported_state_engine_session_id: None,
        agent_override: None,
        phase,
        worker_pid: Some(std::process::id()), // our own pid: always "alive"
        workload_pid: None,
        worker_cgroup: None,
        workload_cgroup: None,
        containment_cgroup: None,
        containment_cgroup_identity: None,
        containment_empty: Some(false),
        labels: Default::default(),
        // Must exist on disk: check_attachable now checks socket_path
        // (this test binary's own executable is a convenient stand-in
        // for "some file that's there"; only .exists() is probed, never
        // actually connected to).
        socket_path: std::env::current_exe().unwrap(),
        history_path: PathBuf::from("/nonexistent"),
        exit: None,
        error: None,
    }
}

#[test]
fn terminal_text_sanitizer_replaces_c0_del_and_c1_controls() {
    let unsafe_text = "plain\x00\x07\x1b\n\r\x7f\u{0085}\u{009b}tail";
    let safe = sanitize_terminal_text(unsafe_text);
    assert_eq!(safe, "plain????????tail");
    assert!(!safe.chars().any(char::is_control));
}

#[test]
#[cfg(target_os = "linux")]
fn cgroup_capability_requires_delegation_but_is_optional_when_missing() {
    let warning = cgroup_limits_check(CgroupLimitProbe {
        cgroup_v2: true,
        controllers: vec!["cpu".into(), "memory".into(), "pids".into()],
        delegated_scope: false,
        detail: "user manager unavailable".into(),
    });
    assert_eq!(warning["available"], false);
    assert_eq!(warning["ok"], false);
    assert_eq!(warning["severity"], "warning");
    assert_eq!(warning["required"], false);
    assert!(warning["detail"]
        .as_str()
        .unwrap()
        .contains("unlimited sessions still work"));
    assert!(doctor_checks_ok(&[warning]));

    let no_cgroup_v2 = cgroup_limits_check(CgroupLimitProbe {
        cgroup_v2: false,
        controllers: Vec::new(),
        delegated_scope: false,
        detail: "cgroup v2 unavailable".into(),
    });
    assert_eq!(no_cgroup_v2["severity"], "warning");
    assert!(doctor_checks_ok(&[no_cgroup_v2]));

    let supported = cgroup_limits_check(CgroupLimitProbe {
        cgroup_v2: true,
        controllers: vec!["cpu".into(), "memory".into(), "pids".into()],
        delegated_scope: true,
        detail: "verified".into(),
    });
    assert_eq!(supported["available"], true);
    assert_eq!(supported["ok"], true);
    assert_eq!(supported["severity"], "ok");
}

#[test]
fn status_json_value_preserves_runtime_diagnostics() {
    let current = mk_record("/ws", "status", Phase::Running);
    let status = StatusData {
        current,
        raw: json!({
            "cgroup": {"memory": "64M"},
            "foreground_command": "vim",
        }),
        worker_reachable: false,
        rpc_error: Some("connection refused".into()),
        cgroup_stats: Some(json!({"memory": "64M"})),
        history_persistence_error: Some("history warning".into()),
        record_persistence_error: Some("record warning".into()),
        foreground_command: Some("vim".into()),
        warning: None,
        proc_usage: SessionProcUsage {
            processes: 4,
            cpu_percent: Some(12.04),
        },
    };

    let value = status.json_value().unwrap();
    assert_eq!(value["state"], "running");
    assert_eq!(value["worker_alive"], true);
    assert_eq!(value["worker_reachable"], false);
    assert_eq!(value["rpc_error"], "connection refused");
    assert_eq!(value["foreground_command"], "vim");
    assert_eq!(value["cgroup"]["memory"], "64M");
    assert_eq!(value["history_persistence_error"], "history warning");
    assert_eq!(value["record_persistence_error"], "record warning");
    // No crash on record: the field is present and null, never absent, so
    // consumers can index it unconditionally.
    assert_eq!(value["warning"], serde_json::Value::Null);
    assert_eq!(value["processes"], 4);
    assert_eq!(value["cpu_percent"], json!(12.0));
}

#[test]
fn status_cli_agent_fields_follow_main_detector_and_rpc_clears_stale_agents() {
    for phase in [
        Phase::Starting,
        Phase::Running,
        Phase::Exiting,
        Phase::Exited,
        Phase::Failed,
    ] {
        for agent_override in [None, Some("codex")] {
            let mut current = mk_record("/ws", "status-parity", phase.clone());
            current.agent_override = agent_override.map(str::to_owned);
            // Main's CLI renderer always obtains these fields from this
            // detector, including terminal records with a retained agent pin.
            let detected = aplexer::api::record_detected(&current);
            let expected_agent = json!(detected.as_ref().map(|d| d.kind));
            let expected_profile = json!(detected.as_ref().map(|d| d.profile_label()));
            let status = StatusData {
                current,
                raw: Value::Null,
                worker_reachable: false,
                rpc_error: None,
                cgroup_stats: None,
                history_persistence_error: None,
                record_persistence_error: None,
                foreground_command: None,
                warning: None,
                proc_usage: SessionProcUsage {
                    processes: 0,
                    cpu_percent: None,
                },
            };
            let cli = status.json_value().unwrap();
            assert_eq!(cli["agent"], expected_agent);
            assert_eq!(cli["agent_profile"], expected_profile);
            assert_eq!(cli, status.json_value_with_enrichment(None).unwrap());

            let cached = json!({"agent":"claude", "agent_profile":"stale-profile"});
            let rpc = status.json_value_with_enrichment(Some(&cached)).unwrap();
            if status.current.worker_phase_active() {
                assert_eq!(rpc["agent"], "claude");
                assert_eq!(rpc["agent_profile"], "stale-profile");
            } else {
                assert!(rpc["agent"].is_null());
                assert!(rpc["agent_profile"].is_null());
            }
        }
    }
}

#[test]
fn status_bar_sanitizes_record_fields_and_flash_messages() {
    let ctx = status_ctx_for_test(true);
    {
        let mut record = ctx.record.lock().unwrap();
        record.workspace = PathBuf::from("/ws/\x1b[31mred\nline");
        record.tag = "tag\x07bell".to_string();
        record.engine = "engine\rreturn".to_string();
        record.profile = Some("profile\u{009b}2J".to_string());
    }

    let rendered = status_bar_text(&ctx, 256);
    assert!(!rendered.chars().any(char::is_control), "{rendered:?}");
    assert!(!rendered.contains("\x1b[31m"), "{rendered:?}");

    *ctx.flash.lock().unwrap() = Some(("failed\x1b[2J\x07\nnext".to_string(), Instant::now()));
    let flashed = status_bar_text(&ctx, 80);
    assert!(!flashed.chars().any(char::is_control), "{flashed:?}");
    assert!(!flashed.contains("\x1b[2J"), "{flashed:?}");
}

#[test]
fn agent_annotation_appears_only_when_it_adds_information() {
    use aplexer::agent_kind::{AgentKind, DetectedAgent};
    let detected = |kind: agent_kind::AgentKind, profile: Option<&'static str>| {
        Some(DetectedAgent {
            kind,
            profile: profile.map(str::to_owned),
        })
    };
    let mut record = mk_record("/ws", "t", Phase::Running);
    assert_eq!(extra_agent_label(&record, None), None);

    // A claude-engine session running claude already says claude ...
    record.engine = "claude".to_string();
    assert_eq!(
        extra_agent_label(&record, detected(AgentKind::Claude, None).as_ref()),
        None
    );
    // ... but the same session running codex does not.
    assert_eq!(
        extra_agent_label(&record, detected(AgentKind::Codex, None).as_ref()),
        Some("codex".to_string())
    );
    // And when the codex runs a named variation, the label carries it in
    // the same `engine/profile` spelling the declared side uses.
    assert_eq!(
        extra_agent_label(&record, detected(AgentKind::Codex, Some("zcodex")).as_ref()),
        Some("codex/zcodex".to_string())
    );

    // The engine cell shows the declared engine/profile when there is
    // nothing detected ...
    record.engine = "shell".to_string();
    record.profile = Some("default".to_string());
    assert_eq!(engine_label(&record, None), "shell/default");
    // ... but a shell workload running an agent is labeled by the agent
    // alone: "shell" is the absence of a choice, not a fact worth a
    // column. A shell workload running zcodex lands here too -- the
    // zcodex token classifies as the codex kind.
    assert_eq!(
        engine_label(&record, detected(AgentKind::Claude, None).as_ref()),
        "claude"
    );
    assert_eq!(
        engine_label(&record, detected(AgentKind::Codex, None).as_ref()),
        "codex"
    );
    // A variation names itself in the agent cell; the default profile
    // does not.
    assert_eq!(
        engine_label(&record, detected(AgentKind::Codex, Some("zodex")).as_ref()),
        "codex/zodex"
    );

    // A declared zcodex engine running zcodex is already fully named --
    // zcodex is a codex variant, so the family comparison says codex
    // once, exactly like the claude-engine/claude case above.
    record.engine = "zcodex".to_string();
    record.profile = None;
    assert_eq!(
        extra_agent_label(&record, detected(AgentKind::Codex, None).as_ref()),
        None
    );
    assert_eq!(
        engine_label(&record, detected(AgentKind::Codex, None).as_ref()),
        "zcodex"
    );

    // A declared engine stays the base: there the annotation is a real
    // override, not noise.
    record.engine = "claude".to_string();
    record.profile = None;
    assert_eq!(
        engine_label(&record, detected(AgentKind::Codex, None).as_ref()),
        "claude -> codex"
    );
}

/// A fake `claude` whose cmdline detection classifies, run as
/// `/bin/sh <script>` -- same script shape and same ETXTBSY reasoning as
/// `write_fake_claude` in tests/agent_detection.rs. The loop also
/// self-expires, so a test that panics before cleanup cannot leak an
/// immortal polling process.
#[cfg(unix)]
fn spawn_fake_claude(dir: &Path) -> (PathBuf, std::process::Child) {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("claude");
    fs::write(
        &script,
        "#!/bin/sh\n\
             echo running > \"$1\"\n\
             i=0\n\
             while [ -e \"$2\" ] && [ $i -lt 300 ]; do /bin/sleep 0.05; i=$((i+1)); done\n",
    )
    .unwrap();
    fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let ready = dir.join("claude.ready");
    let sentinel = dir.join("claude.keep-running");
    fs::write(&sentinel, b"run").unwrap();
    let child = Command::new("/bin/sh")
        .arg(&script)
        .arg(&ready)
        .arg(&sentinel)
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "fake claude never started");
        thread::sleep(Duration::from_millis(10));
    }
    (sentinel, child)
}

#[test]
#[cfg(unix)]
fn status_bar_names_the_agent_running_in_a_shell_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let (sentinel, mut child) = spawn_fake_claude(dir.path());
    let ctx = status_ctx_for_test(true);
    ctx.record.lock().unwrap().workload_pid = Some(child.id());
    refresh_live_status(&ctx);

    // Full layout: the bar names the agent by the shared engine label --
    // for a shell workload, the agent alone, exactly as `a list` does.
    let full = status_bar_text(&ctx, 256);
    assert!(full.contains("\u{25cf} RUNNING  claude"), "{full:?}");
    // The label outlives most of the bar in the narrow layout, same as the
    // tag.
    let compact = status_bar_text(&ctx, 32);
    assert!(compact.contains("claude"), "{compact:?}");

    fs::remove_file(&sentinel).unwrap();
    child.wait().unwrap();
}

#[test]
#[cfg(unix)]
fn status_bar_does_not_repeat_an_agent_the_engine_already_names() {
    let dir = tempfile::TempDir::new().unwrap();
    let (sentinel, mut child) = spawn_fake_claude(dir.path());
    let ctx = status_ctx_for_test(true);
    {
        let mut record = ctx.record.lock().unwrap();
        record.engine = "claude".to_string();
        record.workload_pid = Some(child.id());
    }
    refresh_live_status(&ctx);

    let full = status_bar_text(&ctx, 256);
    assert!(full.contains("  claude  |  ^b ?"), "{full:?}");
    assert!(!full.contains("claude  claude"), "{full:?}");

    fs::remove_file(&sentinel).unwrap();
    child.wait().unwrap();
}

/// The bar is rendered from the relay and the input thread, so a render
/// must never wait on the worker: the status thread fetches into the
/// cache, and everyone renders from it. A worker that accepts and then
/// says nothing is the stall this guards against.
#[test]
#[cfg(unix)]
fn bar_renders_from_the_cache_without_a_worker_round_trip() {
    let dir = tempfile::TempDir::new().unwrap();
    let socket = dir.path().join("worker.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let connections = || {
        let mut count = 0;
        while listener.accept().is_ok() {
            count += 1;
        }
        count
    };
    let ctx = status_ctx_for_test(true);
    ctx.record.lock().unwrap().socket_path = socket;

    assert!(live_status_is_stale(&ctx), "an empty cache is stale");
    refresh_live_status(&ctx);
    assert_eq!(connections(), 1, "the refresh is the one round-trip");
    assert!(!live_status_is_stale(&ctx));

    for cols in [40usize, 80, 256] {
        status_bar_text(&ctx, cols);
    }
    status_bar_render(&ctx);
    assert_eq!(connections(), 0, "a render must not talk to the worker");

    // A switch swaps the record: the old session's facts are not the new
    // session's, so the cache reads as stale and renders as empty.
    ctx.record.lock().unwrap().id = Uuid::new_v4();
    assert!(live_status_is_stale(&ctx));
    let switched = ctx.record.lock().unwrap().id;
    assert!(cached_live_status(&ctx, switched).session.is_none());
}

#[test]
fn spinner_frame_animates_only_a_reported_running_state() {
    // `running` sourced from `reported` is the one combination that means
    // "the agent said it is working right now" (a fresh state-report push)
    // -- the only one the spinner may run for. `running` sourced from
    // `activity` is deliberately absent: it is a PTY-recency guess that
    // also fires while the user types at a prompt, and for records with no
    // activity sample at all.
    for t in [0, 123_456_789] {
        assert!(
            spinner_frame("running", "reported", t).is_some(),
            "a reported running state should animate"
        );
    }
    // Everything else stays on `state_glyph`'s static glyph -- the bar
    // must be motionless for an idle, waiting, or dead session, which is
    // the "only when it's running" half of the feature. The same word
    // from the activity heuristic must not animate either.
    for (state, source) in [
        ("running", "activity"),
        ("running", "lifecycle"),
        ("waiting", "reported"),
        ("idle", "reported"),
        ("idle", "activity"),
        ("starting", "lifecycle"),
        ("exiting", "lifecycle"),
        ("broken", "lifecycle"),
        ("exited", "lifecycle"),
        ("failed", "lifecycle"),
    ] {
        assert_eq!(
            spinner_frame(state, source, 0),
            None,
            "{state}/{source} must not animate"
        );
        assert_eq!(
            spinner_frame(state, source, 123_456_789),
            None,
            "{state}/{source} must not animate"
        );
    }
}

#[test]
fn spinner_frame_is_a_pure_function_of_the_wall_clock() {
    // The status thread, the frame loop's pending flush, and the input
    // thread's flash redraw all render the bar independently; they must
    // agree on the frame within one SPINNER_FRAME_MS window without any
    // shared counter state.
    let base = 1_000_100; // not a multiple of SPINNER_FRAME_MS
    let window = base / SPINNER_FRAME_MS;
    assert_eq!(
        spinner_frame("running", "reported", base),
        Some(SPINNER_FRAMES[(window as usize) % SPINNER_FRAMES.len()])
    );
    // Both ends of the same window land on the same frame...
    assert_eq!(
        spinner_frame("running", "reported", window * SPINNER_FRAME_MS),
        spinner_frame(
            "running",
            "reported",
            window * SPINNER_FRAME_MS + SPINNER_FRAME_MS - 1
        )
    );
    // ...and one full revolution later the frame wraps back around.
    assert_eq!(
        spinner_frame("running", "reported", base),
        spinner_frame(
            "running",
            "reported",
            base + SPINNER_FRAME_MS * SPINNER_FRAMES.len() as u64
        )
    );
}

#[test]
fn state_derivation_sees_the_worker_s_fresh_push_not_the_attach_snapshot() {
    let ctx = status_ctx_for_test(true);
    let now = now_ms();
    let record = {
        let mut record = ctx.record.lock().unwrap().clone();
        record.reported_state = Some("working".to_string());
        // A push from a minute before attach: stale now, so the
        // snapshot alone must not read as working.
        record.reported_state_at_ms = Some(now.saturating_sub(60_000));
        record
    };
    // No Status answer (worker briefly unreachable): snapshot stands.
    // The push is stale, so the word is only ever an activity guess --
    // for this occupied shell (no PTY sample at all) the heuristic's
    // just-started arm says `running` (activity), never a reported fact.
    assert_eq!(
        session_ui_state(&overlay_reported_state(&record, None), now).0,
        "running"
    );
    // The worker's live copy says the agent started working *after*
    // attach -- the case the spinner exists for.
    let raw = serde_json::json!({"reported_state": "working", "reported_state_at_ms": now});
    assert_eq!(
        session_ui_state(&overlay_reported_state(&record, Some(&raw)), now).0,
        "running"
    );
    // An older worker that omits the fields leaves the snapshot alone.
    let overlay = overlay_reported_state(&record, Some(&serde_json::json!({"cgroup": {}})));
    assert_eq!(overlay.reported_state.as_deref(), Some("working"));
    assert_eq!(
        overlay.reported_state_at_ms,
        Some(now.saturating_sub(60_000))
    );
}

#[test]
fn status_bar_spins_only_while_the_agent_is_working() {
    let ctx = status_ctx_for_test(true);
    let now = now_ms();
    {
        let mut record = ctx.record.lock().unwrap();
        record.reported_state = Some("working".to_string());
        record.reported_state_at_ms = Some(now);
    }
    let full = status_bar_text(&ctx, 256);
    assert!(full.contains(" RUNNING"), "{full:?}");
    assert!(
        full.chars().any(|c| SPINNER_FRAMES.contains(&c)),
        "a working session's bar should carry a spinner frame: {full:?}"
    );
    assert!(
        !full.contains('\u{25cf}'),
        "the static dot must yield to the spinner: {full:?}"
    );

    // Once the push goes stale the occupied shell falls back to the
    // activity-derived word (`running` again, but sourced from
    // `activity`: no PTY sample at all, so the heuristic's just-started
    // arm) -- the bar freezes back to the static dot, no motion. Only a
    // *reported* running state may spin.
    {
        let mut record = ctx.record.lock().unwrap();
        record.reported_state_at_ms = Some(now.saturating_sub(8_001));
    }
    let full = status_bar_text(&ctx, 256);
    assert!(
        full.contains("\u{25cf} RUNNING"),
        "a stale push falls back to the static glyph: {full:?}"
    );
    assert!(
        !full.chars().any(|c| SPINNER_FRAMES.contains(&c)),
        "no spinner may survive the stale push: {full:?}"
    );
}

#[test]
fn status_padding_uses_display_cells_and_preserves_graphemes() {
    let combining = "e\u{301}";
    let emoji = "👩‍💻";

    assert_eq!(pad_or_truncate("界x", 1), " ");
    assert_eq!(pad_or_truncate("界x", 2), "界");
    assert_eq!(pad_or_truncate("界x", 3), "界x");
    assert_eq!(pad_or_truncate(&format!("{combining}x"), 1), combining);
    assert_eq!(pad_or_truncate(&format!("{emoji}x"), 2), emoji);

    for (text, cols) in [("界x", 4), (combining, 3), (emoji, 5)] {
        let rendered = pad_or_truncate(text, cols);
        assert_eq!(terminal_display_width(&rendered), cols, "{rendered:?}");
    }
}

#[test]
fn terminal_reset_disables_every_snapshot_input_mode_variant() {
    let mouse_modes: &[&[u8]] = &[b"\x1b[?9h", b"\x1b[?1000h", b"\x1b[?1002h", b"\x1b[?1003h"];
    let mouse_encodings: &[&[u8]] = &[b"\x1b[?1005h", b"\x1b[?1006h"];

    for mode in mouse_modes {
        for encoding in mouse_encodings {
            let mut parser = vt100::Parser::new(24, 80, 0);
            parser.process(b"\x1b[?1049h\x1b=\x1b[?1h\x1b[?2004h\x1b[?25l");
            parser.process(mode);
            parser.process(encoding);
            parser.process(TERMINAL_RESET_SEQUENCE);

            let screen = parser.screen();
            assert!(!screen.alternate_screen());
            assert!(!screen.application_keypad());
            assert!(!screen.application_cursor());
            assert!(!screen.bracketed_paste());
            assert_eq!(screen.mouse_protocol_mode(), vt100::MouseProtocolMode::None);
            assert_eq!(
                screen.mouse_protocol_encoding(),
                vt100::MouseProtocolEncoding::Default
            );
            assert!(!screen.hide_cursor());
        }
    }
}

/// A switch resets the outgoing session's input modes but must leave the
/// two host modes alone: `?1049l` is stripped by the alt-screen hold, but
/// `?1007h` is not, and writing the full detach sequence between sessions
/// re-enabled `alternateScroll` -- the wheel typing arrow keys into the
/// agent -- for the rest of the attach whenever the client did not hold
/// the mouse.
#[cfg(unix)]
#[test]
fn switch_reset_keeps_the_hosts_own_modes() {
    assert!(
        TERMINAL_RESET_SEQUENCE.starts_with(ATTACH_ALT_SCREEN_EXIT),
        "the switch sequence is derived as the detach sequence's tail"
    );
    let _fd1 = FD1_GUARD.lock().unwrap_or_else(PoisonError::into_inner);
    let ctx = status_ctx_for_test(true);
    let pipe = StdoutToPipe::new();
    feed_and_write(&ctx.stdout, &ctx.screen, SWITCH_RESET_SEQUENCE, b"", None).unwrap();
    let text = String::from_utf8_lossy(&pipe.take()).into_owned();
    assert!(
        !text.contains("\x1b[?1007h") && !text.contains("\x1b[?1049l"),
        "a switch must not touch the host's alt-screen hold or alternateScroll: {text:?}"
    );
    assert!(
        text.contains("\x1b[?1000l") && text.contains("\x1b[?2004l") && text.contains("\x1b[2J"),
        "a switch must still reset the outgoing session's input modes and screen: {text:?}"
    );
}

fn sample_groups() -> Vec<(PathBuf, Vec<SessionRecord>)> {
    let ws_a = "/ws/a";
    let ws_b = "/ws/b";
    let mut a1 = mk_record(ws_a, "main", Phase::Running);
    let mut a2 = mk_record(ws_a, "review", Phase::Running);
    let mut a3 = mk_record(ws_a, "dead", Phase::Exited);
    a1.worker_pid = Some(std::process::id());
    a2.worker_pid = Some(std::process::id());
    a3.worker_pid = None; // exited, unattachable regardless
    let b1 = mk_record(ws_b, "only", Phase::Running);
    vec![
        (PathBuf::from(ws_a), vec![a1, a2, a3]),
        (PathBuf::from(ws_b), vec![b1]),
    ]
}

#[test]
fn sibling_elisions_count_what_they_hide() {
    let labels: Vec<String> = vec![
        "1:main*".to_string(),
        "2:review".to_string(),
        "3:build(broken)".to_string(),
    ];
    assert_eq!(
        sibling_elisions(&labels),
        vec![
            "1:main* 2:review 3:build(broken)",
            "1:main* 2:review +1",
            "1:main* +2",
            "+3",
        ]
    );
    // A single-session workspace has no segment at any width.
    assert_eq!(sibling_elisions(&[]), vec![""]);
}

#[test]
fn git_branch_detection_reads_head_in_all_its_shapes() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let cwd = repo.join("deep/nested");
    fs::create_dir_all(&cwd).unwrap();
    // No .git anywhere up the tree: no branch, and no panic on the walk.
    assert_eq!(git_head_branch(&cwd), None);

    // Ordinary work tree: .git/HEAD names the branch, found from any depth.
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/one\n").unwrap();
    assert_eq!(git_head_branch(&cwd).as_deref(), Some("feature/one"));

    // Unborn branch: HEAD names the branch that will be created.
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(git_head_branch(&cwd).as_deref(), Some("main"));

    // Detached HEAD: the abbreviated object name, as `git log --oneline`.
    fs::write(
        repo.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    assert_eq!(git_head_branch(&cwd).as_deref(), Some("0123456"));

    // Linked work tree: a `gitdir:` pointer file with an absolute target.
    let real = dir.path().join("real/.git");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("HEAD"), "ref: refs/heads/wt\n").unwrap();
    fs::remove_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
    assert_eq!(git_head_branch(&cwd).as_deref(), Some("wt"));

    // Same pointer shape, relative target -- resolved against the `.git`
    // file's directory, the rule git itself applies.
    fs::write(repo.join(".git"), "gitdir: ../real/.git\n").unwrap();
    assert_eq!(git_head_branch(&cwd).as_deref(), Some("wt"));

    // A `.git` that exists but cannot answer is the repository boundary:
    // the walk stops there instead of reporting an outer repo a nested
    // checkout shadows. `repo/.git` above is a pointer file, so a bare
    // `.git` directory one level down must shadow it entirely.
    let inner = repo.join("inner");
    let nested_cwd = inner.join("x");
    fs::create_dir_all(inner.join(".git")).unwrap();
    fs::create_dir_all(&nested_cwd).unwrap();
    assert_eq!(git_head_branch(&nested_cwd), None);
}

#[test]
fn a_long_branch_name_is_clipped_not_crowding() {
    assert_eq!(git_branch_segment(None), "");
    assert_eq!(git_branch_segment(Some("main")), "  \u{2387} main");
    let long = "release/2026.09.13/long-branch-name";
    assert!(long.chars().count() > BRANCH_DISPLAY_MAX);
    let segment = git_branch_segment(Some(long));
    assert!(segment.ends_with('\u{2026}'), "{segment:?}");
    assert_eq!(
        terminal_display_width(&segment),
        "  \u{2387} ".chars().count() + BRANCH_DISPLAY_MAX,
        "{segment:?}"
    );
}

#[test]
fn status_bar_shows_the_sessions_git_branch() {
    let dir = tempfile::TempDir::new().unwrap();
    let cwd = dir.path().join("deep");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let ctx = status_ctx_for_test(true);
    ctx.record.lock().unwrap().cwd = cwd;
    refresh_live_status(&ctx);

    // The branch rides the identity segment, directly after the tag.
    let full = status_bar_text(&ctx, 256);
    assert!(
        full.starts_with("/ws/status-bar-test:t  \u{2387} main  "),
        "{full:?}"
    );
    // Same fact survives the compact layout.
    let compact = status_bar_text(&ctx, 48);
    assert!(compact.contains("\u{2387} main"), "{compact:?}");

    // Outside a repository the segment is absent, not a placeholder.
    let ctx = status_ctx_for_test(true);
    refresh_live_status(&ctx);
    assert!(!status_bar_text(&ctx, 256).contains('\u{2387}'));
}

/// The redesign's core property: a workspace whose session list is too
/// wide for the terminal squeezes the *list* -- down to entries plus a
/// `+N` count -- instead of stepping the whole bar down a layout and
/// crowding the workspace name (and memory, and eventually the tag) off
/// the row. At the old behavior this exact width renders the tag-only
/// medium layout with the complete list; now it renders the full layout
/// with the list elided.
#[test]
fn status_bar_elides_siblings_instead_of_dropping_layouts() {
    let ctx = status_ctx_for_test(true);
    let session = ctx.record.lock().unwrap().id;
    *ctx.live.lock().unwrap() = LiveStatus {
        session: Some(session),
        raw: None,
        agent: None,
        siblings: vec![
            "1:main*".to_string(),
            "2:review".to_string(),
            "3:build(broken)".to_string(),
            "4:spike".to_string(),
            "5:docs".to_string(),
        ],
        branch: Some("main".to_string()),
        fetched_at: Some(Instant::now()),
    };

    // Plenty of room: everything, complete list included.
    let wide = status_bar_text(&ctx, 256);
    assert!(
        wide.contains("1:main* 2:review 3:build(broken) 4:spike 5:docs"),
        "{wide:?}"
    );
    assert!(wide.contains("\u{2387} main"), "{wide:?}");

    // Six cells tighter than the complete bar: the whole list no longer
    // fits, but one elision frees four, so the workspace-qualified layout
    // must survive with a count tail rather than falling back to the
    // tag-only one.
    let cols = terminal_display_width(wide.trim_end()) - 6;
    let narrow = status_bar_text(&ctx, cols);
    assert!(
        narrow.starts_with("/ws/status-bar-test:t  \u{2387} main  "),
        "{narrow:?}"
    );
    assert!(narrow.contains("1:main*"), "{narrow:?}");
    assert!(narrow.contains("+2"), "{narrow:?}");
    assert!(!narrow.contains("5:docs"), "{narrow:?}");
    assert!(narrow.contains("\u{25cf} RUNNING"), "{narrow:?}");
    assert!(narrow.contains("^b ?"), "{narrow:?}");
    assert_eq!(terminal_display_width(&narrow), cols, "{narrow:?}");

    // Far narrower still, the ladder degrades as before -- but any
    // rendering that has room for the list shows the hidden count, never
    // a silently truncated prefix.
    let tiny = status_bar_text(&ctx, 24);
    assert!(tiny.contains("^b ?"), "{tiny:?}");
}

/// Regression: the bar is reverse video drawn over whatever SGR pen the
/// workload left set (e.g. `\x1b[41m` from PSReadLine). Both bar paths must
/// reset the pen before `7m`, and the pager must reset before erasing.
#[test]
fn bar_sequences_reset_the_pen_before_reverse() {
    let geom = TermGeom {
        rows: 24,
        cols: 80,
        reserved: true,
    };
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    for seq in [
        status_bar_sequence(geom, "bar", None, b"\x1b[41m\x1b[5;5H"),
        status_bar_sequence(geom, "bar", Some((2, 10)), b""),
        scroll_bar_sequence(geom, "bar"),
    ] {
        let reset = find(&seq, b"\x1b[0m").expect("pen reset present");
        let reverse = find(&seq, b"\x1b[7m").expect("reverse video present");
        assert!(reset < reverse, "reset must precede reverse: {seq:?}");
    }
    let pager = scroll_bar_sequence(geom, "bar");
    let reset = find(&pager, b"\x1b[0m").expect("pager pen reset present");
    let erase = find(&pager, b"\x1b[2K").expect("pager erase present");
    let reverse = find(&pager, b"\x1b[7m").expect("pager reverse video present");
    assert!(reset < erase && erase < reverse, "{pager:?}");
}

#[test]
#[cfg(target_os = "macos")]
fn pgid_containment_is_present_but_limits_are_a_warning() {
    let check = pgid_containment_check();
    assert_eq!(check["available"], true);
    assert_eq!(check["ok"], true);
    assert_eq!(check["severity"], "warning");
    assert_eq!(check["required"], false);
    assert!(check["detail"]
        .as_str()
        .unwrap()
        .contains("unlimited sessions still work"));
    assert!(doctor_checks_ok(&[check]));
}
