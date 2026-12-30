//! What becomes of the plain lines you type, kept to see how many are understood:
//! `matched.jsonl` and `unmatched.jsonl`, one line each.
//!
//! [`crate::app::App`] decides what to save and hands out [`PlainLine`]s. The shell gives them
//! their time and [`append`]s them. Nothing in Hakoniwa reads the files.

use std::path::Path;

use serde::Serialize;

use crate::config::ConfigError;
use crate::events::append_json_line;
use crate::phrases::Hint;

/// The version of a line in either file.
const VERSION: u32 = 1;

/// A plain line that was typed, as it is saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PlainLine {
    /// It was understood. What was typed is left out, since that can hold a prompt.
    Matched {
        /// As in [`crate::phrases::Command::phrase`].
        phrase: String,
    },
    /// It wasn't understood.
    Unmatched {
        /// As it was typed, without the spaces around it.
        line: String,
        reason: Misfit,
        /// The commands its hint named.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        commands: Vec<String>,
    },
}

impl PlainLine {
    /// `line`, which is no phrase and got this hint.
    pub fn no_phrase(line: &str, hint: &Hint) -> Self {
        let commands = match hint {
            Hint::DidYouMean(commands) => commands.clone(),
            Hint::NoText(_) | Hint::NotUnderstood => Vec::new(),
        };
        Self::Unmatched {
            line: line.to_string(),
            reason: Misfit::NoPhrase,
            commands,
        }
    }

    fn file_name(&self) -> &'static str {
        match self {
            Self::Matched { .. } => "matched.jsonl",
            Self::Unmatched { .. } => "unmatched.jsonl",
        }
    }
}

/// Why a plain line wasn't understood.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Misfit {
    #[serde(rename = "no phrase")]
    NoPhrase,
    /// It fits a phrase, but there is no agent with the name it gives.
    #[serde(rename = "unknown agent")]
    UnknownAgent,
}

#[derive(Serialize)]
struct Saved<'a> {
    v: u32,
    /// When it was typed, in Unix time.
    at_ms: u64,
    #[serde(flatten)]
    line: &'a PlainLine,
}

/// Adds `line`, typed at `at_ms` (Unix time), to its file next to the events file.
pub fn append(events_file: &Path, line: &PlainLine, at_ms: u64) -> Result<(), ConfigError> {
    let file = events_file.with_file_name(line.file_name());
    let v = VERSION;
    append_json_line(&file, &Saved { v, at_ms, line }, "plain line")
}
