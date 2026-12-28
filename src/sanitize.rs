//! One cleaner for text that agents control before it reaches the screen.
//!
//! Approval summaries, branch names, commands, log lines, run output, diffs and
//! notifications all come from agents, their tools or the files they write. Such text could
//! carry terminal escape sequences (colours, cursor moves, OSC 52 clipboard writes, DCS and
//! APC strings) or invisible Unicode (bidirectional overrides, zero-width spaces) that make it
//! read as something it isn't. Three functions cover every use:
//!
//! - [`visible`] hides nothing: each control character becomes its Unicode control picture
//!   (`␛`, `␊`, `␇`) and each invisible format character a `⟨U+202E⟩` marker. Use it for what a
//!   human decides on: approval summaries, branches, tools and commands. A command whose OSC
//!   string hides `; rm -rf ~` from the terminal shows all of it here.
//! - [`display`] first drops whole escape sequences, so colour codes in run output don't turn
//!   into noise, then treats line breaks and tabs as spaces and the rest as [`visible`] does.
//!   Use it for logs, output, bubbles, diffs and notifications.
//! - [`plain`] drops all of it, and keeps line breaks and tabs. Use it for text that is
//!   published, where a marker would only be noise.
//!
//! All leave ordinary text alone, Japanese and emoji included, and all are idempotent.

/// Every control and invisible format character made visible; nothing dropped.
pub fn visible(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        push_visible(&mut out, c, false);
    }
    out
}

/// Escape sequences dropped, line breaks and tabs as spaces, anything else hidden made visible.
pub fn display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if !skip_sequence(&mut chars, c) {
            push_visible(&mut out, c, true);
        }
    }
    out
}

/// Escape sequences and anything else hidden dropped; line breaks (as `\n`) and tabs kept.
pub fn plain(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        let hidden = skip_sequence(&mut chars, c) || is_invisible(c);
        if !hidden || matches!(c, '\n' | '\t') {
            out.push(c);
        }
    }
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Skips the rest of the escape sequence that `c` starts. False when it starts none.
fn skip_sequence(chars: &mut Chars<'_>, c: char) -> bool {
    match c {
        '\u{1b}' => return skip_escape(chars),
        '\u{9b}' => skip_csi(chars),
        '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(chars),
        _ => return false,
    }
    true
}

/// The rest of a sequence after its `ESC`. False when what follows makes it none.
fn skip_escape(chars: &mut Chars<'_>) -> bool {
    let Some(next) = chars.next_if(|c| matches!(c, ' '..='~')) else {
        return false;
    };
    match next {
        '[' => skip_csi(chars),
        ']' | 'P' | 'X' | '^' | '_' => skip_string(chars),
        ' '..='/' => skip_intermediates(chars),
        // Two-character escapes such as `ESC 7` and `ESC c`.
        _ => {}
    }
    true
}

/// The rest of an nF escape such as `ESC ( B`: intermediates, then one final byte.
fn skip_intermediates(chars: &mut Chars<'_>) {
    while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
    chars.next_if(|c| matches!(c, '0'..='~'));
}

/// The rest of a CSI sequence: parameter and intermediate bytes, then one final byte.
fn skip_csi(chars: &mut Chars<'_>) {
    while chars.next_if(|c| matches!(c, ' '..='?')).is_some() {}
    chars.next_if(|c| matches!(c, '@'..='~'));
}

/// The rest of an OSC, DCS, SOS, PM or APC string, up to BEL or the string terminator
/// (`ESC \` or U+009C). An unterminated string runs to the end, as a terminal would read it.
fn skip_string(chars: &mut Chars<'_>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{07}' | '\u{9c}' => return,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

fn push_visible(out: &mut String, c: char, spaces: bool) {
    if c == '\t' || (spaces && matches!(c, '\n' | '\r')) {
        out.push(' ');
    } else if is_invisible(c) {
        out.push_str(&picture(c));
    } else {
        out.push(c);
    }
}

/// What stands for a character that would print nothing.
fn picture(c: char) -> String {
    match c {
        // C0 controls as their control pictures: ␀ … ␟.
        '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + c as u32)
            .unwrap_or('\u{fffd}')
            .to_string(),
        '\u{7f}' => "␡".to_string(),
        _ => format!("⟨U+{:04X}⟩", c as u32),
    }
}

/// Control, format and separator characters that print nothing yet can reorder or hide text.
/// Zero-width (non-)joiners and variation selectors stay: emoji and many scripts need them.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'                    // soft hyphen
            | '\u{61c}'                 // Arabic letter mark
            | '\u{180e}'                // Mongolian vowel separator
            | '\u{200b}'                // zero-width space
            | '\u{200e}'..='\u{200f}'   // LRM, RLM
            | '\u{2028}'..='\u{2029}'   // line and paragraph separators
            | '\u{202a}'..='\u{202e}'   // bidi embeddings and overrides
            | '\u{2060}'..='\u{2064}'   // word joiner, invisible operators
            | '\u{2066}'..='\u{2069}'   // bidi isolates
            | '\u{206a}'..='\u{206f}'   // deprecated format controls
            | '\u{feff}'                // zero-width no-break space
            | '\u{fff9}'..='\u{fffb}'   // interlinear annotations
            | '\u{e0000}'..='\u{e007f}' // tag characters
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_keeps_its_lines_and_nothing_hidden() {
        for (raw, clean) in [
            ("a\r\n\tb\n", "a\n\tb\n"),
            ("I \x1b[0;36mwas\x1b[0m here\x07", "I was here"),
            ("x\x1b\x1b]52;c;cm0=\x07y", "xy"),
            ("a\u{202e}b\u{200b}c\u{85}", "abc"),
            (
                "\u{65e5}\u{672c} \u{1f468}\u{200d}\u{1f469}",
                "\u{65e5}\u{672c} \u{1f468}\u{200d}\u{1f469}",
            ),
        ] {
            assert_eq!(plain(raw), clean, "{raw:?}");
            assert_eq!(plain(clean), clean);
        }
    }

    #[test]
    fn display_drops_escape_sequences_whole() {
        let cases = [
            ("CSI colour", "I \x1b[0;36mwas\x1b[0m here", "I was here"),
            ("CSI cursor", "a\x1b[2Jb\x1b[10;20Hc", "abc"),
            ("OSC 52 by BEL", "x\x1b]52;c;cm0gLXJmIH4=\x07y", "xy"),
            ("OSC title by ST", "x\x1b]0;evil\x1b\\y", "xy"),
            ("DCS", "x\x1bPq#0;2;0;0;0\x1b\\y", "xy"),
            ("APC", "x\x1b_Gf=100;AAAA\x1b\\y", "xy"),
            ("PM and SOS", "x\x1b^pm\x1b\\\x1bXsos\x1b\\y", "xy"),
            ("8-bit CSI", "x\u{9b}31my", "xy"),
            ("8-bit OSC", "x\u{9d}0;t\u{9c}y", "xy"),
            ("8-bit DCS and APC", "x\u{90}d\u{9c}\u{9f}a\u{9c}y", "xy"),
            ("nF charset", "x\x1b(By", "xy"),
            ("two-char", "x\x1b7y\x1bcz", "xyz"),
            ("unterminated OSC", "x\x1b]52;c;AAAA", "x"),
        ];
        for (name, raw, want) in cases {
            assert_eq!(display(raw), want, "{name}");
        }
    }

    #[test]
    fn display_makes_stray_controls_and_invisible_characters_visible() {
        assert_eq!(display("a\x07b\x00c\x7fd"), "a␇b␀c␡d");
        assert_eq!(display("lone \x1b"), "lone ␛");
        assert_eq!(display("one\ntwo\r\tthree"), "one two  three");
        assert_eq!(display("x\u{85}y"), "x⟨U+0085⟩y");
        for c in [
            '\u{202a}',
            '\u{202b}',
            '\u{202c}',
            '\u{202d}',
            '\u{202e}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{200b}',
            '\u{200e}',
            '\u{200f}',
            '\u{2060}',
            '\u{feff}',
            '\u{2028}',
            '\u{e0041}',
        ] {
            let out = display(&format!("a{c}b"));
            assert_eq!(out, format!("a⟨U+{:04X}⟩b", c as u32));
        }
    }

    #[test]
    fn a_bidi_override_cannot_reverse_what_is_shown() {
        // Rendered by a bidi terminal as "Wants to run cargo test", but it runs `rm -rf ~`.
        let spoof = "Wants to run \u{202e}~ fr- mr\u{202c} cargo test";
        assert_eq!(
            visible(spoof),
            "Wants to run ⟨U+202E⟩~ fr- mr⟨U+202C⟩ cargo test"
        );
    }

    #[test]
    fn visible_hides_nothing_a_terminal_would_swallow() {
        // A shell runs the `rm` inside this OSC string; a terminal would show only `echo safe`.
        let cmd = "echo safe\x1b]0;x; rm -rf ~\x07";
        assert_eq!(visible(cmd), "echo safe␛]0;x; rm -rf ~␇");
        assert_eq!(visible("cargo test\nrm -rf ~"), "cargo test␊rm -rf ~");
        assert_eq!(visible("a\tb"), "a b");
    }

    #[test]
    fn ordinary_text_is_unchanged_and_cleaning_twice_changes_nothing() {
        for text in [
            "cargo test -p core -- --nocapture",
            "箱庭でエージェントが働いています",
            "fix: 🐻‍❄️ 👁️‍🗨️ ⌨️ 🤷",
            "Persian uses ZWNJ: می‌خواهم",
            "Arabic: مرحبا, Hebrew: שלום",
        ] {
            assert_eq!(display(text), text);
            assert_eq!(visible(text), text);
        }
        let dirty = "a\x1b[31mb\u{202e}c\x07\nd";
        assert_eq!(display(&display(dirty)), display(dirty));
        assert_eq!(visible(&visible(dirty)), visible(dirty));
        assert_eq!(display(&visible(dirty)), visible(dirty));
    }
}
