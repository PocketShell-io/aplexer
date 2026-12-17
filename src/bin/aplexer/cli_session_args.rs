use super::commands::DEFAULT_HUMAN_TAG;
use super::completions::{
    engine_completions, profile_completions, session_selector_completions, session_tag_completions,
    shortcut_name_completions,
};
use aplexer::DEFAULT_STARTUP_TIMEOUT_MS;
use clap::{Args, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::ffi::OsString;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Args)]
pub(crate) struct QuickAttachArgs {
    /// 1-based index into the workspaces as shown by `a list`.
    pub(crate) workspace_index: usize,
    /// 1-based index into that workspace's sessions (list order), or a
    /// literal tag. Defaults to that workspace's first session.
    #[arg(add = session_tag_completions())]
    pub(crate) session: Option<String>,
}

#[derive(Args)]
pub(crate) struct QuickLaunchArgs {
    /// Usually `[engine [tag]]`; words naming no engine run
    /// as a literal command
    pub(crate) rest: Vec<String>,
    /// Explicit tag, injected by main()'s rewrite of the `a -<tag>`
    /// shorthand (`a -review` -> `quick-launch --tag review`): pin the
    /// session tag while the words still pick engine/command
    /// exactly as they do for bare `a -`. Not advertised as a typed flag;
    /// `a here` accepts it as the typed-out equivalent.
    #[arg(long, value_name = "TAG", hide = true)]
    pub(crate) tag: Option<String>,
}

#[derive(Args)]
pub(crate) struct QuickShortcutArgs {
    /// Configured shortcut name.
    pub(crate) name: String,
}

#[derive(Args)]
pub(crate) struct ShortcutArgs {
    #[command(subcommand)]
    pub(crate) command: Option<ShortcutCommand>,
}

#[derive(Subcommand)]
pub(crate) enum ShortcutCommand {
    /// Add or update a named shortcut to a workspace and session tag.
    Add(ShortcutAddArgs),
    /// List configured shortcuts.
    #[command(visible_alias = "ls")]
    List,
    /// Remove a configured shortcut.
    #[command(visible_alias = "rm")]
    Remove(ShortcutRemoveArgs),
}

#[derive(Args)]
pub(crate) struct ShortcutAddArgs {
    /// Shortcut name (used as `a <name>`).
    pub(crate) name: String,
    /// Workspace directory (defaults to the current directory).
    pub(crate) workspace: Option<PathBuf>,
    /// Session tag inside that workspace (defaults to "main").
    #[arg(long, short = 't', default_value = DEFAULT_HUMAN_TAG)]
    pub(crate) tag: String,
}

#[derive(Args)]
pub(crate) struct ShortcutRemoveArgs {
    /// Shortcut name to remove.
    #[arg(add = shortcut_name_completions())]
    pub(crate) name: String,
}

#[derive(Args)]
pub(crate) struct CompletionsArgs {
    /// Shell to generate a completion script for.
    pub(crate) shell: Shell,
}

#[derive(Args)]
pub(crate) struct WorkerArgs {
    /// Session whose durable record and runtime dirs this worker owns.
    #[arg(long)]
    pub(crate) id: Uuid,
    /// Initial PTY row/col count to open the workload's terminal at,
    /// already reserved-row-adjusted by the spawning client (see
    /// `reserved_rows` in src/bin/aplexer/terminal.rs). Passed only
    /// when the client is about to attach immediately (`a start --attach` /
    /// `a -`), so the workload sees its real, final terminal size from the
    /// very first moment it runs instead of starting at a stale default and
    /// being resized out from under it a moment later -- see the doc comment
    /// on `run_worker`'s `initial_size` parameter for why that race
    /// matters. Both flags must be given together or not at all.
    #[arg(long, requires = "cols")]
    pub(crate) rows: Option<u16>,
    #[arg(long, requires = "rows")]
    pub(crate) cols: Option<u16>,
}

#[derive(Args)]
pub(crate) struct StartArgs {
    /// Workspace directory the session belongs to (default: the current directory)
    #[arg(long, default_value = ".")]
    pub(crate) workspace: PathBuf,
    // The terminal-first default tag is `main`, matching `a here` and `a -`.
    // Resolution of a bare target still falls back to `default` (see
    // `resolve`), so sessions created by older builds stay attachable.
    /// Session name within the workspace
    #[arg(long, default_value = DEFAULT_HUMAN_TAG)]
    pub(crate) tag: String,
    /// Engine id from `a engines`; defaults to the configured default engine, else shell
    #[arg(long, add = engine_completions())]
    pub(crate) engine: Option<String>,
    /// Append `--model <MODEL>` to the engine command, before its skip-permissions flags
    #[arg(long, value_name = "MODEL")]
    pub(crate) model: Option<String>,
    /// Profile id from `a profiles` -- an engine variant (e.g. another account)
    #[arg(long, add = profile_completions())]
    pub(crate) profile: Option<String>,
    /// Working directory for the launched process (default: the workspace)
    #[arg(long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Extra environment variable for the process, KEY=VALUE (repeatable)
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub(crate) env: Vec<String>,
    /// cgroup memory cap for the session, e.g. 512M or 2G
    #[arg(long)]
    pub(crate) memory: Option<String>,
    /// cgroup cap on the number of processes
    #[arg(long)]
    pub(crate) pids: Option<u64>,
    /// cgroup CPU quota per period, in microseconds (with --cpu-period-us)
    #[arg(long)]
    pub(crate) cpu_quota_us: Option<u64>,
    /// Length of the cgroup CPU period, in microseconds
    #[arg(long, default_value_t = 100_000)]
    pub(crate) cpu_period_us: u64,
    /// Output-history bytes kept for `a capture` and attach replay
    #[arg(long)]
    pub(crate) history_bytes: Option<usize>,
    /// Attach to the session as soon as it is up
    #[arg(long)]
    pub(crate) attach: bool,
    /// Give up if the workload has not started after this long
    #[arg(long, default_value_t = DEFAULT_STARTUP_TIMEOUT_MS)]
    pub(crate) startup_timeout_ms: u64,
    /// Hard workload deadline in Unix milliseconds, independent of attached clients
    #[arg(long)]
    pub(crate) deadline_ms: Option<u64>,
    /// Keep the engine's confirmation/sandbox prompts. Default is to append
    /// the engine's skip-permissions argv (`--dangerously-bypass-approvals-
    /// and-sandbox` / `--dangerously-skip-permissions` / `--always-approve`).
    #[arg(long)]
    pub(crate) no_skip_permissions: bool,
    /// When the requested workspace+tag is already held by a live session,
    /// claim the next free `<tag>-2`, `<tag>-3`, … suffix instead of
    /// failing. `a new` implies this; `start` without it keeps the strict
    /// create-by-exact-tag contract.
    #[arg(long)]
    pub(crate) fresh: bool,
    /// Binding label KEY=VALUE, persisted on the session record and surfaced
    /// in list/snapshot/status (repeatable, max 16). Hub marks managed
    /// sessions with `--label hub.managed=true --label hub.session=<id>`
    /// so PocketShell can render "Open in Hub" without calling Hub.
    #[arg(long = "label", value_name = "KEY=VALUE")]
    pub(crate) label: Vec<String>,
    /// With `--`, run this command instead of an engine
    #[arg(last = true, value_name = "COMMAND")]
    pub(crate) command: Vec<OsString>,
}

#[derive(Args)]
pub(crate) struct LaunchArgs {
    #[arg(long, add = engine_completions())]
    pub(crate) engine: Option<String>,
    #[arg(long, add = profile_completions())]
    pub(crate) profile: Option<String>,
    #[arg(long)]
    pub(crate) cwd: Option<PathBuf>,
    /// Suppress the engine's `skip_permissions_argv` (see `EngineConfig`) --
    /// the phone/desktop send this to opt OUT; skip-permissions argv is
    /// appended by default (matches pocketshell's own
    /// `--skip-permissions/--no-skip-permissions` default=True).
    #[arg(long)]
    pub(crate) no_skip_permissions: bool,
}

#[derive(Args, Clone)]
pub(crate) struct TargetArgs {
    #[arg(
        value_name = "SESSION",
        add = session_selector_completions(),
        help = "UUID/prefix, workspace:tag selector, or tag in the current workspace"
    )]
    pub(crate) selector: Option<String>,
    /// Workspace directory to resolve the tag in
    #[arg(long, value_name = "PATH")]
    pub(crate) workspace: Option<PathBuf>,
    /// Tag to resolve in --workspace (or the current workspace)
    #[arg(long, value_name = "TAG", add = session_tag_completions())]
    pub(crate) tag: Option<String>,
}

#[derive(Args, Default)]
pub(crate) struct ListArgs {
    /// Only live sessions
    #[arg(long)]
    pub(crate) running: bool,
    /// Include exited sessions too (the list hides them by default)
    #[arg(long)]
    pub(crate) all: bool,
    /// Order workspaces in `a list` (and the `a N` numbers). Remembered
    /// until you pick another. Time sorts are newest-first.
    #[arg(long, value_enum, value_name = "KEY")]
    pub(crate) sort: Option<ListSort>,
}

/// How `a list` orders workspace groups. Session order *inside* a group
/// stays newest-created-first (`list_records`), matching `Ctrl-b 1-9`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum ListSort {
    /// Alphabetical workspace path.
    #[default]
    Name,
    /// When the newest session in the workspace was created.
    Created,
    /// When a session in the workspace was last attached.
    Accessed,
    /// Most recent agent/PTY activity in the workspace.
    Activity,
}

impl ListSort {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ListSort::Name => "name",
            ListSort::Created => "created",
            ListSort::Accessed => "accessed",
            ListSort::Activity => "activity",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "name" => Some(ListSort::Name),
            "created" => Some(ListSort::Created),
            "accessed" => Some(ListSort::Accessed),
            "activity" => Some(ListSort::Activity),
            _ => None,
        }
    }
}
#[derive(Args)]
pub(crate) struct AttachArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Replay this many history bytes instead of the live screen
    #[arg(long)]
    pub(crate) history_bytes: Option<usize>,
    /// Attach without a client status bar or client key bindings
    #[arg(long)]
    pub(crate) no_status: bool,
    /// Attach even from inside another live aplexer session, rendering it
    /// nested in that session's pane. Normally refused with a hint to
    /// detach and switch instead.
    #[arg(long)]
    pub(crate) force: bool,
}
#[derive(Args)]
pub(crate) struct SendArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Bytes to type into the session
    #[arg(value_name = "TEXT")]
    pub(crate) text: Option<String>,
    /// Read input from stdin; with --enter, submit UTF-8 text like TEXT
    #[arg(long)]
    pub(crate) stdin: bool,
    /// Send literal bytes without agent paste framing (binary/control input)
    #[arg(long, conflicts_with = "hex")]
    pub(crate) raw: bool,
    /// Interpret TEXT as hex and send the decoded bytes
    #[arg(long)]
    pub(crate) hex: bool,
    /// Write text then Enter, and acknowledge the delivery: wait for the
    /// agent's input box to be ready, check the text landed and was
    /// submitted (retrying Enter, or resending text that was dropped), then
    /// wait for the agent to start working. Exit 0 delivered (or not
    /// checkable for this engine), 3 delivered but the agent stayed idle,
    /// 1 failed. `--json` prints the full verdict under `delivery`.
    #[arg(long)]
    pub(crate) enter: bool,
    /// Identity-bound fail-closed submission; never falls back to legacy Send.
    #[arg(long, requires_all = ["enter", "expect_tag", "expect_workspace", "expect_created_at_ms", "idempotency_key", "deadline_ms"], conflicts_with_all = ["raw", "hex", "no_ack", "wait_ack", "ready_timeout", "resends"])]
    pub(crate) strict: bool,
    #[arg(long, requires = "strict")]
    pub(crate) expect_tag: Option<String>,
    #[arg(long, requires = "strict")]
    pub(crate) expect_workspace: Option<PathBuf>,
    /// Birth timestamp from the caller's pinned native identity, never rediscovered.
    #[arg(long, requires = "strict")]
    pub(crate) expect_created_at_ms: Option<u64>,
    #[arg(long, requires = "strict")]
    pub(crate) idempotency_key: Option<Uuid>,
    /// Absolute Unix-millisecond deadline for strict input; never extends on retry.
    #[arg(long, requires = "strict")]
    pub(crate) deadline_ms: Option<u64>,
    /// With --enter: seconds to wait for the agent to start working after
    /// submission (busy indicator, harness `working` report, or transcript
    /// activity). 0 skips the working check
    #[arg(long, value_name = "SECS", default_value_t = 10, requires = "enter")]
    pub(crate) wait_ack: u64,
    /// With --enter: seconds to wait for a booting session's input box to
    /// become ready before pasting (sessions older than 3 minutes get at
    /// most 3s)
    #[arg(long, value_name = "SECS", default_value_t = 30, requires = "enter")]
    pub(crate) ready_timeout: u64,
    /// With --enter: how many times to resend text the input box visibly
    /// dropped
    #[arg(long, value_name = "N", default_value_t = 1, requires = "enter")]
    pub(crate) resends: u32,
    /// With --enter: write text and Enter once without reading the screen
    /// (no readiness wait, retries, or acknowledgement)
    #[arg(long, requires = "enter", conflicts_with_all = ["wait_ack", "ready_timeout", "resends"])]
    pub(crate) no_ack: bool,
}
#[derive(Args)]
pub(crate) struct CaptureArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// How many history bytes to read before removing terminal codes
    /// (default: a recent tail)
    #[arg(long)]
    pub(crate) bytes: Option<usize>,
    /// Preserve the original terminal bytes from history. JSON history
    /// captures also preserve the original bytes.
    #[arg(long, conflicts_with = "screen")]
    pub(crate) raw: bool,
    /// Write the bytes to this file instead of stdout
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,
    /// Capture the rendered current screen (docs/terminal-state-design.md
    /// section 8) instead of history -- a "richer PocketShell
    /// preview" of what the session's screen actually looks like right now,
    /// for a few hundred to a few thousand bytes, rather than an arbitrary
    /// tail of the byte stream. Ignores --bytes.
    #[arg(long)]
    pub(crate) screen: bool,
    /// With --screen, emit plain text (`ScreenTracker::contents()`) instead
    /// of the paintable escape-sequence form.
    #[arg(long, requires = "screen")]
    pub(crate) plain: bool,
    /// With --screen, render the current screen as a standalone SVG
    /// document instead of escape-sequence bytes: a dark-terminal picture
    /// of the session's view (ANSI colors and attributes, cursor, plus the
    /// attach status bar), the shape README screenshots and sharing a
    /// session's look want. Rendered client-side, so it works against any
    /// running worker.
    #[arg(long, requires = "screen", conflicts_with = "plain")]
    pub(crate) svg: bool,
}
#[cfg(unix)]
const DEFAULT_KILL_SIGNAL: &str = "HUP";
#[cfg(windows)]
const DEFAULT_KILL_SIGNAL: &str = "TERM";
#[derive(Args)]
pub(crate) struct KillArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Signal to send first before escalating to SIGKILL after --grace-ms.
    /// Defaults to HUP (session hangup): interactive shells started by
    /// `a start` (e.g. `bash -l`) legitimately ignore SIGTERM when they own
    /// the PTY as an interactive login shell, so a TERM-first default eats
    /// the whole grace and always escalates (benchmark PLAN P0.1). HUP is
    /// the conventional "terminal went away" signal and terminates both
    /// shells and typical agents/servers via the default disposition; pass
    /// --signal TERM explicitly for a graceful TERM-first shutdown.
    ///
    /// Windows has no HUP: the default is TERM, which writes Ctrl-C to the
    /// session's pseudoconsole before the grace-then-KILL escalation.
    #[arg(long, default_value = DEFAULT_KILL_SIGNAL)]
    pub(crate) signal: String,
    /// How long to wait after --signal before escalating to SIGKILL
    #[arg(long, default_value_t = 2_000)]
    pub(crate) grace_ms: u64,
    /// Retain the exited session record and history after verified shutdown.
    #[arg(long)]
    pub(crate) keep_record: bool,
}
#[derive(Args)]
pub(crate) struct ForgetArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Acknowledge that uncontained workload processes may survive.
    #[arg(long, required = true)]
    pub(crate) force: bool,
}
#[derive(Args)]
pub(crate) struct AckArgs {
    /// Acknowledge only the warning for this session: UUID/prefix,
    /// workspace:tag selector, or tag in the current workspace. The
    /// session's record may already be gone -- warnings outlive it.
    /// Omitted: acknowledge every warning.
    #[arg(value_name = "SESSION", add = session_selector_completions())]
    pub(crate) selector: Option<String>,
    /// Workspace directory to resolve the tag in
    #[arg(long, value_name = "PATH")]
    pub(crate) workspace: Option<PathBuf>,
    /// Tag to resolve in --workspace (or the current workspace)
    #[arg(long, value_name = "TAG")]
    pub(crate) tag: Option<String>,
}

#[derive(Args, Default)]
pub(crate) struct WarningsArgs {}

#[derive(Args)]
pub(crate) struct DoctorArgs {
    /// Resolve every flagged engine/profile executable via the current
    /// PATH and pin the absolute path into the config file, so `a start`
    /// works from non-interactive sessions (the app's SSH) where version
    /// managers are not loaded. Stale absolute pins are re-resolved.
    #[arg(long)]
    pub(crate) fix: bool,
}

#[derive(Args)]
pub(crate) struct WatchArgs {
    /// Currently the only supported output mode -- required explicitly
    /// rather than defaulted so a bare `a watch` fails loudly instead of
    /// silently assuming a format that isn't implemented.
    #[arg(long)]
    pub(crate) jsonl: bool,
    /// Also watch shell (non-agent) sessions. Default is agent-only (engine
    /// != "shell"), an explicit scope decision -- see src/watch.rs.
    #[arg(long)]
    pub(crate) all: bool,
    /// Only events for sessions in this workspace
    #[arg(long, value_name = "PATH")]
    pub(crate) workspace: Option<PathBuf>,
}

/// `a handoff` defaults: how much conversation and how many raw PTY bytes
/// the bundle embeds. Fixed per-item caps (event text clip, git entries,
/// mailbox messages) live in `handoff_commands.rs`; these two are the knobs
/// a consumer overrides with `--last`/`--max-bytes`.
pub(crate) const DEFAULT_HANDOFF_TRANSCRIPT_EVENTS: usize = 20;
pub(crate) const DEFAULT_HANDOFF_TAIL_BYTES: usize = 8 * 1024;
/// Hard line cap for any single native-JSONL row the handoff parses: past
/// it the row becomes a truncation marker (the transcript reader's own
/// sentinel), so one huge tool_result cannot balloon the report.
pub(crate) const DEFAULT_HANDOFF_MAX_LINE_BYTES: usize = 64 * 1024;

/// `a handoff [SESSION] [--engine ENGINE --path FILE]` -- one compact,
/// read-only recovery bundle (issue #20): session identity, the live or
/// last-verified agent, a bounded recent conversation with the full-log
/// path and byte cursor, the bounded PTY tail, the rendered screen, git +
/// mailbox pointers, and an explicit completeness/gap report for every
/// evidence source. Another agent (or a human) runs it against a session
/// that died mid-task and recovers without guessing.
#[derive(Args)]
pub(crate) struct HandoffArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Parse FILE as the session's native conversation log instead of
    /// discovering one. Pair with --engine when the session's declared
    /// engine has no transcript family (a shell-hosted zcodex, say). The
    /// same validation `a transcript --path` applies, and like it this
    /// never reads or writes the bind sidecar -- it must work even when
    /// aplexer's state dir is not writable.
    #[arg(long, value_name = "FILE")]
    pub(crate) path: Option<PathBuf>,
    /// Native log format to use with --path (for example, zcodex inside a
    /// shell session). Defaults to the session's declared engine.
    #[arg(long, requires = "path", value_name = "ENGINE")]
    pub(crate) engine: Option<String>,
    /// How many recent transcript events the bundle embeds. The rest of the
    /// log stays at the reported path, pageable with `a transcript`.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_HANDOFF_TRANSCRIPT_EVENTS)]
    pub(crate) last: usize,
    /// Byte cap for the embedded PTY tail and screen text (each capped
    /// separately).
    #[arg(long, value_name = "BYTES", default_value_t = DEFAULT_HANDOFF_TAIL_BYTES)]
    pub(crate) max_bytes: usize,
}

/// `a transcript` -- parse a session's native engine conversation log into
/// heru UnifiedEvent JSONL for PocketShell (and `a transcript --follow`).
/// See src/agent_events.rs.
#[derive(Args)]
pub(crate) struct TranscriptArgs {
    #[command(flatten)]
    pub(crate) target: TargetArgs,
    /// Parse FILE as the native conversation log instead of locating one or
    /// using the session's saved transcript binding. Repeat for later reads.
    #[arg(long, value_name = "FILE")]
    pub(crate) path: Option<PathBuf>,
    /// Native log format to use with --path (for example, zcodex inside a
    /// shell session). Defaults to the session's declared engine.
    #[arg(long, requires = "path", value_name = "ENGINE")]
    pub(crate) engine: Option<String>,
    /// Only the last N events after `--kind` / `--after` / `--before`
    /// filtering. PocketShell's initial conversation pane is `--last 50`
    /// (or `--last 5` for a compact peek).
    #[arg(long, value_name = "N")]
    pub(crate) last: Option<usize>,
    /// Filter to one UnifiedEvent kind (message, tool_call, tool_result, error, usage)
    /// before applying --last/--after/--before.
    #[arg(long)]
    pub(crate) kind: Option<String>,
    /// Events with sequence > N. Catch-up / follow-resume cursor: PocketShell
    /// stores the last sequence it rendered and asks for everything after.
    #[arg(long, value_name = "SEQ")]
    pub(crate) after: Option<u64>,
    /// Events with sequence < N. Older page: combine with `--last` to walk
    /// backward (`--before 12 --last 20`).
    #[arg(long, value_name = "SEQ")]
    pub(crate) before: Option<u64>,
    /// After emitting the current page, keep watching the native log and
    /// print new events as the agent writes them (`tail -f` of parsed
    /// UnifiedEvent JSONL). Implies a long-lived stdout stream; Ctrl-C
    /// to stop. Combine with `--after` / `--last` for the initial page.
    #[arg(long)]
    pub(crate) follow: bool,
    /// Replace any native JSONL line longer than N bytes with a truncation
    /// marker before parsing, so one huge tool_result cannot balloon the
    /// read (PocketShell `agent-log --max-line-bytes`).
    #[arg(long, value_name = "N")]
    pub(crate) max_line_bytes: Option<usize>,
}

#[derive(Args)]
pub(crate) struct RenameArgs {
    /// Session to retag: UUID/prefix, workspace:tag, or tag in the current
    /// workspace. Omitted (with --tag given) renames the session this
    /// command runs inside, via APLEXER_SESSION_ID.
    #[arg(value_name = "SESSION", add = session_selector_completions())]
    pub(crate) selector: Option<String>,
    /// Workspace directory to resolve the selector in
    #[arg(long, value_name = "PATH")]
    pub(crate) workspace: Option<PathBuf>,
    /// New tag for the session
    #[arg(long, value_name = "TAG")]
    pub(crate) tag: Option<String>,
}

#[derive(Args)]
pub(crate) struct AgentArgs {
    /// Session to update: UUID/prefix, workspace:tag, or tag in the current
    /// workspace. Omitted (with AGENT given, or for the read-only form)
    /// means the session this command runs inside, via APLEXER_SESSION_ID.
    #[arg(value_name = "SESSION", add = session_selector_completions())]
    pub(crate) selector: Option<String>,
    /// Agent to pin: an agent name (`claude`, `codex`, `opencode`, `grok`)
    /// or a configured variation token (`zcodex`, a profile id, an engine
    /// id, a command basename). While pinned, every surface reports this
    /// agent instead of walking the workload process tree -- the walk
    /// cannot tell a switched-to agent from the switched-away one it still
    /// finds first.
    #[arg(value_name = "AGENT")]
    pub(crate) agent: Option<String>,
    /// Unpin: report live detection again
    #[arg(long, conflicts_with = "agent")]
    pub(crate) clear: bool,
}

#[derive(Args)]
pub(crate) struct StateReportArgs {
    /// idle: the agent finished its turn and is resting, nothing
    /// outstanding. waiting: blocked on a prompt/question and needs the
    /// user. working: actively producing/thinking. Matches PocketShell's
    /// SessionAgentState vocabulary (Idle/WaitingForInput/Working) one for
    /// one -- see SessionAgentState.kt in the pocketshell repo.
    /// gated-idle: Claude Stop hook mode -- the engine's own payload
    /// decides idle vs working (see `cmd_state_report`); never sent as a
    /// wire state itself.
    pub(crate) state: ReportedState,
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub(crate) enum ReportedState {
    Idle,
    Waiting,
    Working,
    /// Not a wire state: Claude's gated Stop mode (`gated-idle`). The CLI
    /// reads the engine's hook payload on stdin and reports `idle` or
    /// `working` from its `background_tasks` registry -- see
    /// `cmd_state_report` and `hooks::CLAUDE_EVENTS`. The alias accepts the
    /// kebab spelling the wiring tables and `as_str` emit (and that
    /// already-deployed hook configs carry) next to the derive's snake_case
    /// canonical name; without it the real Stop hook exited 2 in clap
    /// before the gated decision ever ran -- see `wiring_parse_tests`.
    #[value(alias = "gated-idle")]
    GatedIdle,
}

impl ReportedState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ReportedState::Idle => "idle",
            ReportedState::Waiting => "waiting",
            ReportedState::Working => "working",
            ReportedState::GatedIdle => "gated-idle",
        }
    }
}

#[derive(Args)]
pub(crate) struct InitArgs {
    /// Only check whether hooks are installed; print the per-engine status
    /// and exit 0 when fully initialized, 1 otherwise. No files are
    /// touched. With `--json` this is the machine contract for automation:
    /// `a init --check --json` reports `{"initialized": bool, ...}`.
    /// The check covers the shell-prompt block too (missing rc files
    /// count as satisfied); per-shell detail rides an additive `"prompt"`
    /// array in the JSON.
    #[arg(long)]
    pub(crate) check: bool,
    /// Remove aplexer's `state-report` hooks instead of installing them.
    /// Only hook entries containing `state-report` and our generated files
    /// are removed; everything else is left alone. Also removes the
    /// shell-prompt block from managed rc files.
    #[arg(long)]
    pub(crate) uninstall: bool,
    /// Only act on one engine: claude, codex, zcodex (shares codex's
    /// CODEX_HOME config), grok, gemini, or opencode. Default: all engines.
    /// With `--engine` the shell-prompt block is left alone entirely.
    #[arg(long, value_name = "ENGINE", add = engine_completions())]
    pub(crate) engine: Option<String>,
}

// -- Inter-agent messaging (docs/inter-agent-messaging-design.md, section 7) --
