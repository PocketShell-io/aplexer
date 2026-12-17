#[allow(dead_code)]
#[path = "support/workload.rs"]
mod workload;

use aplexer::{atomic_write_json, Limits, Paths, Phase, SessionRecord, SCHEMA_VERSION};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;

struct Harness {
    runtime: TempDir,
    state: TempDir,
    config: PathBuf,
    workspace: TempDir,
}

impl Harness {
    fn new() -> Self {
        let runtime = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let config = state.path().join("config.toml");
        let workspace = TempDir::new().unwrap();
        Self {
            runtime,
            state,
            config,
            workspace,
        }
    }

    fn paths(&self) -> Paths {
        Paths {
            runtime_root: self.runtime.path().to_path_buf(),
            state_root: self.state.path().to_path_buf(),
            config_file: self.config.clone(),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aplexer"));
        command
            .env("APLEXER_RUNTIME_DIR", self.runtime.path())
            .env("APLEXER_STATE_DIR", self.state.path())
            .env("APLEXER_CONFIG", &self.config);
        command
    }

    fn record(&self, phase: Phase, worker_pid: Option<u32>, history: &[u8]) -> SessionRecord {
        let paths = self.paths();
        paths.ensure().unwrap();
        let id = Uuid::now_v7();
        let record = SessionRecord {
            parent_session: None,
            schema_version: SCHEMA_VERSION,
            id,
            workspace: aplexer::canonical_workspace(self.workspace.path()).unwrap(),
            tag: format!("capture-{id}"),
            engine: "shell".into(),
            profile: None,
            command: vec![workload::shell_program().into()],
            cwd: self.workspace.path().to_path_buf(),
            env: BTreeMap::new(),
            env_unset: Vec::new(),
            limits: Limits::default(),
            history_bytes: 4096,
            deadline_ms: None,
            deadline_exceeded: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_ms: None,
            last_accessed_ms: None,
            reported_state: None,
            reported_state_at_ms: None,
            reported_state_event_ms: None,
            reported_state_engine_session_id: None,
            agent_override: None,
            phase,
            worker_pid,
            workload_pid: None,
            worker_cgroup: None,
            workload_cgroup: None,
            containment_cgroup: None,
            containment_cgroup_identity: None,
            containment_empty: None,
            labels: Default::default(),
            socket_path: paths.socket(id),
            history_path: paths.history(id),
            exit: None,
            error: None,
        };
        std::fs::create_dir_all(paths.state_session(id)).unwrap();
        std::fs::write(&record.history_path, history).unwrap();
        atomic_write_json(&paths.record(id), &record).unwrap();
        record
    }

    fn capture(&self, record: &SessionRecord) -> std::process::Output {
        self.command()
            .args(["capture", &record.id.to_string()])
            .output()
            .unwrap()
    }

    fn capture_json(&self, record: &SessionRecord) -> std::process::Output {
        self.command()
            .args(["--json", "capture", &record.id.to_string()])
            .output()
            .unwrap()
    }
}

#[test]
fn live_worker_rpc_failure_does_not_return_stale_history() {
    let harness = Harness::new();
    let record = harness.record(
        Phase::Running,
        Some(std::process::id()),
        b"stale-history-must-not-escape",
    );

    let output = harness.capture(&record);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to return potentially stale persisted history"),
        "{stderr}"
    );
    assert!(stderr.contains("connect"), "{stderr}");
}

#[test]
fn persisted_history_remains_available_for_terminal_and_dead_workers() {
    let harness = Harness::new();
    for (phase, label) in [(Phase::Exited, "terminal"), (Phase::Running, "dead")] {
        let history = format!("{label}-history");
        let record = harness.record(phase, None, history.as_bytes());
        let output = harness.capture(&record);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, history.as_bytes());
    }
}

#[test]
fn history_capture_strips_terminal_codes_and_raw_capture_preserves_them() {
    let harness = Harness::new();
    let mut history = b"\x1b[31mhello, ".to_vec();
    history.extend_from_slice("世界".as_bytes());
    history.extend_from_slice(
        b"\x1b[0m\r\n\x1b]0;window title\x07progress\t1%\rprogress\t2%\x1bPignored\x1b\\",
    );
    history.extend_from_slice(b"\x1b[3;1Hnext\x1b[2Cline");
    for _ in 0..64 {
        history.extend_from_slice(b"\x1b[?2026h\x1b[23;3H\x1b[?2026l");
    }
    let record = harness.record(Phase::Exited, None, &history);

    let output = harness.capture(&record);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        output.stdout,
        "hello, 世界\r\nprogress\t1%\nprogress\t2%\nnext line".as_bytes()
    );

    let raw = harness
        .command()
        .args(["capture", &record.id.to_string(), "--raw"])
        .output()
        .unwrap();
    assert!(raw.status.success(), "{raw:?}");
    assert_eq!(raw.stdout, history);
}

#[test]
fn history_capture_explains_a_control_only_tail() {
    let harness = Harness::new();
    let record = harness.record(Phase::Exited, None, b"visible\r\n\x1b[?25h");
    let output = harness
        .command()
        .args(["capture", &record.id.to_string(), "--bytes", "6"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("No readable text"));
}

#[test]
fn json_capture_base64_preserves_arbitrary_bytes_without_lossy_utf8() {
    let harness = Harness::new();
    let record = harness.record(Phase::Exited, None, &[0x00, 0xff, b'A', 0x80]);

    let output = harness.capture_json(&record);
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["id"], record.id.to_string());
    assert_eq!(value["bytes"], 4);
    assert_eq!(value["encoding"], "base64");
    assert_eq!(value["data"], "AP9BgA==");
    assert!(value.get("utf8").is_none(), "{value}");
}

#[test]
fn json_capture_keeps_exact_utf8_as_an_optional_convenience() {
    let harness = Harness::new();
    let record = harness.record(Phase::Exited, None, "hello, 世界\n".as_bytes());

    let output = harness.capture_json(&record);
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["encoding"], "base64");
    assert_eq!(value["data"], "aGVsbG8sIOS4lueVjAo=");
    assert_eq!(value["utf8"], "hello, 世界\n");
}

#[test]
fn screen_svg_capture_renders_a_live_session() {
    let harness = Harness::new();
    let workspace = TempDir::new().unwrap();
    let shell: &[&str] = if cfg!(windows) {
        &["cmd.exe"]
    } else {
        &["/bin/bash", "--norc"]
    };
    let start = harness
        .command()
        .args([
            "--json",
            "start",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--tag",
            "svgtest",
            "--",
        ])
        .args(shell)
        .output()
        .unwrap();
    assert!(start.status.success(), "{start:?}");
    let record: Value = serde_json::from_slice(&start.stdout).unwrap();
    let id = record["id"].as_str().unwrap().to_string();

    // Give the shell a beat to draw its prompt, then capture the screen
    // as SVG (client-side rendering -- no worker upgrade needed).
    thread::sleep(Duration::from_millis(800));
    let svg = harness
        .command()
        .args(["capture", &id, "--screen", "--svg"])
        .output()
        .unwrap();
    let _ = harness.command().args(["kill", &id]).output();
    assert!(svg.status.success(), "{svg:?}");
    let text = String::from_utf8(svg.stdout).unwrap();
    assert!(text.starts_with("<svg"), "{text}");
    assert!(text.contains("</svg>"), "{text}");
    // The status bar names the session, the grid carries the drawn prompt.
    assert!(text.contains("svgtest"), "{text}");
    assert!(text.contains("font-family"), "{text}");
}
