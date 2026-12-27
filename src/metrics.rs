//! The log of what happens in each pipeline: `.hakoniwa/metrics.jsonl`, one line an event.
//!
//! [`crate::app::App`] decides what to record and hands out [`Entry`]s. The shell gives them
//! their time and appends them to the [`MetricsLog`]. How long a run took isn't here: its line
//! in `runs.jsonl` says that, under the same tag.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::config::ConfigError;
use crate::events::append_json_line;
use crate::pipeline::{Conflict, Phase, RunKind, Verdict};
use crate::worktrees::Integrated;

/// The version of a line in `metrics.jsonl`.
const METRICS_VERSION: u32 = 1;

/// Something that happened in a pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// `/pipeline` started it, at the stage named `from`.
    Started {
        input: String,
        from: String,
        stages: Vec<StageSetup>,
    },
    /// A run was handed over to its agent. Recorded then, not at its end: a pipeline that is
    /// stopped is forgotten before its cancelled runs report back.
    Run {
        tag: String,
        stage: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        ticket: Option<u64>,
        agent: String,
        run_kind: RunKind,
        /// Which of its kind it is, as [`crate::pipeline::Review::round_of`] counts.
        round: u32,
    },
    /// A reviewer answered, in the run tagged `tag`. A review run that failed gave no answer.
    Verdict { tag: String, verdict: Given },
    /// A question to you opened. A restart asks an open one again.
    Asked { stage: String, phase: Phase },
    /// It was answered or withdrawn.
    Answered { answer: Answered },
    /// An integration ended.
    Integrated {
        stage: String,
        merged: Vec<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict: Option<Conflict>,
        /// `None` when the suite didn't run.
        #[serde(skip_serializing_if = "Option::is_none")]
        tests: Option<Suite>,
    },
    /// A ticket's pull request is open.
    Shipped { ticket: u64 },
    /// The pipeline ended.
    Ended { outcome: Outcome },
}

impl Event {
    /// How an integration of the stage named `stage` ended.
    pub fn integrated(stage: String, done: &Integrated) -> Self {
        let suite = |test: &Result<(), String>| match test {
            Ok(()) => Suite::Passed,
            Err(_) => Suite::Failed,
        };
        Self::Integrated {
            stage,
            merged: done.merged.clone(),
            conflict: done.conflict.clone(),
            tests: done.test.as_ref().map(suite),
        }
    }
}

/// How a stage was set up when its pipeline started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StageSetup {
    pub name: String,
    /// The ids of the agents that may work it.
    pub agents: Vec<String>,
    pub reviewers: Vec<String>,
    pub max_fix_rounds: u32,
    pub nit_round: bool,
    pub per_ticket: bool,
    pub ship: bool,
}

/// The verdict in a reviewer's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Given {
    Pass,
    PassWithNits,
    Block,
    /// The answer had none.
    None,
}

impl From<Option<Verdict>> for Given {
    fn from(verdict: Option<Verdict>) -> Self {
        match verdict {
            Some(Verdict::Pass) => Self::Pass,
            Some(Verdict::PassWithNits) => Self::PassWithNits,
            Some(Verdict::Block) => Self::Block,
            None => Self::None,
        }
    }
}

/// What became of a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Answered {
    Yes,
    No,
    /// `/pipeline stop` withdrew it.
    Stopped,
}

/// How an integration's suite went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Suite {
    Passed,
    Failed,
}

/// How a pipeline ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    /// By `/pipeline stop`, or your N at a gate or on held work.
    Stopped,
}

/// An event and the id of the pipeline it happened in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub pipeline: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// A line of `metrics.jsonl`.
#[derive(Serialize)]
struct Line {
    v: u32,
    at_ms: u64,
    #[serde(flatten)]
    entry: Entry,
}

/// The file the events of every pipeline are appended to. It is never trimmed.
pub struct MetricsLog {
    path: PathBuf,
    /// You were told that it can't be written.
    warned: bool,
}

impl MetricsLog {
    /// `metrics.jsonl`, next to the events file.
    pub fn new(events_file: &Path) -> Self {
        Self {
            path: events_file.with_file_name("metrics.jsonl"),
            warned: false,
        }
    }

    /// Appends `entries`, which happened at `at_ms` (Unix time). Returns only the session's
    /// first failure: measuring never stops a pipeline, and one warning is enough.
    pub fn append(&mut self, entries: Vec<Entry>, at_ms: u64) -> Option<ConfigError> {
        let mut first = None;
        for entry in entries {
            let v = METRICS_VERSION;
            let line = Line { v, at_ms, entry };
            let written = append_json_line(&self.path, &line, "pipeline event");
            first = first.or(written.err());
        }
        let first = first.filter(|_| !self.warned);
        self.warned |= first.is_some();
        first
    }
}

/// The time now, in Unix milliseconds. A clock set before 1970 gives 0.
pub fn unix_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn entry(event: Event) -> Entry {
        Entry { pipeline: 7, event }
    }

    #[test]
    fn each_event_is_a_line_with_its_fields_and_no_empty_ones() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-metrics-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let stage = || "tdd".to_string();
        let run = |ticket, run_kind| Event::Run {
            tag: "pipeline:7:0:1".into(),
            stage: stage(),
            ticket,
            agent: "dev".into(),
            run_kind,
            round: 1,
        };
        let verdict = |v| Event::Verdict {
            tag: "t".into(),
            verdict: Given::from(v),
        };
        let conflict = Conflict {
            ticket: 2,
            paths: vec!["src/app.rs".into()],
        };
        let integrated = |conflict, tests| Event::Integrated {
            stage: stage(),
            merged: vec![1],
            conflict,
            tests,
        };
        let cases = [
            (
                Event::Started {
                    input: "#42".into(),
                    from: stage(),
                    stages: vec![StageSetup {
                        name: stage(),
                        agents: vec!["dev".into()],
                        reviewers: vec!["sec".into()],
                        max_fix_rounds: 2,
                        nit_round: true,
                        per_ticket: true,
                        ship: false,
                    }],
                },
                r##""kind":"started","input":"#42","from":"tdd","stages":[{"name":"tdd","agents":["dev"],"reviewers":["sec"],"max_fix_rounds":2,"nit_round":true,"per_ticket":true,"ship":false}]"##,
            ),
            (
                run(None, RunKind::Nits),
                r#""kind":"run","tag":"pipeline:7:0:1","stage":"tdd","agent":"dev","run_kind":"nits","round":1"#,
            ),
            (
                run(Some(9), RunKind::Work),
                r#""kind":"run","tag":"pipeline:7:0:1","stage":"tdd","ticket":9,"agent":"dev","run_kind":"work","round":1"#,
            ),
            (
                verdict(Some(Verdict::Pass)),
                r#""kind":"verdict","tag":"t","verdict":"pass""#,
            ),
            (
                verdict(Some(Verdict::PassWithNits)),
                r#""kind":"verdict","tag":"t","verdict":"pass_with_nits""#,
            ),
            (
                verdict(Some(Verdict::Block)),
                r#""kind":"verdict","tag":"t","verdict":"block""#,
            ),
            (
                verdict(None),
                r#""kind":"verdict","tag":"t","verdict":"none""#,
            ),
            (
                Event::Asked {
                    stage: stage(),
                    phase: Phase::Gate,
                },
                r#""kind":"asked","stage":"tdd","phase":"gate""#,
            ),
            (
                Event::Answered {
                    answer: Answered::Stopped,
                },
                r#""kind":"answered","answer":"stopped""#,
            ),
            (
                integrated(Some(conflict), None),
                r#""kind":"integrated","stage":"tdd","merged":[1],"conflict":{"ticket":2,"paths":["src/app.rs"]}"#,
            ),
            (
                integrated(None, Some(Suite::Passed)),
                r#""kind":"integrated","stage":"tdd","merged":[1],"tests":"passed""#,
            ),
            (
                integrated(None, Some(Suite::Failed)),
                r#""kind":"integrated","stage":"tdd","merged":[1],"tests":"failed""#,
            ),
            (
                Event::Shipped { ticket: 9 },
                r#""kind":"shipped","ticket":9"#,
            ),
            (
                Event::Ended {
                    outcome: Outcome::Completed,
                },
                r#""kind":"ended","outcome":"completed""#,
            ),
        ];
        let mut log = MetricsLog::new(&dir.join("state/events.jsonl"));
        let (events, fields): (Vec<_>, Vec<_>) = cases.into_iter().unzip();
        // In two parts: the second goes after the first.
        let mut entries: Vec<Entry> = events.into_iter().map(entry).collect();
        let later = entries.split_off(3);
        assert!(log.append(entries, 1000).is_none());
        assert!(log.append(later, 1000).is_none());

        let text = fs::read_to_string(dir.join("state/metrics.jsonl")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let expected: Vec<String> = fields
            .iter()
            .map(|f| format!(r#"{{"v":1,"at_ms":1000,"pipeline":7,{f}}}"#))
            .collect();
        assert_eq!(lines, expected);
        let _ = fs::remove_dir_all(dir);
    }
}
