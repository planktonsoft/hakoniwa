//! What the help window says about the keys. The commands describe themselves (see
//! [`crate::app::App::command_help`]).

/// A heading, and its keys with what they do. Keys that do the same share a row, with spaces
/// between them.
pub type Section = (&'static str, &'static [(&'static str, &'static str)]);

pub const SECTIONS: [Section; 4] = [
    (
        "Shortcuts",
        &[
            (
                "/ i : Enter",
                "type a command or a prompt; / lists the commands",
            ),
            (
                "Y N",
                "approve or reject the first waiting request; in any window but this one",
            ),
            (
                "A S",
                "approve it and always allow the same; S changes how much that covers",
            ),
            ("v", "show every waiting request in full"),
            ("r", "the pipeline's reviews and fix rounds"),
            (
                "Tab Shift+Tab",
                "inspect the next or previous agent; or click its row in TEAM",
            ),
            ("Esc", "clear the line you left, or go back to every agent"),
            ("d", "the agent's git diff"),
            ("o", "the agent's live output"),
            ("g", "walk an agent to the approval gate"),
            ("c", "send everyone to the lounge"),
            ("z b", "zoom: the office fills the window, or goes back"),
            ("l", "the activity log fills the window, or goes back"),
            ("t", "day or night"),
            ("p", "the next way to draw the office"),
            ("?", "this help"),
            ("q", "quit; asks again while there is work"),
        ],
    ),
    (
        "Activity log",
        &[
            ("PgUp [", "older lines; the mouse wheel works, too"),
            ("PgDn ]", "newer lines"),
            ("End", "the newest line"),
        ],
    ),
    (
        "While typing",
        &[
            ("Enter", "send the line"),
            ("Esc", "back to the shortcuts; the line stays"),
            ("Tab", "fill in the highlighted entry, when a list is open"),
            (
                "↑ ↓",
                "choose from the list, or bring back what you sent before",
            ),
            ("← →", "move the cursor"),
            ("Backspace", "delete the character before the cursor"),
            ("Ctrl+W", "delete the word before the cursor"),
            ("Ctrl+U", "delete everything before the cursor"),
        ],
    ),
    (
        "In a window",
        &[
            ("Esc q", "close it; so does the key that opened it"),
            ("↑ k", "scroll up"),
            ("↓ j", "scroll down"),
            ("PgUp [", "scroll up faster"),
            ("PgDn ]", "scroll down faster"),
            ("End G", "go to the end"),
            ("r", "read the diff again, or open reviews from requests"),
        ],
    ),
];
