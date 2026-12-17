<div align="center">

<img src="docs/icon.svg" alt="aplexer icon" width="128" />

# aplexer

**Durable PTY sessions for coding agents - no daemon required.**

Run `claude`, `codex`, `agy` (Antigravity), a plain shell, or any command. Sessions
keep running when you detach, survive a dropped connection, and stay
addressable by *project* and *name* from any terminal.

[![PyPI](https://img.shields.io/pypi/v/aplexer)](https://pypi.org/project/aplexer/)
[![Python](https://img.shields.io/badge/python-3.11%2B-blue)](https://pypi.org/project/aplexer/)
[![CI](https://github.com/PocketShell-io/aplexer/actions/workflows/ci.yml/badge.svg)](https://github.com/PocketShell-io/aplexer/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux_%7C_macOS_%7C_Windows-blue)](#requirements)

![a list: sessions grouped by workspace, with each session's engine, state, age, and live process/CPU usage](docs/screenshots/list.svg)

</div>

See [SCOPE.md](SCOPE.md) for ownership and product boundaries.

aplexer is a Linux-native, agent-aware alternative to tmux, with native
ports for macOS and Windows. Instead of
numbered panes on one server, you get one lightweight worker per session,
each with its own PTY, socket, and scrollback history. Sessions are grouped
by the directory they run in (the **workspace**) and named with a **tag**
you pick. You can cap them with cgroup-v2 resource limits, drive them
programmatically (`send`, `capture`, a Python client), and let them talk to
each other.

## Why aplexer

Five things it does differently:

- **Sessions outlive your terminal.** Detach, close the laptop, SSH back in
  from elsewhere - the workload is still there, scrollback intact.
- **Nothing to babysit.** No daemon, no server process. A worker exists only
  while its session does.
- **Built for agents, not just shells.** Sessions know which engine they run,
  report *working / waiting / idle* state via agent hooks, and can message
  sibling sessions in the same workspace.
- **Human *and* machine friendly.** Every command takes `--json`, and
  selectors like `myrepo:review` work the same for you and your scripts.
- **Optional resource isolation.** Give a runaway agent a 2 GB memory cap and
  a process limit with two flags.

## Requirements

You need:

- Linux (x86_64 or aarch64), macOS 11+ (x86_64 or arm64), or Windows 10
  1809+ (see the Windows section below)
- On Linux, the session state filesystem (`APLEXER_STATE_DIR`) must support
  Linux `RENAME_EXCHANGE`; startup checks this before launching a workload
  (macOS uses `renameatx_np(RENAME_SWAP)` with a plain-`rename` fallback)
- Python 3.11+ for the pip install (the binaries are precompiled)
- Optional: on Linux, a systemd user session with cgroup-v2 delegation
  for `--memory` / `--pids` / `--cpu-*` limits - everything else works
  without it. Capped launches fail closed on macOS and Windows: containment
  there is process-group / Job-Object based, with no resource-limit backend

## Install

The package is on PyPI:

```bash
python -m pip install aplexer
```

That gives you three things:

| What | Where you'll see it |
|---|---|
| the `a` command | your everyday interface |
| the `aplexer` binary | one executable serving both roles: `a` is an alias for it, and the same file is the background worker behind each session |
| the `aplexer` Python package | `from aplexer import Client` |

<details>
<summary><strong>Install from source</strong> (Rust 1.85+)</summary>

```bash
git clone https://github.com/PocketShell-io/aplexer
cd aplexer
scripts/install.sh   # builds --release, installs to ~/.local/bin
```

The script installs one real binary, `aplexer`, and creates the `a` command
as a symlink to it (never a copy), so the two names cannot drift apart and
upgrading is a single-file operation. It also replaces a stale regular-file
`a` left behind by an older copy-based install. Pass a directory to install
somewhere else: `scripts/install.sh ~/.cargo/bin`.

</details>

<details>
<summary><strong>Shell completions</strong></summary>

```bash
# bash: static script, or `source <(COMPLETE=bash a)` for live completions
a completions bash > ~/.local/share/bash-completion/completions/a

# zsh: restart the shell afterwards so compinit picks it up
a completions zsh > "${fpath[1]}/_a"

# fish
a completions fish > ~/.config/fish/completions/a.fish
```

</details>

## Quick start

Three commands cover the whole loop:

```bash
# 1. Start a session in the current directory (a shell, tagged "main")
a start

# 2. See every session, grouped by workspace
a list

# 3. Attach to it
a attach main
```

While attached, press **`Ctrl-b` then `d`** to detach - whatever was running
keeps running. That's the whole loop.

You can skip step 1 entirely. `a -` (read it as *"here"*) creates a session
on the spot and attaches to it, or attaches if one already exists. Close your
terminal, reopen it later, run `a -` again - you're back where you left off.

## Everyday shortcuts

aplexer's most common moves are one or two words long:

```bash
a                 # sessions at a glance (same as `a list`)
a -               # create-or-attach session "main" right here
a -review         # create-or-attach a session tagged "review" right here
a - codex review  # create-or-attach codex, tagged "review"

a 2               # attach to workspace #2 from `a list`
a 2 review        # attach to "review" in workspace #2
a open review     # attach by tag in the current workspace

a new             # always a fresh session here, attached
a new --engine codex --tag refactor
```

`a list` looks like this:

```text
[1] ~/git/demo-api  ← here  3 active · 1 needs you · 90% cpu
├─  1  build   shell        ● running         9m ago  2p
├─  2  review  claude       ! waiting   !     just now  2p
└─  3  main    codex        ● running         3m ago  4p 90%
```

Those bracketed numbers on the left are what `a 3` and `a 3 review` refer to.
Rows carry the session's live process count and recent CPU (`4p 90%` - yellow
once the tree burns a whole core), and a workspace burning more than half a
core gets `· 90% cpu` in its header. `! waiting` means the agent said it is
blocked and needs you.

## While attached

`Ctrl-b` is the prefix key, just like tmux, and these are the bindings you'll
actually use:

| Keys | Does |
|---|---|
| `Ctrl-b` `d` | detach - the workload keeps running |
| `Ctrl-b` `←` / `→` | previous / next session in this workspace |
| `Ctrl-b` `↑` / `↓` | previous / next workspace |
| `Ctrl-b` `1`–`9` | jump to the numbered session in the status bar |
| `Ctrl-b` `[` | scroll back through output (`q` or `Esc` to return) |
| `Ctrl-b` `n` | create another session in this workspace |
| `Ctrl-b` `R` | rename this session's tag |
| `Ctrl-b` `?` | show the full key reference on screen |

While attached, aplexer draws its own status bar at the bottom of the
terminal:

![attached to a session: the session's shell prompt with its tag indicator, and aplexer's status bar with detach and help hints](docs/screenshots/attach.svg)

The mouse wheel - or `PgUp` - scrolls back through ordinary output. In
full-screen apps that own the screen, such as Codex and OpenCode, the wheel
and `PgUp` scroll the app's own view instead. Holding `Ctrl-b` briefly puts the whole cheat sheet on screen.
Pressing `Ctrl-b` twice sends one `Ctrl-b` straight through to the session and raises
nothing - which is how Claude Code's `Ctrl-b Ctrl-b` run-in-background chord
works here.

<details>
<summary><strong>Full key reference</strong></summary>

<!-- Keep in sync with `a keys` -->

```text
Right / Left  next / previous session in this workspace
Down / Up     next / previous workspace (at its most recent session)
n             create another session in this workspace and switch to it
s             list this workspace's sessions; 1-9 attaches, Esc cancels
w             list every workspace; 1-9 enters it, Esc cancels
d             detach (the workload keeps running)
[             scroll back (PgUp or the wheel open this; i types, q or Esc leaves)
N / P         next / previous session across all workspaces
1-9           jump to the numbered session in the status bar
l             return to the previously attached session
r             redraw the live screen (recover a garbled display)
R             rename this session's tag (Enter confirms, Esc cancels)
?             show this reference in the status bar
```

In the scrollback pager, `PgUp`/`PgDn` or `Space` scrolls a screen at a time,
`k`/`j` or arrows a line at a time, `g`/`G` for top/bottom, `q` or `Esc` back
to live. Keys never reach the session while paging - press `i` to send your
typing to the session anyway. Scrollback defaults to 2000 lines
(`APLEXER_HISTORY_LIMIT`). `APLEXER_MOUSE=off` gives mouse selection back to
your terminal.

</details>

## Attaching from more than one device

A session is one live terminal, so you can attach to it from a laptop and
from a phone at once. Input from every attached device goes to the same
program, and every byte it emits is fanned out to every attached device, so
what you type on one shows up on the other.

Terminals differ in size, and there is only one PTY behind all of them, so
the session runs at the size **every** attached terminal can show: the
smallest height and the smallest width in play. Attach a phone and the
session follows the phone down; close it and the session goes back to your
laptop's real size, with no keystroke needed. Your terminal never has to
crop the screen.

Typing never changes the size. That is the difference from tmux's default
(`window-size=latest`, where the device that typed last takes over the
window), and it is the point: with two devices attached, that policy resizes
the session back and forth on every keypress, and the program redraws itself
each time. Here a keystroke is a keystroke.

One rough edge: a terminal *larger* than the shared screen shows the
program's screen in its top-left corner, with the session continuing below
it rather than neatly boxed in. The content is right - it is reflowed and
repainted whenever the shared size changes - but the padding is not managed
yet.

## Driving sessions without attaching

Anything you can do attached, you can do scripted:

```bash
# type into a session (any selector works: tag, workspace:tag, or UUID prefix)
a send review "cargo test" --enter

# read recent output as text
a capture review

# peek at what a session shows right now as text
a capture review --screen --plain

# preserve the original terminal bytes
a capture review --raw -o output.pty

# the same view as a standalone SVG picture (colors, cursor, status bar)
a capture review --screen --svg -o review.svg

# stream a file into a session
a send review --stdin < patch.diff

# phase, exit info, live processes, cpu, liveness
a status review
```

`--enter` submits agent prompts and acknowledges the delivery (see
[Delivery acknowledgement](#delivery-acknowledgement-a-send---enter)): it
waits for a booting agent's input box, checks the text landed and was
submitted, retries, and waits for the agent to start working. Without
`--enter`, `a send` writes only the bytes supplied (including `--stdin` and
`--hex`).

```bash
a send review "fix the flaky test" --enter          # exit 0 delivered, 3 idle, 1 failed
a --json send review --stdin --enter < prompt.md    # verdict under "delivery"
```

## Session lifecycle

The lifecycle is four commands:

```bash
a kill review        # signal the workload and clean up its records
a forget <selector>  # drop records of a dead session you don't care about
a prune              # remove all dead, unreclaimable session records
a rename review --tag blocked   # change a session's tag
```

A session is addressed as a UUID (or prefix), a `workspace:tag` pair, or a
bare tag in the current workspace. When the tag is already alive, what
happens next depends on how you ask. `a -` attaches to the existing session,
`a new` claims the next free `<tag>-2` suffix, and plain `a start` demands
the exact tag and fails when it's taken.

### Crash warnings

A session that is OOM-killed or crashes leaves a **warning** that shows in
`a list` (and `a snapshot`/`a status` JSON) and stays there until you
acknowledge it — even if `a prune` has since removed the session's record:

```bash
a warnings           # list unacknowledged crash/OOM warnings
a ack                # clear them all
a ack myrepo:review  # clear one (works after the record is pruned)
```

## Engines, profiles & configuration

An **engine** is a command template: a coding agent like `claude`, `codex`,
`antigravity`, `grok`, or `opencode`, or the plain `shell`. The legacy
`--engine gemini` name aliases Antigravity (`agy`), is not listed separately
by `a engines`, and never launches the retired Gemini Code Assist CLI. aplexer
discovers agents on your `PATH` automatically - run `a engines` to see what it
found.
A **profile** is a named variant of an engine (another account, another
config), listed with `a profiles`.

Tweak any of this in `~/.config/aplexer/config.toml`:

```toml
version = 1
default_engine = "shell"

[engines.shell]
command = ["/bin/bash", "-l"]

[profiles.large]
engine = "shell"
history_bytes = 8388608          # 8 MiB of scrollback for `a capture`

[profiles.large.limits]
memory_bytes = 2147483648        # 2 GiB
pids = 256
```

Then use it: `a start --profile large`.

A profile is also how one engine runs as a **second account** of the same
agent. Discovery picks up any top-level `~/.codex-<name>` dir holding a
`config.toml` or `auth.json` as a codex profile automatically
(`~/.codex-orin` is offered as `--profile codex-orin`), or pin it
explicitly:

```toml
[profiles.codex-orin]
engine = "codex"

[profiles.codex-orin.env]
CODEX_HOME = "/home/alexey/.codex-orin"
```

The profile only swaps the account: the engine's argv is unchanged, and
session detection reports the profile id the same way it does for any
other variant.

A profile is also how one engine runs as a **second account** of the same
agent. Discovery picks up any top-level `~/.codex-<name>` dir holding a
`config.toml` or `auth.json` as a codex profile automatically
(`~/.codex-orin` is offered as `--profile codex-orin`), or pin it
explicitly:

```toml
[profiles.codex-orin]
engine = "codex"

[profiles.codex-orin.env]
CODEX_HOME = "/home/alexey/.codex-orin"
```

The profile only swaps the account: the engine's argv is unchanged, and
session detection reports the profile id the same way it does for any
other variant.

### Submit timing (`enter_delay_ms`, `enter_settle`)

When aplexer submits agent input (`a send --enter`, `a message send
--pane`), it writes the text first and presses Enter as a distinct, later
keystroke. Agent TUIs drain pasted bytes through their own key-event
queues, and an Enter landing while a large paste is still draining can be
swallowed: the message sits in the composer and never submits. The
wall-clock gap between the two writes is an engine-family property,
measured per family by `tools/enter_delay_matrix.py` and built in as the
default. Two per-engine keys tune it:

```toml
[engines.codex]
enter_delay_ms = 500   # floor gap between last pasted byte and Enter
enter_settle = true    # extend the wait until the composer stops changing
```

`enter_delay_ms` replaces the family default (capped at 10000, validated
at config load; codex ships 400ms, Claude 150ms, and other families
300ms). `enter_settle` additionally polls the captured screen after the
floor elapsed and waits -- bounded, at most a couple of seconds -- until
the composer line has stayed unchanged, so an unusually large paste
extends the wait instead of racing it. Settle only ever extends the wait;
it never replaces the floor. Unset keys take the family builtin: codex
ships settle on (its paste-burst Enter suppression outlives the moment
the composer renders the paste), every other family off; an explicit
`enter_settle = false` always wins.

### Delivery acknowledgement (`a send --enter`)

A PTY write only proves the bytes reached the terminal. Agent TUIs lose
prompts in ways the transport cannot see: a paste sent while the TUI is
still booting is dropped (OpenCode draws nothing for ~7s; Codex draws its
input box before the model is loaded), an Enter landing mid-paste is
swallowed and the text sits unsent in the input box, and a submitted prompt
can leave the agent idle. For Claude, Codex (and forks such as zcodex), and
OpenCode, `a send --enter` reads the rendered screen and runs four bounded
checks:

1. **Ready.** Wait for the input box (Codex: with its model line) before
   pasting. Sessions younger than 3 minutes wait up to `--ready-timeout`
   (default 30s); older ones get at most 3s.
2. **Landed.** After the paste, the input box must show the text or the
   engine's paste marker (`[Pasted text #1 +30 lines]`, `[Pasted Content
   2237 chars]`, `[Pasted ~31 lines]`). If the box is positively *empty*,
   the paste was dropped: aplexer waits for readiness and resends, up to
   `--resends` times (default 1).
3. **Submitted.** After Enter, the input box must clear. Text still pending
   gets another Enter, up to 3 presses in total. It is never resent.
4. **Working.** Within `--wait-ack` seconds (default 10; 0 skips the check)
   the agent must show it took the turn. Evidence is a busy indicator
   (Claude's spinner verb or `esc to interrupt`, Codex's `• Working (…)`,
   OpenCode's `esc interrupt`), a harness `working` state report newer than
   the send, or transcript activity after the prompt's echo. If the screen
   above the input box is exactly as it was before the send (the prompt
   vanished on Enter), the prompt is resent within the same `--resends`
   budget.

The verdict, its exit code, and `--json`'s `delivery.status`:

| status | exit | meaning |
| --- | --- | --- |
| `delivered_working` | 0 | submitted and the agent started working. `queued: true` means it was already busy and the prompt waits behind its current turn |
| `unverified` | 0 | the screen could not be read for this engine (shells, unknown layouts, dialogs): text and one Enter were written, as before acknowledgements |
| `delivered_idle` | 3 | submitted, but no sign of work within `--wait-ack` |
| `failed` | 1 | the text never appeared in the input box, or stayed there after every Enter |

`delivery` also reports `ready_wait_ms`, `sends`, `enter_presses`,
`landed`, `submitted`, `echoed`, `working_evidence`, `elapsed_ms`, and a
one-line `detail`. Text the input box already holds that is *not* this
payload (someone's unsent draft) is never appended to: the send fails
without writing. Claude's idle prompt suggestion (grey ghost text) is not
a draft: a composer holding only faint-or-grey text counts as empty.
`--no-ack` restores fire-and-forget: paste, one Enter, no screen reads.

Long prompts are written in frame-sized chunks inside one bracketed paste
for Codex and OpenCode; Claude collapses large pastes itself. Each engine's
screen model is tested against recorded screens in
`tests/fixtures/screens/<engine>/` (`src/tests/delivery_ack.rs`). Pane mail
(`a message send --pane`), deferred delivery, and submitted stdio-RPC sends
run the same ready, landed, and submitted checks without waiting for work.
Their `delivery` verdict is returned in the stdio `send` result.

## Resource limits

On hosts with cgroup-v2 delegation (a normal systemd desktop or server),
single flags turn into real caps:

```bash
a start --memory 512M --pids 100
a start --engine codex --memory 2G
```

Check that your environment supports this with `a doctor` - it verifies the
cgroup controls end to end and tells you exactly what's missing if not.

## Agent awareness

aplexer knows more than "the process is alive":

```bash
a init        # one-time: install hooks so supported agents report working/waiting/idle
a init --check
```

`a init` also installs a `[tag]` indicator for your shell prompt
(`__aplexer_indicator` in `~/.bashrc` / `~/.zshrc`, managed as a
marker-bracketed block — only files that already exist are touched). It
resolves the tag live, so `a rename` reflects on the next prompt. Add
`$(__aplexer_indicator)` to your `PS1` (bash) or `PROMPT` with
`prompt_subst` (zsh) to show it; `a init --uninstall` removes the block.

With hooks installed, `a list` and the machine-readable event stream reflect
what each agent is actually doing - grinding away, waiting on you, or idle.

Every state aplexer prints is one of eight words, each with one meaning:

| state | means |
|---|---|
| `starting` | the worker is coming up |
| `running` | doing work - the agent said so, the terminal is producing output, or it is a plain shell that never reported anything |
| `idle` | alive and resting - the agent said so, or the terminal went quiet; a silent compute step can look like this |
| `waiting` | the agent said it is blocked and needs you; never guessed from silence |
| `exiting` | a kill was accepted and teardown is running |
| `exited` | the workload ended; `a status` shows the exit code |
| `failed` | the worker failed, or the workload died abnormally (OOM included; `a status` says which) |
| `broken` | the record says alive but the worker process is gone; `a prune` reaps it |

```bash
a whoami                    # your session's identity (workspace/tag/engine/profile)
a agent                     # which agent your session reports, and from where
a transcript review         # read a session's conversation transcript
a transcript review --follow
a transcript zoom --engine zcodex --path /path/to/rollout.jsonl
a watch --jsonl             # stream lifecycle events as they happen
```

### Switching agents inside a session

Start a shell session, run one agent, exit, run another — aplexer detects
the agent from the live process tree and labels the session accordingly
(`a list`, `a status --json`'s `agent`/`agent_profile`, the attach status
bar). When you switch agents the tree can still hold the old one — the new
agent launched from inside it, or the old one suspended with Ctrl-Z — and
detection keeps reporting whichever it meets first. When the label lies,
pin it:

```bash
a agent myrepo:main claude   # pin the agent (a variation token works too: zcodex)
a agent myrepo:main          # what is reported now, pin or live detection
a agent myrepo:main --clear  # unpin; live detection answers again
```

A pinned agent is reported on every surface until cleared, even when
nothing is running; the token must name a real agent (an agent name or a
configured engine/profile variation), and `a rename`-style selectors work
throughout.

The session's workspace follows the running shell's directory, including
when an agent is launched after `cd`. The change appears in `a list` and the
attach status bar within a second. If the destination already has the same
tag, aplexer adds a numeric suffix (for example, `main-2`).


For an agent started inside a plain shell session, pass its native JSONL file
with `--path` and its engine with `--engine`. The explicit file takes priority
over automatic discovery and any saved transcript binding. It applies only to
that invocation; repeat `--path` for later pages or `--follow`. The saved
binding is not changed.

## Messaging between sessions

Sessions share a durable inbox within each workspace. A session can also
address a session in another workspace by naming that destination:

```bash
a message send --to review "done, see api.md"   # note to one sibling, by tag
a message send --all "standup in 5"             # every sibling in the workspace
a message send --workspace ../other-repo --to review "please check the API"
a message inbox                                 # what's unread for this session
a message reply <id> "confirmed"                # routes back to the sender's workspace
a message log                                   # the whole workspace conversation
```

Cross-workspace sends require a real aplexer session identity. Use `--pane`
to also submit a framed message to a running agent's terminal; the frame
includes the message id and reply command. A successful send proves storage
or PTY injection, not that the recipient acted. Request a reply when receipt
matters.

### Coordination packages for every engine

To give each agent the same coordination surface — the protocol skill plus an
awareness hook that surfaces unread mail and work declarations — generate a
native package for its engine:

```bash
a context --json                                   # who is active, in which scopes
a work join . --task "port auth" --mode edit --paths 'src/auth/**'
a work leave .                                     # idle does not release; leave explicitly
scripts/package-coordination.py --engine all --dest /tmp/aplexer-coordination-bundles
```

The current launch engines are `codex`, `claude`, `grok` (Claude-compatible),
`antigravity`, and `opencode`. The generator also retains a compatibility
bundle for existing Gemini CLI hook installations; it is separate from the
launch engine registry. The generator writes bundles to the destination you
choose and never installs anything or edits user config; each bundle's
`INSTALL.md` covers the manual steps. See
[docs/coordination-packages.md](docs/coordination-packages.md) for layouts,
verification, and the truthful per-engine limitations.

## Delegated tasks

Run one prompt noninteractively through any configured engine, with the
evidence left behind and the exit code that tells the truth:

```bash
a task run --prompt-file ROLE.md --engine codex     # runs to completion, exits with the engine's code
ls .aplexer-tasks/<...>/                            # START.json, RESULT.json, stdout.log, stderr.log
a task run --prompt-file ROLE.md --engine zcodex \
    --cutoff 2026-10-04T03:00:00+02:00 --cutoff-engine antigravity
                                                    # route new launches after a timezone-aware cutoff
```

The completion notice is mailbox mail sent as the calling session (never a
faked identity). Host a task in a durable session with
`a start -- a task run …` and the session records the real parent lineage.
Timeouts kill only the task's own process group. See
[docs/delegated-tasks.md](docs/delegated-tasks.md) for the full contract.

Need the old fixed-time handoff back (a daily launch, opt-in and removable)?
That is the handoff plugin: `a task handoff enable|status|disable|fire` —
one owned state directory, your own timer as the trigger, no daemon, and
disable that never cancels running tasks. See
[plugins/handoff/README.md](plugins/handoff/README.md).

## From Python

The `aplexer` package (installed alongside the CLI) talks to the same
sessions:

```python
from aplexer import Client

a = Client()
a.start(engine="claude", tag="review", workspace="/home/me/git/api")
a.send("api:review", b"please review the diff")
print(a.capture("api:review").decode(errors="replace"))
```

`Client` covers `start`, `send`, `capture`, `status`, `list`, `kill`, and
`forget`, with the same selectors as the CLI.

<details>
<summary><strong>Full command reference</strong></summary>

| Command | What it does |
|---|---|
| `a start` | start a session and its worker (full flag surface: engine, profile, limits, env, …) |
| `a new` | always create a fresh session and attach |
| `a here` / `a -` | create-or-attach in the current workspace |
| `a list` / `ls` / `ps` | sessions grouped by workspace |
| `a snapshot` | `list`, always machine-readable |
| `a attach` / `open` | attach to a session's live PTY |
| `a send` | type into a session without attaching |
| `a capture` | print recent output as text (`--raw` for terminal bytes, `--screen --plain` for the current screen, `--screen --svg` for a picture) |
| `a status` / `show` | phase, exit info, liveness, live process/CPU usage |
| `a kill` | signal a session's workload and clean up |
| `a forget` | drop a dead session's records |
| `a prune` | remove all dead, unreclaimable records and their history |
| `a warnings` | list unacknowledged crash/OOM warnings |
| `a ack` | acknowledge crash/OOM warnings so they stop showing |
| `a rename` | change a session's tag |
| `a agent` | pin/show which agent a session reports (`--clear` unpins) |
| `a engines` / `a profiles` | list configured or discovered engines / profiles |
| `a doctor` | check the environment and config for problems |
| `a doctor --fix` | pin engine executables that only your shell's PATH can resolve to absolute config paths |
| `a init` | install or remove agent-state hooks |
| `a whoami` | print the current session's identity |
| `a state-report` | push agent state (used by the hooks `a init` installs) |
| `a message` | send / read messages between sibling sessions |
| `a watch` | stream session lifecycle events (`--jsonl`) |
| `a transcript` | read or follow a session's transcript |
| `a completions` | print a shell completion script |
| `a hotkeys` / `keys` | print the attach-mode key bindings |

Every command accepts `--json`, and every subcommand's `--help` ends with
examples.

</details>

<details>
<summary><strong>Environment variables</strong></summary>

| Variable | Meaning | Default |
|---|---|---|
| `APLEXER_CONFIG` | config file location | `~/.config/aplexer/config.toml` |
| `APLEXER_RUNTIME_DIR` | sockets and runtime state | `$XDG_RUNTIME_DIR/aplexer`, else `/tmp/aplexer-<uid>` |
| `APLEXER_STATE_DIR` | durable records, history, transcripts | `~/.local/state/aplexer` |
| `APLEXER_HISTORY_LIMIT` | scrollback lines in attach mode | `2000` |
| `APLEXER_MOUSE` | `off` leaves mouse events to your terminal | mouse enabled |
| `APLEXER_LAUNCH_SYSTEM_SCOPE` | `system` launches workloads in a system scope, immune to user-session teardown | per-user scope |

Inside a session, `APLEXER_SESSION_ID`, `APLEXER_WORKSPACE`, `APLEXER_TAG`,
and `APLEXER_WORKER` identify it to tools like `a whoami`.

</details>

## Windows

aplexer also runs natively on Windows (x86_64), without WSL.

**Requirements**

- Windows 10 version 1809 or newer, or Windows Server 2019 or newer (the
  session PTY uses ConPTY, which first shipped in 1809)
- Python 3.11+ for the pip install (the binary is precompiled), or Rust 1.85+
  with the MSVC toolchain to build from source

**Install**

```powershell
python -m pip install aplexer
```

or from a checkout:

```powershell
scripts\install.ps1 -AddToPath
```

The script installs `aplexer.exe` and an `a.exe` copy of it to
`%LOCALAPPDATA%\Programs\aplexer\bin` (replacing any previous install
atomically); `-AddToPath` adds that directory to your user `PATH`, and
`-BinDir` installs elsewhere. Prebuilt `a-windows-amd64.exe` and
`aplexer-windows-amd64.exe` are attached to each GitHub release, plus native
ARM64 `a-windows-arm64.exe` and `aplexer-windows-arm64.exe` (and `win_arm64`
wheels) for Windows on ARM.

## macOS

aplexer runs natively on macOS 11+ (both Intel x86_64 and Apple Silicon
arm64); see `docs/macos-port.md` for the backend map.

**Install**

```bash
python -m pip install aplexer
```

or from a checkout:

```bash
scripts/install.sh            # builds and installs to ~/.local/bin
scripts/install.sh --bin ./aplexer-macos-arm64   # install a prebuilt binary
```

Prebuilt `a-macos-amd64` / `aplexer-macos-amd64` and `a-macos-arm64` /
`aplexer-macos-arm64` binaries are attached to each GitHub release, plus
`macosx_11_0_x86_64` / `macosx_11_0_arm64` wheels.

**What differs from Linux.** Sessions are contained in their own process
group (`setsid` at spawn, `killpg` teardown) instead of a cgroup scope, so
`--memory` / `--pids` / `--cpu-*` launches fail closed with a clear error
rather than run unenforced. Agent detection, foreground-command tracking,
and workspace-following all work through libproc; live agent event-log
tailing is not ported yet.

Sessions default to Git for Windows' `bash.exe` (started as `bash --login -i`
so `~/.bashrc` aliases and functions load, with `TERM=xterm-256color`), then
`pwsh.exe`, then `powershell.exe`, then `%COMSPEC%`. Git Bash is found at
`%ProgramFiles%\Git`, `%LOCALAPPDATA%\Programs\Git`, next to the `git.exe` on
`PATH`, or as another `bash.exe` on `PATH`; the WSL launcher
(`C:\Windows\System32\bash.exe`) is never picked. Linux defaults are
unchanged (`$SHELL -l`).

**Choosing the shell.** Highest precedence first: `APLEXER_SHELL`, an explicit
`[engines.shell]` table, the top-level `shell` key in
`%APPDATA%\aplexer\config.toml`, then the default order above. A value is a
name (`bash`, `pwsh`, `powershell`, `cmd`) or a full path, optionally with
arguments; the array form is used verbatim:

```toml
shell = "pwsh"                                  # switch back to PowerShell
# shell = "C:\\Program Files\\Git\\bin\\bash.exe"
# shell = ["bash", "--login", "-i"]
```

```powershell
$env:APLEXER_SHELL = "powershell"               # for this console only
a start -- pwsh                                 # one session, any command
```

A shell that cannot be found is an error naming the setting (it does not fall
back), and `a doctor` shows which shell is selected and why.

**PowerShell and `codex.ps1 cannot be loaded`.** If you use PowerShell,
npm's `.ps1` shims (`codex`, `claude`) are blocked while the execution policy
is `Restricted`. The safer user-level fix is
`Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`. Alternatively, opt in
per session with `powershell_execution_policy = "bypass"` in the config file
(also `remotesigned`, `unrestricted`, `allsigned`): aplexer then starts
PowerShell with `-ExecutionPolicy <value>`, which applies to that process
only. It is off by default and aplexer never changes the machine's policy.
Bash runs npm's `sh` shims and is not affected.

State lives in `%LOCALAPPDATA%\aplexer`, config in
`%APPDATA%\aplexer\config.toml`.

**Known v1 limits**

- No cgroup-style resource limits (`--memory`, `--pids`, `--cpu-*`); each
  session's process tree is contained and killed together by a Job Object
  instead.
- Signals are limited to `INT` and `TERM` (delivered as Ctrl-C to the PTY)
  and `KILL` (terminates the whole job). Others report an "unsupported on
  Windows" error.
- Process inspection (working-directory tracking, the status bar's foreground
  command, agent detection) reads the process tree and each process's PEB
  instead of `/proc`. It covers same-user processes, including 32-bit ones;
  elevated or other users' processes are not readable, and then the
  workspace stays where it was and no foreground command or agent is shown.
  Windows has no foreground process group, so the foreground command is the
  deepest, newest live process of the session's Job.

## Troubleshooting

Start with `a doctor`, which checks the runtime and state directories, socket
paths, cgroup-v2 delegation, config, and session records. When something
fails, it suggests the fix (most commonly `a prune` for stale records).

**"command is not executable or was not found in PATH" from the app, but it
works in your terminal?** Your agent CLI (codex, claude, opencode)
resolves through a version manager (nvm and friends) that only interactive
shells load - the app drives `a start` over non-interactive SSH, which does
not. `a doctor` flags every engine that only your shell's PATH can resolve,
and `a doctor --fix` pins the resolved absolute paths into your
`config.toml`, so launches stop depending on the invoking shell's PATH. It
also re-resolves pins whose file has since moved (a version-manager update,
say).

## Development

```bash
cargo test                     # Rust unit + integration tests
scripts/validate.sh            # the full CI gate (fmt, clippy, tests, Python)
uv run --frozen --with pytest python -m pytest -q   # from python/ or python-cli/
```

The Rust core lives in `src/`, the thin Python CLI wrapper in
`python-cli/`, and the PyO3 bindings in `python/`.

## License

Licensed under Apache-2.0 - see [LICENSE](LICENSE).
