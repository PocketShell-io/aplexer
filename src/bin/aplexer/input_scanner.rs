use super::*;

/// What one `InputScanner::scan` call decided to do with a chunk of raw
/// stdin bytes; several may result from a single `read()` (e.g.
/// `"a\x02n"` -> `Forward([b'a'])`, `Switch(Next)`).
pub(crate) enum InputAction {
    /// Ordinary input for the currently attached session.
    Forward(Vec<u8>),
    /// Encoded Escape after a prefix. It cancels the visible help overlay or
    /// forwards both keys to the workload.
    PrefixEscape(Vec<u8>),
    /// `Ctrl-b d`.
    Detach,
    /// `Ctrl-b n/p/N/P/l/1-9`, and `Ctrl-b c` (which creates the session it
    /// then switches to -- see `SwitchTarget::New`).
    Switch(SwitchTarget),
    /// `Ctrl-b ?`: a purely local help flash on the status bar. Consumed
    /// like every other chord -- no byte reaches the workload, so asking
    /// for help can never type `?` into a prompt.
    Help,
    /// `Ctrl-b r`: repaint the host from the client's live screen model.
    /// Local, like Help -- the garbled cells are on this terminal, not in
    /// the session.
    Redraw,
    /// `Ctrl-b R`: rename this session's tag. Local until Enter: the prompt
    /// owns the reserved status-bar row and every keystroke it reads, then
    /// the commit is one control RPC -- no byte reaches the workload.
    Rename,
    /// `Ctrl-b s`: the session picker. Local until a digit: a box over the
    /// screen lists this workspace's sessions under the same 1-9 numbering
    /// the status bar prints; 1-9 attaches (the ordinary switch path), Esc
    /// cancels -- and until one of those arrives, no keystroke reaches the
    /// workload.
    Sessions,
    /// `Ctrl-b w`: the workspace picker, the session picker's sibling one
    /// level up. Local until a digit: a box over the screen lists every
    /// workspace under the `[N]` numbering `a list` prints; a digit
    /// attaches to that workspace at its most recently accessed session
    /// (the same entry point `Ctrl-b Down` uses), Esc cancels -- and until
    /// one of those arrives, no keystroke reaches the workload.
    Workspaces,
    /// `Ctrl-b [`: open the scrollback pager (tmux's copy-mode chord). Local
    /// and, crucially, *consumed*: from here until the user leaves the mode,
    /// no keystroke reaches the workload.
    Scroll,
}

/// Byte-scanning state for the `Ctrl-b` prefix state machine, split out of
/// the input thread body so the split-across-`read()` cases are
/// unit-testable independent of any real socket/thread (see the `#[cfg(test)]`
/// module below). `pending_ctrl_b` has to survive across `scan()` calls, not
/// just within one buffer: `Ctrl-b` can legitimately arrive as the very
/// last byte of one `read()` and the following key as the first byte of the
/// next.
/// Whether `fd` has input waiting, waiting up to `timeout` for it. Used only
/// to bound the scanner's wait for the rest of an arrow chord, so an error
/// (or a signal) answers "yes": the caller falls through to its ordinary
/// blocking `read`, which is where read errors are already handled.
#[cfg(unix)]
pub(crate) fn readable(fd: libc::c_int, timeout: Duration) -> bool {
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().clamp(0, i32::MAX as u128) as i32;
    let ready = unsafe { libc::poll(&mut poll_fd, 1, millis) };
    ready != 0
}

/// Windows: console input events (focus, mouse, resize, key-up) are not
/// input and never count as "readable"; only `STDIN_FD` is supported.
#[cfg(windows)]
pub(crate) fn readable(_fd: i32, timeout: Duration) -> bool {
    aplexer::sys::windows::console::stdin_readable(timeout)
}

/// An arrow or encoded key may cross a read boundary. Wait longer after a
/// prefix, where an Escape may also dismiss the key overlay.
pub(crate) const CHORD_ESCAPE_TIMEOUT: Duration = Duration::from_millis(100);
/// A lone Escape may be the start of an encoded Ctrl-b. Keep ordinary Escape
/// responsive while allowing split terminal writes to complete.
pub(crate) const KEY_ESCAPE_TIMEOUT: Duration = Duration::from_millis(10);
const MAX_KEY_SEQUENCE_LEN: usize = 48;
const MAX_PREFIX_EVENTS: usize = 8;

#[derive(Default)]
pub(crate) struct InputScanner {
    // The local prompts can hand back a literal Ctrl-b read in their own loop.
    pub(crate) pending_ctrl_b: bool,
    // Preserve the wire representation for send-prefix and unbound chords.
    encoded_prefix: Vec<u8>,
    prefix_events: Vec<PrefixEvent>,
    pending_escape: Vec<u8>,
}

struct PrefixEvent {
    raw: Vec<u8>,
    belongs_to_prefix: bool,
}

enum Key {
    Byte(u8),
    Arrow(SwitchTarget),
    PrefixRelease { control: bool },
    PrefixRepeat,
    Modifier,
    Escape,
    Other,
}

enum Escape {
    Incomplete,
    Complete(Key),
    Invalid,
}

impl InputScanner {
    pub(crate) fn awaiting_escape(&self) -> bool {
        !self.pending_escape.is_empty()
    }

    /// The help overlay is armed only once a complete prefix is held.
    pub(crate) fn awaiting_key(&self) -> bool {
        self.pending_ctrl_b && !self.awaiting_escape()
    }

    pub(crate) fn settled(&self) -> bool {
        !self.pending_ctrl_b && !self.awaiting_escape()
    }

    pub(crate) fn escape_timeout(&self) -> Duration {
        if self.pending_ctrl_b {
            CHORD_ESCAPE_TIMEOUT
        } else {
            KEY_ESCAPE_TIMEOUT
        }
    }

    /// Release a partial escape and, if present, its prefix. A lone prefix
    /// stays pending until the next key arrives.
    pub(crate) fn flush_pending(&mut self) -> Vec<InputAction> {
        if !self.awaiting_escape() {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.finish_prefix(&mut out, true);
        out.append(&mut self.pending_escape);
        vec![InputAction::Forward(out)]
    }

    fn finish_prefix(&mut self, out: &mut Vec<u8>, forward: bool) {
        if !std::mem::take(&mut self.pending_ctrl_b) {
            return;
        }
        if forward {
            if self.encoded_prefix.is_empty() {
                out.push(0x02);
            } else {
                out.extend_from_slice(&self.encoded_prefix);
            }
        }
        self.encoded_prefix.clear();
        for event in self.prefix_events.drain(..) {
            if forward || !event.belongs_to_prefix {
                out.extend_from_slice(&event.raw);
            }
        }
    }

    fn defer_event(&mut self, raw: &[u8], belongs_to_prefix: bool, out: &mut Vec<u8>) {
        if self.prefix_events.len() == MAX_PREFIX_EVENTS {
            self.finish_prefix(out, true);
            out.extend_from_slice(raw);
        } else {
            self.prefix_events.push(PrefixEvent {
                raw: raw.to_vec(),
                belongs_to_prefix,
            });
        }
    }

    pub(crate) fn scan(&mut self, buffer: &[u8]) -> Vec<InputAction> {
        let mut actions = Vec::new();
        let mut out = Vec::new();
        for &byte in buffer {
            if self.awaiting_escape() {
                match classify_escape(&self.pending_escape, byte) {
                    Escape::Incomplete => {
                        self.pending_escape.push(byte);
                        continue;
                    }
                    Escape::Complete(key) => {
                        let mut raw = std::mem::take(&mut self.pending_escape);
                        raw.push(byte);
                        if self.scan_key(key, &raw, &mut actions, &mut out) {
                            return actions;
                        }
                        continue;
                    }
                    Escape::Invalid => {
                        // This byte can start another key, including Escape
                        // or Ctrl-b. Forward only what was already held.
                        self.finish_prefix(&mut out, true);
                        out.append(&mut self.pending_escape);
                    }
                }
            }
            if byte == 0x1b {
                self.pending_escape.push(byte);
            } else if self.scan_key(Key::Byte(byte), &[byte], &mut actions, &mut out) {
                return actions;
            }
        }
        if !out.is_empty() {
            actions.push(InputAction::Forward(out));
        }
        actions
    }

    /// Returns true on detach, when the rest of the read is discarded.
    fn scan_key(
        &mut self,
        key: Key,
        raw: &[u8],
        actions: &mut Vec<InputAction>,
        out: &mut Vec<u8>,
    ) -> bool {
        match key {
            Key::Byte(0x02) => {
                if self.pending_ctrl_b {
                    // tmux's send-prefix delivers one Ctrl-b to the workload.
                    self.finish_prefix(out, true);
                } else {
                    self.pending_ctrl_b = true;
                    if raw != [0x02] {
                        self.encoded_prefix.extend_from_slice(raw);
                    }
                }
                return false;
            }
            Key::PrefixRelease { control } => {
                if !self.encoded_prefix.is_empty() {
                    // A release can arrive after the Control key went up.
                    self.defer_event(raw, true, out);
                } else if !control {
                    out.extend_from_slice(raw);
                }
                return false;
            }
            Key::PrefixRepeat if self.pending_ctrl_b => {
                self.defer_event(raw, true, out);
                return false;
            }
            Key::Modifier if self.pending_ctrl_b => {
                self.defer_event(raw, false, out);
                return false;
            }
            _ => {}
        }

        if self.pending_ctrl_b {
            if matches!(key, Key::Escape) {
                if !out.is_empty() {
                    actions.push(InputAction::Forward(std::mem::take(out)));
                }
                let mut escaped = Vec::new();
                self.finish_prefix(&mut escaped, true);
                escaped.extend_from_slice(raw);
                actions.push(InputAction::PrefixEscape(escaped));
                return false;
            }
            if let Some(action) = binding(key) {
                self.finish_prefix(out, false);
                if !out.is_empty() {
                    actions.push(InputAction::Forward(std::mem::take(out)));
                }
                let detach = matches!(action, InputAction::Detach);
                actions.push(action);
                return detach;
            }
            self.finish_prefix(out, true);
        }
        out.extend_from_slice(raw);
        false
    }
}

fn binding(key: Key) -> Option<InputAction> {
    Some(match key {
        Key::Arrow(target) => InputAction::Switch(target),
        Key::Byte(b'd') => InputAction::Detach,
        Key::Byte(b'?') => InputAction::Help,
        Key::Byte(b'r') => InputAction::Redraw,
        Key::Byte(b'R') => InputAction::Rename,
        Key::Byte(b'[') => InputAction::Scroll,
        Key::Byte(b'n') => InputAction::Switch(SwitchTarget::New),
        Key::Byte(b's') => InputAction::Sessions,
        Key::Byte(b'w') => InputAction::Workspaces,
        Key::Byte(b'N') => InputAction::Switch(SwitchTarget::NextGlobal),
        Key::Byte(b'P') => InputAction::Switch(SwitchTarget::PrevGlobal),
        Key::Byte(b'l') => InputAction::Switch(SwitchTarget::Last),
        Key::Byte(byte @ b'1'..=b'9') => {
            InputAction::Switch(SwitchTarget::Index((byte - b'0') as usize))
        }
        _ => return None,
    })
}

fn classify_escape(held: &[u8], byte: u8) -> Escape {
    match held {
        [0x1b] if matches!(byte, b'[' | b'O') => Escape::Incomplete,
        [0x1b, b'O'] if (0x40..=0x7e).contains(&byte) => {
            Escape::Complete(arrow(byte).unwrap_or(Key::Other))
        }
        [0x1b, b'[', ..] if (0x40..=0x7e).contains(&byte) => {
            Escape::Complete(csi_key(&held[2..], byte))
        }
        [0x1b, b'[', ..] if (0x20..=0x3f).contains(&byte) && held.len() < MAX_KEY_SEQUENCE_LEN => {
            Escape::Incomplete
        }
        _ => Escape::Invalid,
    }
}

fn arrow(byte: u8) -> Option<Key> {
    Some(Key::Arrow(match byte {
        b'A' => SwitchTarget::PrevWorkspace,
        b'B' => SwitchTarget::NextWorkspace,
        b'C' => SwitchTarget::Next,
        b'D' => SwitchTarget::Prev,
        _ => return None,
    }))
}

fn decimal(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn csi_key(params: &[u8], final_byte: u8) -> Key {
    if params.is_empty() {
        return arrow(final_byte).unwrap_or(Key::Other);
    }
    let mut fields = params.split(|&b| b == b';');
    let code = fields.next().unwrap_or_default();
    let mut modifiers = fields.next().unwrap_or(b"1").split(|&b| b == b':');
    let Some(modifiers_value) = modifiers.next().and_then(decimal) else {
        return Key::Other;
    };
    // Modifiers are one-based. Caps Lock and Num Lock don't affect bindings.
    let Some(modifiers_value) = modifiers_value.checked_sub(1) else {
        return Key::Other;
    };
    let modifiers_value = modifiers_value & !(64 | 128);
    let event = modifiers.next().unwrap_or(b"1");

    if code == b"1" && modifiers_value == 0 && event == b"1" {
        if let Some(key) = arrow(final_byte) {
            return key;
        }
    }

    let (code, shifted) = match final_byte {
        // CSI u: primary key, optional shifted/base-layout keys, modifiers,
        // event type, and optional associated text.
        b'u' => {
            let mut keys = code.split(|&b| b == b':');
            (keys.next().and_then(decimal), keys.next().and_then(decimal))
        }
        // xterm modifyOtherKeys: CSI 27 ; modifiers ; key ~
        b'~' if code == b"27" => (fields.next().and_then(decimal), None),
        _ => return Key::Other,
    };
    let Some(code) = code else {
        return Key::Other;
    };

    if final_byte == b'u' && (57441..=57454).contains(&code) {
        // Kitty can report the modifier keys themselves in all-keys mode.
        return Key::Modifier;
    }

    if matches!(u8::try_from(code), Ok(b'b' | b'B')) {
        match (modifiers_value, event) {
            (4, b"1") => return Key::Byte(0x02),
            (4, b"2") => return Key::PrefixRepeat,
            (0 | 4, b"3") => {
                return Key::PrefixRelease {
                    control: modifiers_value == 4,
                };
            }
            _ => {}
        }
    }

    if code == 27 && modifiers_value == 0 && event == b"1" {
        return Key::Escape;
    }

    if event == b"1" && matches!(modifiers_value, 0 | 1) {
        let code = if modifiers_value == 1 {
            shifted.unwrap_or(code)
        } else {
            code
        };
        if let Ok(byte @ b' '..=b'~') = u8::try_from(code) {
            return Key::Byte(if modifiers_value == 1 {
                byte.to_ascii_uppercase()
            } else {
                byte
            });
        }
    }
    Key::Other
}
