//! Terminal notifications (#68): the bytes that tell you an approval waits or a pipeline
//! stopped while you work in another window.
//!
//! An OSC 9 sequence asks the terminal for a desktop notification. tmux swallows OSC 9 unless
//! it is wrapped in tmux's passthrough (and `allow-passthrough` is on, tmux 3.3+), so inside
//! tmux it is wrapped. A bell follows either way: tmux forwards bells by default, so something
//! reaches you even without passthrough.

/// Longest message shown, in characters; desktop notifications cut long text anyway.
const MAX_CHARS: usize = 120;

/// Where the notification is written: straight to the terminal, or through tmux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Plain,
    Tmux,
}

impl Terminal {
    /// Inside tmux when `$TMUX` is set and not empty, as tmux sets it for every pane.
    pub fn from_tmux_env(tmux: Option<&std::ffi::OsStr>) -> Self {
        match tmux {
            Some(v) if !v.is_empty() => Self::Tmux,
            _ => Self::Plain,
        }
    }
}

/// The bytes that notify `msg`, or `None` when nothing visible is left to say.
pub fn notification_bytes(msg: &str, terminal: Terminal) -> Option<String> {
    // `visible` leaves no control character, so nothing can end the OSC 9 string early.
    let clean: String = crate::sanitize::visible(msg)
        .chars()
        .take(MAX_CHARS)
        .collect();
    if clean.trim().is_empty() {
        return None;
    }
    let osc = format!("\x1b]9;Hakoniwa: {clean}\x07");
    Some(match terminal {
        Terminal::Plain => format!("{osc}\x07"),
        // tmux passes on what sits between `ESC P tmux;` and `ESC \`, with each ESC doubled.
        Terminal::Tmux => format!("\x1bPtmux;{}\x1b\\\x07", osc.replace('\x1b', "\x1b\x1b")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn a_plain_terminal_gets_osc_9_and_a_bell() {
        assert_eq!(
            notification_bytes("Approval needed: rm -rf target", Terminal::Plain).as_deref(),
            Some("\x1b]9;Hakoniwa: Approval needed: rm -rf target\x07\x07")
        );
    }

    #[test]
    fn tmux_gets_the_sequence_wrapped_for_passthrough_and_a_bell_outside_it() {
        assert_eq!(
            notification_bytes("Pipeline finished (3 stages)", Terminal::Tmux).as_deref(),
            Some("\x1bPtmux;\x1b\x1b]9;Hakoniwa: Pipeline finished (3 stages)\x07\x1b\\\x07")
        );
    }

    #[test]
    fn control_characters_cannot_end_the_sequence_early() {
        for terminal in [Terminal::Plain, Terminal::Tmux] {
            let bytes = notification_bytes("hi\x07\x1b\\\x1b]9;spoof\nthere", terminal).unwrap();
            let body = match terminal {
                Terminal::Plain => bytes.strip_prefix("\x1b]9;"),
                Terminal::Tmux => bytes.strip_prefix("\x1bPtmux;\x1b\x1b]9;"),
            }
            .unwrap();
            // The message itself carries no ESC or BEL; only the framing does.
            let framing = if terminal == Terminal::Tmux { 3 } else { 2 };
            assert_eq!(body.matches(['\x1b', '\x07']).count(), framing, "{bytes:?}");
        }
    }

    #[test]
    fn long_messages_are_cut_and_empty_ones_send_nothing() {
        let bytes = notification_bytes(&"x".repeat(500), Terminal::Plain).unwrap();
        assert_eq!(bytes.matches('x').count(), MAX_CHARS);
        assert_eq!(notification_bytes("", Terminal::Plain), None);
        assert_eq!(notification_bytes("   ", Terminal::Tmux), None);
    }

    #[test]
    fn only_a_set_tmux_variable_means_tmux() {
        assert_eq!(Terminal::from_tmux_env(None), Terminal::Plain);
        assert_eq!(
            Terminal::from_tmux_env(Some(OsStr::new(""))),
            Terminal::Plain
        );
        assert_eq!(
            Terminal::from_tmux_env(Some(OsStr::new("/tmp/tmux-501/default,1234,0"))),
            Terminal::Tmux
        );
    }
}
