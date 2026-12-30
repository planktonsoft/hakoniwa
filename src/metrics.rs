//! The log of what happens in each pipeline: `.hakoniwa/metrics.jsonl`, one line an event.
//!
//! [`crate::app::App`] decides what to record and hands out [`Entry`]s. The shell gives them
//! their time and appends them to the [`MetricsLog`]. How long a run took isn't here: its line
//! in `runs.jsonl` says that, under the same tag.
//!
//! `hakoniwa metrics` reads both files back ([`Recorded`]), adds up one pipeline ([`figures`])
//! and shows it ([`report`]), or lists them all ([`list`]). [`json()`] is for scripts.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::plural;
use crate::config::ConfigError;
use crate::dispatch::{RunRecord, runs_log};
use crate::events::append_json_line;
use crate::pipeline::{Conflict, Phase, RunKind, Verdict};
use crate::sanitize::display;
use crate::worktrees::Integrated;

/// The version of a line in `metrics.jsonl`.
const METRICS_VERSION: u32 = 1;

/// The version of what `hakoniwa metrics --json` prints for a pipeline.
const JSON_VERSION: u32 = 1;

/// Something that happened in a pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
        /// For a review by the agent in a review slot: the slot's role.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_role: Option<String>,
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageSetup {
    pub name: String,
    /// The ids of the agents that may work it.
    pub agents: Vec<String>,
    /// The ids of its fixed reviewers. Whoever fills a review slot isn't known at the start.
    pub reviewers: Vec<String>,
    /// The roles of its review slots, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_roles: Vec<String>,
    pub max_fix_rounds: u32,
    pub nit_round: bool,
    pub per_ticket: bool,
    pub ship: bool,
}

/// The verdict in a reviewer's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answered {
    Yes,
    No,
    /// `/pipeline stop` withdrew it.
    Stopped,
}

/// How an integration's suite went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Suite {
    Passed,
    Failed,
}

/// How a pipeline ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    /// By `/pipeline stop`, or your N at a gate or on held work.
    Stopped,
}

impl Outcome {
    fn word(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// An event and the id of the pipeline it happened in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub pipeline: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// A line of `metrics.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    v: u32,
    /// When it was recorded, in Unix time.
    at_ms: u64,
    #[serde(flatten)]
    entry: Entry,
}

impl Line {
    /// How the pipeline started, on the line that says so: its input, at what time.
    fn start(&self) -> Option<(String, u64)> {
        match &self.entry.event {
            Event::Started { input, .. } => Some((input.clone(), self.at_ms)),
            _ => None,
        }
    }

    fn outcome(&self) -> Option<Outcome> {
        match self.entry.event {
            Event::Ended { outcome } => Some(outcome),
            _ => None,
        }
    }

    fn verdict(&self) -> Option<Given> {
        match self.entry.event {
            Event::Verdict { verdict, .. } => Some(verdict),
            _ => None,
        }
    }
}

/// `metrics.jsonl`, next to the events file.
fn log_file(events_file: &Path) -> PathBuf {
    events_file.with_file_name("metrics.jsonl")
}

/// The file the events of every pipeline are appended to. It is never trimmed.
pub struct MetricsLog {
    path: PathBuf,
    /// You were told that it can't be written.
    warned: bool,
}

impl MetricsLog {
    pub fn new(events_file: &Path) -> Self {
        Self {
            path: log_file(events_file),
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

/// The figures of one pipeline: what was measured, with no conclusions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Figures {
    /// The pipeline's id.
    pub id: u64,
    /// What `/pipeline` was asked to do, or the pipeline's id where that line was lost.
    pub input: String,
    /// In Unix time.
    pub started_at_ms: u64,
    /// `None` when it hasn't ended.
    pub end: Option<End>,
    pub pull_requests: usize,
    /// The time of its runs, by what they did.
    pub agent: [(RunKind, RunTime); 4],
    pub queued_ms: u64,
    pub waited: Waited,
    /// Reviews that were given. A review run that failed or was interrupted gave none.
    pub reviews: usize,
    pub blocked: usize,
    pub fix_rounds: usize,
    pub nit_rounds: usize,
}

impl Figures {
    /// The time of all its runs: the sum of the four parts.
    pub fn agent_time(&self) -> RunTime {
        let parts = self.agent.iter().map(|(_, time)| *time);
        parts.fold(RunTime::default(), RunTime::plus)
    }

    fn outcome(&self) -> &'static str {
        self.end.map_or("not ended", |end| end.outcome.word())
    }
}

/// How a pipeline ended, and the clock time from its start until then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub outcome: Outcome,
    pub took_ms: u64,
}

/// How long some runs took, added up. Runs that overlap each count in full.
///
/// Its fields are printed by [`json()`], so renaming one breaks scripts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunTime {
    pub runs: usize,
    /// How many of `runs` have no known time.
    pub not_timed: usize,
    pub ms: u64,
}

impl RunTime {
    /// One run, given what is known of how long it took.
    fn one(duration_ms: Option<u64>) -> Self {
        Self {
            runs: 1,
            not_timed: usize::from(duration_ms.is_none()),
            ms: duration_ms.unwrap_or(0),
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            runs: self.runs + other.runs,
            not_timed: self.not_timed + other.not_timed,
            ms: self.ms.saturating_add(other.ms),
        }
    }

    /// `(9 runs, 1 not timed)`.
    fn note(self) -> String {
        let runs = counted(self.runs, "run");
        match self.not_timed {
            0 => format!("({runs})"),
            n => format!("({runs}, {n} not timed)"),
        }
    }
}

/// The time a pipeline's questions waited for you.
///
/// Its fields are printed by [`json()`], so renaming one breaks scripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Waited {
    pub questions: usize,
    /// How many of `questions` still wait. Their time isn't known yet, so it isn't in `ms`.
    pub open: usize,
    pub ms: u64,
    pub longest_ms: u64,
}

impl Waited {
    /// `(2 questions, longest 11m)`. The longest of one is the time itself, so it is left out.
    fn note(&self) -> String {
        if self.questions == 0 {
            return String::new();
        }
        let mut note = counted(self.questions, "question");
        if self.questions - self.open > 1 {
            note.push_str(&format!(", longest {}", length(self.longest_ms)));
        }
        if self.open > 0 {
            note.push_str(&format!(", {} not answered yet", self.open));
        }
        format!("({note})")
    }
}

/// The figures of pipeline `id`, from the lines of `metrics.jsonl` and of `runs.jsonl`, each in
/// the order they were written. `None` when nothing was recorded for it.
///
/// - It *took* the clock time from its start to its end, also while Hakoniwa was closed. It has
///   ended when its last line says so.
/// - *Agent time* adds up its runs' durations, so runs side by side can add up to more than it
///   took. A run's duration is in the record with its tag.
/// - *Queued* is the time from a run's hand-over to its process's start, added up over runs.
/// - It *waited* for you as [`waited`] says.
/// - A *round* of fixes or nits is one, however often a restart ran it again.
///
/// Clock times can go backwards, when the clock is set back. No time is ever negative.
pub fn figures(id: u64, log: &[Line], records: &[RunRecord]) -> Option<Figures> {
    let own: Vec<&Line> = log.iter().filter(|l| l.entry.pipeline == id).collect();
    let last = own.last()?;
    let (input, start) = own
        .iter()
        .find_map(|l| l.start())
        .unwrap_or_else(|| (format!("pipeline {id}"), id));
    let end = last.outcome().map(|outcome| End {
        outcome,
        took_ms: last.at_ms.saturating_sub(start),
    });
    let runs: Vec<Ran> = own.iter().filter_map(|l| Ran::of(&l.entry.event)).collect();
    let by_tag: HashMap<&str, &RunRecord> = records
        .iter()
        .filter_map(|r| Some((r.tag.as_deref()?, r)))
        .collect();
    let time_of = |kind| {
        let of_kind = runs.iter().filter(|r| r.kind == kind);
        of_kind
            .map(|r| RunTime::one(by_tag.get(r.tag).and_then(|rec| rec.duration_ms)))
            .fold(RunTime::default(), RunTime::plus)
    };
    let given: Vec<Given> = own.iter().filter_map(|l| l.verdict()).collect();
    Some(Figures {
        id,
        input,
        started_at_ms: start,
        end,
        pull_requests: own
            .iter()
            .filter(|l| matches!(l.entry.event, Event::Shipped { .. }))
            .count(),
        agent: RUN_KINDS.map(|kind| (kind, time_of(kind))),
        queued_ms: runs
            .iter()
            .filter_map(|r| by_tag.get(r.tag)?.queued_ms)
            .fold(0, u64::saturating_add),
        waited: waited(&own, end.map(|_| (start, last.at_ms))),
        reviews: given.len(),
        blocked: given.iter().filter(|v| **v == Given::Block).count(),
        fix_rounds: rounds(&runs, RunKind::Fix),
        nit_rounds: rounds(&runs, RunKind::Nits),
    })
}

/// The parts of agent time, in the order they are shown.
const RUN_KINDS: [RunKind; 4] = [RunKind::Work, RunKind::Review, RunKind::Fix, RunKind::Nits];

/// What the figures need of a [`Event::Run`].
struct Ran<'a> {
    tag: &'a str,
    ticket: Option<u64>,
    kind: RunKind,
    round: u32,
}

impl<'a> Ran<'a> {
    fn of(event: &'a Event) -> Option<Self> {
        match event {
            Event::Run {
                tag,
                ticket,
                run_kind,
                round,
                ..
            } => Some(Self {
                tag,
                ticket: *ticket,
                kind: *run_kind,
                round: *round,
            }),
            _ => None,
        }
    }

    /// The round it belongs to. The stage comes from the tag, `pipeline:<id>:<stage>:<serial>`,
    /// because two stages may share a name.
    fn round(&self) -> (&'a str, Option<u64>, u32) {
        let stage = self.tag.rsplit_once(':').map_or(self.tag, |(s, _)| s);
        (stage, self.ticket, self.round)
    }
}

/// How many rounds of `kind` ran.
fn rounds(runs: &[Ran], kind: RunKind) -> usize {
    let of_kind = runs.iter().filter(|r| r.kind == kind);
    of_kind.map(Ran::round).collect::<HashSet<_>>().len()
}

/// How long the questions among `lines` waited, each from when it was first asked until it was
/// answered or withdrawn, or the pipeline ended. Asking an open question again, as a restart
/// does, starts no new wait.
///
/// `span` is the start and the end of a pipeline that has ended: only the part of a wait between
/// them counts, and all waits together count no more than the time between them. A clock that was
/// set back can put two waits at the same time.
fn waited(lines: &[&Line], span: Option<(u64, u64)>) -> Waited {
    let mut open = None;
    let mut waits = Vec::new();
    for line in lines {
        match line.entry.event {
            Event::Asked { .. } => open = open.or(Some(line.at_ms)),
            Event::Answered { .. } | Event::Ended { .. } => {
                waits.extend(open.take().map(|from| (from, line.at_ms)));
            }
            _ => {}
        }
    }
    let (start, end) = span.unwrap_or((0, u64::MAX));
    let counted = |&(from, to): &(u64, u64)| to.min(end).saturating_sub(from.max(start));
    let total = waits.iter().map(counted).fold(0, u64::saturating_add);
    let open = usize::from(open.is_some());
    Waited {
        questions: waits.len() + open,
        open,
        ms: total.min(end.saturating_sub(start)),
        longest_ms: waits.iter().map(counted).max().unwrap_or(0),
    }
}

/// `figures` as text to read in a terminal. `local_time` gives a Unix time in milliseconds as
/// local date and time, and `request` is what the project's forge calls a request to merge a
/// branch. A part of agent time that had no runs is left out.
pub fn report(figures: &Figures, request: &str, local_time: impl Fn(u64) -> String) -> String {
    let started = local_time(figures.started_at_ms);
    let mut title = format!("{} · {}", display(&figures.input), figures.outcome());
    if figures.pull_requests > 0 {
        title.push_str(&format!(" · {}", counted(figures.pull_requests, request)));
    }
    let took = figures
        .end
        .map(|end| format!(", took {}", length(end.took_ms)));
    format!(
        "{title}\nStarted {started}{}\n\n{}\n\
         Reviews: {}, of which {} blocked · fix rounds: {} · nit rounds: {}\n",
        took.unwrap_or_default(),
        table(&times(figures)),
        figures.reviews,
        figures.blocked,
        figures.fix_rounds,
        figures.nit_rounds,
    )
}

/// `pipelines` as text to read in a terminal, a line each: the id, when it started (as
/// `local_time` gives it), the outcome, how long it took, and the input. One that hasn't ended
/// has a blank for how long it took. The input is last, because it can be of any length.
pub fn list(pipelines: &[Figures], local_time: impl Fn(u64) -> String) -> String {
    let took = |f: &Figures| f.end.map_or(String::new(), |end| length(end.took_ms));
    let id_width = widest(pipelines.iter().map(|f| f.id.to_string()));
    let took_width = widest(pipelines.iter().map(took));
    let line = |f: &Figures| {
        format!(
            "{:>id_width$}  {}  {:<9}  {:>took_width$}  {}\n",
            f.id,
            local_time(f.started_at_ms),
            f.outcome(),
            took(f),
            display(&f.input),
        )
    };
    pipelines.iter().map(line).collect()
}

/// `figures` as JSON for a script, with every time in milliseconds. A pipeline that hasn't ended
/// has `null` for its outcome and for how long it took.
///
/// The input is cleaned as in the text: JSON escapes control characters, but not bidi overrides,
/// and what a script prints ends up in a terminal too.
pub fn json(figures: &Figures) -> Value {
    let part = |kind| {
        let of_kind = figures.agent.iter().filter(|(k, _)| *k == kind);
        of_kind
            .map(|(_, time)| *time)
            .fold(RunTime::default(), RunTime::plus)
    };
    json!({
        "v": JSON_VERSION,
        "pipeline": figures.id,
        "input": display(&figures.input),
        "started_at_ms": figures.started_at_ms,
        "outcome": figures.end.map(|end| end.outcome),
        "took_ms": figures.end.map(|end| end.took_ms),
        "pull_requests": figures.pull_requests,
        "agent": {
            "total": figures.agent_time(),
            "work": part(RunKind::Work),
            "review": part(RunKind::Review),
            "fix": part(RunKind::Fix),
            "nits": part(RunKind::Nits),
        },
        "queued_ms": figures.queued_ms,
        "waited": figures.waited,
        "reviews": figures.reviews,
        "blocked": figures.blocked,
        "fix_rounds": figures.fix_rounds,
        "nit_rounds": figures.nit_rounds,
    })
}

/// How wide a column of `cells` is.
fn widest(cells: impl Iterator<Item = String>) -> usize {
    cells.map(|cell| cell.len()).max().unwrap_or(0)
}

/// A time in the report: its name, how long it is, and what it is made of.
type Row = (&'static str, String, String);

fn times(figures: &Figures) -> Vec<Row> {
    let row = |name, time: RunTime| (name, length(time.ms), time.note());
    let parts = figures.agent.iter().filter(|(_, time)| time.runs > 0);
    let waited = &figures.waited;
    let mut rows = vec![row("Agent time", figures.agent_time())];
    rows.extend(parts.map(|&(kind, time)| row(part_name(kind), time)));
    rows.push(("Queued", length(figures.queued_ms), String::new()));
    rows.push(("Waited for you", length(waited.ms), waited.note()));
    rows
}

/// The rows in columns, each on its line.
fn table(rows: &[Row]) -> String {
    let width = rows.iter().map(|(_, time, _)| time.len()).max();
    let width = width.unwrap_or(0);
    let line = |(name, time, note): &Row| {
        let line = format!("{name:<14}  {time:>width$}   {note}");
        format!("{}\n", line.trim_end())
    };
    rows.iter().map(line).collect()
}

fn part_name(kind: RunKind) -> &'static str {
    match kind {
        RunKind::Work => "  work",
        RunKind::Review => "  review",
        RunKind::Fix => "  fix",
        RunKind::Nits => "  nits",
    }
}

/// `1 run`, `2 runs`.
fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", plural(n))
}

/// `ms` in its nearest minute, or in its nearest second when that is under a minute.
fn length(ms: u64) -> String {
    let nearest = |unit: u64| ms.saturating_add(unit / 2) / unit;
    let (seconds, minutes) = (nearest(1_000), nearest(60_000));
    if seconds < 60 {
        format!("{seconds}s")
    } else if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

/// The ids of the pipelines in `log`, newest first: the one whose first line was written last.
/// The order of the lines says so, because the clock can be set back between two pipelines.
fn newest_first(log: &[Line]) -> Vec<u64> {
    let mut seen = HashSet::new();
    let ids = log.iter().map(|l| l.entry.pipeline);
    let mut ids: Vec<u64> = ids.filter(|id| seen.insert(*id)).collect();
    ids.reverse();
    ids
}

/// The lines of the JSONL file at `path` that are a `T`, and how many aren't: cut off by a
/// crash, say, or written by a later version. There are none before the file exists.
fn read_lines<T: DeserializeOwned>(path: &Path) -> Result<(Vec<T>, usize), ConfigError> {
    let bytes = match fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        read => read.map_err(|e| {
            ConfigError::with_cause(format!("failed to read '{}'", path.display()), e)
        })?,
    };
    // As bytes: a line that was cut off inside a character spoils only itself.
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<Option<T>> = text.lines().map(|l| serde_json::from_str(l).ok()).collect();
    let all = lines.len();
    let known: Vec<T> = lines.into_iter().flatten().collect();
    let skipped = all - known.len();
    Ok((known, skipped))
}

/// What the two files next to the events file say.
pub struct Recorded {
    log_file: PathBuf,
    log: Vec<Line>,
    runs: Vec<RunRecord>,
    /// A note for each file with lines that were skipped.
    pub skipped: Vec<String>,
}

impl Recorded {
    /// Reads `metrics.jsonl` and `runs.jsonl`.
    pub fn read(events_file: &Path) -> Result<Self, ConfigError> {
        let (log_file, runs_file) = (log_file(events_file), runs_log(events_file));
        let (log, log_skipped) = read_lines(&log_file)?;
        let (runs, runs_skipped) = read_lines(&runs_file)?;
        let skipped = [(log_skipped, &log_file), (runs_skipped, &runs_file)]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, file)| {
                let lines = counted(n, "line");
                format!("skipped {lines} that can't be read in '{}'", file.display())
            })
            .collect();
        Ok(Self {
            log_file,
            log,
            runs,
            skipped,
        })
    }

    /// The figures of pipeline `id`, or without one, of the pipeline that was recorded last.
    pub fn figures(&self, id: Option<u64>) -> Result<Figures, ConfigError> {
        let id = id
            .or(self.log.last().map(|l| l.entry.pipeline))
            .ok_or_else(|| self.nothing_recorded())?;
        figures(id, &self.log, &self.runs).ok_or_else(|| {
            let file = self.log_file.display();
            ConfigError::new(format!("no pipeline {id} in '{file}'"))
        })
    }

    /// The figures of every pipeline, newest first. It is an error when there are none.
    pub fn all(&self) -> Result<Vec<Figures>, ConfigError> {
        let ids = newest_first(&self.log);
        if ids.is_empty() {
            return Err(self.nothing_recorded());
        }
        let of = |id| figures(id, &self.log, &self.runs);
        Ok(ids.into_iter().filter_map(of).collect())
    }

    fn nothing_recorded(&self) -> ConfigError {
        let file = self.log_file.display();
        ConfigError::new(format!("no pipeline is recorded in '{file}'"))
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
            review_role: None,
        };
        let setup = |review_roles| StageSetup {
            name: stage(),
            agents: vec!["dev".into()],
            reviewers: vec!["sec".into()],
            review_roles,
            max_fix_rounds: 2,
            nit_round: true,
            per_ticket: true,
            ship: false,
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
                    stages: vec![setup(vec![])],
                },
                r##""kind":"started","input":"#42","from":"tdd","stages":[{"name":"tdd","agents":["dev"],"reviewers":["sec"],"max_fix_rounds":2,"nit_round":true,"per_ticket":true,"ship":false}]"##,
            ),
            (
                Event::Started {
                    input: "#42".into(),
                    from: stage(),
                    stages: vec![setup(vec!["qa".into(), "security".into()])],
                },
                r##""kind":"started","input":"#42","from":"tdd","stages":[{"name":"tdd","agents":["dev"],"reviewers":["sec"],"review_roles":["qa","security"],"max_fix_rounds":2,"nit_round":true,"per_ticket":true,"ship":false}]"##,
            ),
            (
                Event::Run {
                    tag: "t".into(),
                    stage: stage(),
                    ticket: Some(9),
                    agent: "tara".into(),
                    run_kind: RunKind::Review,
                    round: 2,
                    review_role: Some("security".into()),
                },
                r#""kind":"run","tag":"t","stage":"tdd","ticket":9,"agent":"tara","run_kind":"review","round":2,"review_role":"security""#,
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
        let recorded = entries.clone();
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
        // Each reads back as it was, also a line without the optional fields.
        for (line, entry) in lines.iter().zip(recorded) {
            let read: Line = serde_json::from_str(line).unwrap();
            assert_eq!(read.entry, entry, "{line}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    // The figures of one pipeline.

    fn at(at_ms: u64, event: Event) -> Line {
        let v = METRICS_VERSION;
        let entry = entry(event);
        Line { v, at_ms, entry }
    }

    fn started() -> Event {
        Event::Started {
            input: "fix login".into(),
            from: "tdd".into(),
            stages: vec![],
        }
    }

    /// The run `pipeline:7:<serial>`: its serial has the stage's place in it, as in `0:1`.
    fn run(serial: &str, ticket: Option<u64>, run_kind: RunKind, round: u32) -> Event {
        Event::Run {
            tag: format!("pipeline:7:{serial}"),
            stage: "tdd".into(),
            ticket,
            agent: "dev".into(),
            run_kind,
            round,
            review_role: None,
        }
    }

    fn verdict(verdict: Given) -> Event {
        Event::Verdict {
            tag: "pipeline:7:0:2".into(),
            verdict,
        }
    }

    fn asked() -> Event {
        Event::Asked {
            stage: "tdd".into(),
            phase: Phase::Gate,
        }
    }

    fn answered() -> Event {
        Event::Answered {
            answer: Answered::Yes,
        }
    }

    fn ended(outcome: Outcome) -> Event {
        Event::Ended { outcome }
    }

    /// The record of a run that took `duration_ms` after it queued for `queued_ms`.
    fn record(serial: &str, duration_ms: u64, queued_ms: u64) -> RunRecord {
        let json = format!(
            r#"{{"v":1,"agent":"dev","prompt":"p","ok":true,"tag":"pipeline:7:{serial}","duration_ms":{duration_ms},"queued_ms":{queued_ms}}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    fn timed(runs: usize, ms: u64) -> RunTime {
        RunTime {
            runs,
            not_timed: 0,
            ms,
        }
    }

    fn figures_of(log: &[Line], runs: &[RunRecord]) -> Figures {
        figures(7, log, runs).unwrap()
    }

    #[test]
    fn a_reviewed_stage_with_a_question_adds_up() {
        use RunKind::{Fix, Nits, Review, Work};
        let log = [
            at(1_000, started()),
            at(1_000, run("0:1", None, Work, 1)),
            at(1_100, run("0:2", None, Review, 1)),
            at(1_200, verdict(Given::Block)),
            at(1_200, run("0:3", None, Fix, 1)),
            at(1_300, run("0:4", None, Review, 2)),
            at(1_350, verdict(Given::PassWithNits)),
            at(1_350, run("0:5", None, Nits, 1)),
            at(1_400, run("0:6", None, Review, 2)),
            at(1_500, verdict(Given::Pass)),
            at(1_500, asked()),
            at(1_800, answered()),
            at(1_900, ended(Outcome::Completed)),
        ];
        let runs = [
            record("0:1", 90, 1),
            record("0:2", 80, 2),
            record("0:3", 70, 3),
            record("0:4", 40, 4),
            record("0:5", 30, 5),
            record("0:6", 20, 6),
        ];
        let found = figures_of(&log, &runs);
        let expected = Figures {
            id: 7,
            input: "fix login".into(),
            started_at_ms: 1_000,
            end: Some(End {
                outcome: Outcome::Completed,
                took_ms: 900,
            }),
            pull_requests: 0,
            agent: [
                (Work, timed(1, 90)),
                (Review, timed(3, 140)),
                (Fix, timed(1, 70)),
                (Nits, timed(1, 30)),
            ],
            queued_ms: 21,
            waited: Waited {
                questions: 1,
                open: 0,
                ms: 300,
                longest_ms: 300,
            },
            reviews: 3,
            blocked: 1,
            fix_rounds: 1,
            nit_rounds: 1,
        };
        assert_eq!(found, expected);
        assert_eq!(found.agent_time(), timed(6, 330));
    }

    #[test]
    fn a_pools_overlapping_runs_add_up_to_more_than_it_took() {
        let log = [
            at(0, started()),
            at(0, run("0:1", Some(1), RunKind::Work, 1)),
            at(0, run("0:2", Some(2), RunKind::Work, 1)),
            at(80, run("0:3", Some(1), RunKind::Fix, 1)),
            at(80, run("0:4", Some(2), RunKind::Fix, 1)),
            at(90, run("0:5", Some(2), RunKind::Fix, 2)),
            // Another stage's first fix round, though the stages share a name.
            at(95, run("1:6", None, RunKind::Fix, 1)),
            at(97, Event::Shipped { ticket: 1 }),
            at(98, Event::Shipped { ticket: 2 }),
            at(100, ended(Outcome::Failed)),
        ];
        let runs = [record("0:1", 80, 0), record("0:2", 70, 10)];
        let found = figures_of(&log, &runs);
        let end = found.end.unwrap();
        assert_eq!((end.outcome, end.took_ms), (Outcome::Failed, 100));
        assert_eq!(found.agent[0].1, timed(2, 150));
        assert_eq!((found.queued_ms, found.pull_requests), (10, 2));
        assert_eq!((found.fix_rounds, found.nit_rounds), (4, 0));
    }

    #[test]
    fn a_run_without_a_record_or_without_times_is_not_timed() {
        let log = [
            at(0, started()),
            at(0, run("0:1", None, RunKind::Work, 1)),
            at(5, run("0:2", None, RunKind::Work, 1)),
            at(9, run("0:3", None, RunKind::Work, 1)),
            at(10, ended(Outcome::Stopped)),
        ];
        let mut old = record("0:2", 0, 0);
        (old.duration_ms, old.queued_ms) = (None, None);
        let found = figures_of(&log, &[record("0:1", 4, 0), old]);
        let expected = RunTime {
            runs: 3,
            not_timed: 2,
            ms: 4,
        };
        assert_eq!(found.agent_time(), expected);
        assert_eq!(found.end.unwrap().outcome, Outcome::Stopped);
    }

    #[test]
    fn a_restart_goes_on_with_the_same_fix_round_and_the_same_question() {
        let log = [
            at(0, started()),
            at(10, run("0:1", None, RunKind::Fix, 1)),
            // Hakoniwa was closed during the fix, then during the question.
            at(50, run("0:2", None, RunKind::Fix, 1)),
            at(60, asked()),
            at(500, asked()),
            at(560, answered()),
            at(600, asked()),
            at(610, answered()),
            at(620, ended(Outcome::Completed)),
        ];
        let found = figures_of(&log, &[record("0:1", 5, 0), record("0:2", 9, 0)]);
        assert_eq!(found.fix_rounds, 1);
        assert_eq!(found.agent_time(), timed(2, 14));
        let expected = Waited {
            questions: 2,
            open: 0,
            ms: 510,
            longest_ms: 500,
        };
        assert_eq!(found.waited, expected);
    }

    #[test]
    fn a_pipeline_that_hasnt_ended_has_its_figures_so_far() {
        let log = [
            at(100, started()),
            at(100, run("0:1", None, RunKind::Work, 1)),
            // The clock was set back: without an end, a wait still counts in full.
            at(10, asked()),
            at(30, answered()),
            at(40, asked()),
        ];
        let found = figures_of(&log, &[record("0:1", 8, 0)]);
        assert_eq!(found.end, None);
        assert_eq!(found.agent_time(), timed(1, 8));
        let expected = Waited {
            questions: 2,
            open: 1,
            ms: 20,
            longest_ms: 20,
        };
        assert_eq!(found.waited, expected);
    }

    #[test]
    fn a_clock_set_back_gives_no_negative_time_and_no_wait_longer_than_it_took() {
        let ended_at = |end, waits: &[(u64, u64)]| {
            let mut log = vec![at(1_000, started())];
            for &(from, to) in waits {
                log.extend([at(from, asked()), at(to, answered())]);
            }
            log.push(at(end, ended(Outcome::Completed)));
            let found = figures_of(&log, &[]);
            let took = found.end.unwrap().took_ms;
            (took, found.waited.ms, found.waited.longest_ms)
        };
        assert_eq!(ended_at(400, &[(1_100, 1_300)]), (0, 0, 0));
        assert_eq!(ended_at(1_100, &[(1_900, 950)]), (100, 0, 0));
        // Only the part between the start and the end counts.
        assert_eq!(ended_at(1_100, &[(900, 1_050)]), (100, 50, 50));
        assert_eq!(ended_at(1_100, &[(1_080, 1_500)]), (100, 20, 20));
        // Two waits that the clock puts at the same time.
        let twice = [(1_010, 1_090), (1_020, 1_080)];
        assert_eq!(ended_at(1_100, &twice), (100, 100, 80));
    }

    #[test]
    fn a_pipeline_that_ends_with_a_question_open_waited_until_then() {
        let log = [
            at(0, started()),
            at(10, asked()),
            at(30, ended(Outcome::Stopped)),
        ];
        let waited = figures_of(&log, &[]).waited;
        assert_eq!((waited.questions, waited.open, waited.ms), (1, 0, 20));
    }

    #[test]
    fn a_pipeline_whose_start_was_lost_goes_by_its_id() {
        let found = figures_of(&[at(9, ended(Outcome::Completed))], &[]);
        assert_eq!(found.input, "pipeline 7");
        assert_eq!((found.started_at_ms, found.end.unwrap().took_ms), (7, 2));
        assert_eq!(figures(8, &[at(9, asked())], &[]), None);
    }

    /// A small seeded generator (xorshift), so the laws need no new dependency.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn event(&mut self, serial: usize) -> Event {
            let kinds = [RunKind::Work, RunKind::Review, RunKind::Fix, RunKind::Nits];
            let verdicts = [Given::Pass, Given::PassWithNits, Given::Block, Given::None];
            match self.below(6) {
                0 | 1 => {
                    let kind = kinds[self.below(4) as usize];
                    let ticket = Some(self.below(3)).filter(|t| *t > 0);
                    run(&format!("0:{serial}"), ticket, kind, 1)
                }
                2 => verdict(verdicts[self.below(4) as usize]),
                3 | 4 => asked(),
                _ => answered(),
            }
        }

        /// A pipeline's lines, at times in any order, and the records of most of its runs.
        fn pipeline(&mut self) -> (Vec<Line>, Vec<RunRecord>) {
            let mut log = vec![at(self.below(1_000), started())];
            for serial in 0..self.below(20) as usize {
                let event = self.event(serial);
                log.push(at(self.below(1_000), event));
            }
            if self.below(4) > 0 {
                log.push(at(self.below(1_000), ended(Outcome::Completed)));
            }
            let mut runs = Vec::new();
            for serial in 0..20 {
                if self.below(4) > 0 {
                    let (took, queued) = (self.below(500), self.below(50));
                    runs.push(record(&format!("0:{serial}"), took, queued));
                }
            }
            (log, runs)
        }
    }

    #[test]
    fn the_laws_of_the_figures_hold_over_random_pipelines() {
        for seed in 1..2_000 {
            let mut rng = Rng(seed);
            let (mut log, mut runs) = rng.pipeline();
            let found = figures_of(&log, &runs);

            // Agent time is the sum of its four parts: every recorded run is in one of them.
            let tag = |l: &Line| match &l.entry.event {
                Event::Run { tag, .. } => Some(tag.clone()),
                _ => None,
            };
            let tags: Vec<String> = log.iter().filter_map(tag).collect();
            let ran = runs
                .iter()
                .filter(|r| tags.contains(r.tag.as_ref().unwrap()));
            let ms: u64 = ran.filter_map(|r| r.duration_ms).sum();
            let parts: u64 = found.agent.iter().map(|(_, t)| t.ms).sum();
            assert_eq!((found.agent_time().ms, parts), (ms, ms), "seed {seed}");
            assert_eq!(found.agent_time().runs, tags.len(), "seed {seed}");

            // Waiting for you is never more than the time it took.
            if let Some(end) = found.end {
                assert!(found.waited.ms <= end.took_ms, "seed {seed}: {found:?}");
            }
            assert!(found.waited.longest_ms <= found.waited.ms, "seed {seed}");

            // Asking a question again changes nothing.
            let open = log.iter().position(|l| l.entry.event == asked());
            if let Some(i) = open {
                log.insert(i + 1, at(rng.below(1_000), asked()));
                assert_eq!(figures_of(&log, &runs), found, "seed {seed}");
            }

            // Nor does what happens in another pipeline.
            let (others, other_runs) = rng.pipeline();
            for mut line in others {
                line.entry.pipeline = 8;
                if let Event::Run { tag, .. } = &mut line.entry.event {
                    *tag = tag.replace(":7:", ":8:");
                }
                let i = rng.below(log.len() as u64 + 1) as usize;
                log.insert(i, line);
            }
            runs.extend(other_runs.into_iter().map(|mut r| {
                r.tag = r.tag.map(|t| t.replace(":7:", ":8:"));
                r
            }));
            assert_eq!(figures_of(&log, &runs), found, "seed {seed}");
        }
    }

    // The figures as text.

    /// The example of the spec (#185).
    fn example() -> Figures {
        const MINUTE: u64 = 60_000;
        Figures {
            id: 1_798_270_200_000,
            input: "#42 and #45".into(),
            started_at_ms: 0,
            end: Some(End {
                outcome: Outcome::Completed,
                took_ms: 72 * MINUTE,
            }),
            pull_requests: 2,
            agent: [
                (RunKind::Work, timed(3, 31 * MINUTE)),
                (RunKind::Review, timed(4, 15 * MINUTE)),
                (RunKind::Fix, timed(2, 12 * MINUTE)),
                (RunKind::Nits, timed(0, 0)),
            ],
            queued_ms: 2 * MINUTE,
            waited: Waited {
                questions: 2,
                open: 0,
                ms: 14 * MINUTE,
                longest_ms: 11 * MINUTE,
            },
            reviews: 4,
            blocked: 2,
            fix_rounds: 2,
            nit_rounds: 0,
        }
    }

    /// Stands in for the local time zone, which differs between machines.
    fn half_past_two(_unix_ms: u64) -> String {
        "2026-12-26 14:30".into()
    }

    #[test]
    fn the_report_reads_as_in_the_spec() {
        let expected = "\
#42 and #45 · completed · 2 pull requests
Started 2026-12-26 14:30, took 1h 12m

Agent time      58m   (9 runs)
  work          31m   (3 runs)
  review        15m   (4 runs)
  fix           12m   (2 runs)
Queued           2m
Waited for you  14m   (2 questions, longest 11m)

Reviews: 4, of which 2 blocked · fix rounds: 2 · nit rounds: 0
";
        assert_eq!(report(&example(), "pull request", half_past_two), expected);
    }

    #[test]
    fn the_report_of_a_pipeline_that_hasnt_ended_says_what_isnt_known_yet() {
        let mut figures = example();
        (figures.end, figures.pull_requests) = (None, 1);
        figures.agent[0].1 = RunTime {
            runs: 1,
            not_timed: 1,
            ms: 0,
        };
        figures.agent[3].1 = timed(1, 100 * 60 * 60_000);
        figures.waited = Waited {
            questions: 1,
            open: 1,
            ms: 0,
            longest_ms: 0,
        };
        let expected = "\
#42 and #45 · not ended · 1 pull request
Started 2026-12-26 14:30

Agent time      100h 27m   (8 runs, 1 not timed)
  work                0s   (1 run, 1 not timed)
  review             15m   (4 runs)
  fix                12m   (2 runs)
  nits           100h 0m   (1 run)
Queued                2m
Waited for you        0s   (1 question, 1 not answered yet)

Reviews: 4, of which 2 blocked · fix rounds: 2 · nit rounds: 0
";
        assert_eq!(report(&figures, "pull request", half_past_two), expected);
        for (outcome, word) in [(Outcome::Failed, "failed"), (Outcome::Stopped, "stopped")] {
            let took_ms = 0;
            figures.end = Some(End { outcome, took_ms });
            let text = report(&figures, "pull request", half_past_two);
            assert!(text.starts_with(&format!("#42 and #45 · {word} · ")));
        }
    }

    #[test]
    fn a_pipelines_input_reaches_the_terminal_without_escapes_or_bidi_overrides() {
        let mut figures = example();
        figures.input = "fix\u{1b}]52;c;aGk=\u{7} \u{1b}[31mthis\u{202e}\nnow".into();
        let text = report(&figures, "pull request", half_past_two);
        let first = text.lines().next().unwrap();
        let shown = "fix this⟨U+202E⟩ now · completed · 2 pull requests";
        assert_eq!(first, shown);
    }

    // The list.

    #[test]
    fn the_list_has_a_line_for_each_pipeline_in_columns() {
        let mut going = example();
        (going.id, going.end) = (7, None);
        going.started_at_ms = 60_000;
        going.input = "fix\u{1b}[31m\nthe\u{202e} login".into();
        let mut stopped = example();
        (stopped.input, stopped.started_at_ms) = ("#7".into(), 120_000);
        stopped.end = Some(End {
            outcome: Outcome::Stopped,
            took_ms: 5_000,
        });
        let minute = |unix_ms: u64| format!("14:3{}", unix_ms / 60_000);
        let expected = "            7  14:31  not ended          fix the⟨U+202E⟩ login
1798270200000  14:30  completed  1h 12m  #42 and #45
1798270200000  14:32  stopped        5s  #7
";
        assert_eq!(list(&[going, example(), stopped], minute), expected);
    }

    #[test]
    fn the_newest_pipeline_is_the_one_recorded_last_whatever_the_clock_said() {
        let of = |pipeline, at_ms, event| {
            let mut line = at(at_ms, event);
            line.entry.pipeline = pipeline;
            line
        };
        let log = [
            of(900, 900, started()),
            of(950, 950, started()),
            // The clock was set back.
            of(100, 100, started()),
            of(900, 990, ended(Outcome::Completed)),
        ];
        assert_eq!(newest_first(&log), [100, 950, 900]);
        assert_eq!(newest_first(&[]), [0; 0]);
    }

    // The figures as JSON.

    /// Written out in full, because scripts rely on every name in it.
    #[test]
    fn the_json_has_every_figure_with_times_in_milliseconds() {
        let mut figures = example();
        figures.agent[2].1.not_timed = 1;
        let expected = json!({
            "v": 1,
            "pipeline": 1_798_270_200_000_u64,
            "input": "#42 and #45",
            "started_at_ms": 0,
            "outcome": "completed",
            "took_ms": 4_320_000,
            "pull_requests": 2,
            "agent": {
                "total": {"runs": 9, "not_timed": 1, "ms": 3_480_000},
                "work": {"runs": 3, "not_timed": 0, "ms": 1_860_000},
                "review": {"runs": 4, "not_timed": 0, "ms": 900_000},
                "fix": {"runs": 2, "not_timed": 1, "ms": 720_000},
                "nits": {"runs": 0, "not_timed": 0, "ms": 0},
            },
            "queued_ms": 120_000,
            "waited": {"questions": 2, "open": 0, "ms": 840_000, "longest_ms": 660_000},
            "reviews": 4,
            "blocked": 2,
            "fix_rounds": 2,
            "nit_rounds": 0,
        });
        assert_eq!(json(&figures), expected);
    }

    #[test]
    fn the_json_of_a_pipeline_that_hasnt_ended_has_no_outcome_and_a_clean_input() {
        let mut figures = example();
        figures.end = None;
        figures.input = "fix\u{1b}[31m\nthe\u{202e} login".into();
        let found = json(&figures);
        assert_eq!(found["input"], "fix the⟨U+202E⟩ login");
        for name in ["outcome", "took_ms"] {
            assert_eq!(found.get(name), Some(&Value::Null), "{name}");
        }
    }

    #[test]
    fn a_time_is_shown_in_its_nearest_minute_or_second() {
        let cases = [
            (0, "0s"),
            (499, "0s"),
            (59_499, "59s"),
            (59_500, "1m"),
            (89_999, "1m"),
            (90_000, "2m"),
            (3_569_999, "59m"),
            (3_570_000, "1h 0m"),
            (4_320_000, "1h 12m"),
        ];
        for (ms, text) in cases {
            assert_eq!(length(ms), text, "{ms}");
        }
        assert!(length(u64::MAX).ends_with('m'));
    }

    // Reading the two files.

    #[test]
    fn lines_that_cant_be_read_are_skipped_and_counted() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-lines-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("metrics.jsonl");
        let read = || read_lines::<Line>(&file);
        assert_eq!(read().unwrap(), (vec![], 0), "no file yet");

        let known = at(5, ended(Outcome::Completed));
        MetricsLog::new(&file).append(vec![known.entry.clone()], 5);
        let mut bytes = fs::read(&file).unwrap();
        // A kind of a later version, no JSON, and a line cut off inside a character.
        bytes.extend(b"{\"v\":1,\"at_ms\":6,\"pipeline\":7,\"kind\":\"napped\"}\nnope\n");
        bytes.extend(
            b"{\"v\":1,\"at_ms\":7,\"pipeline\":7,\"kind\":\"started\",\"input\":\"\xe3\x81",
        );
        fs::write(&file, bytes).unwrap();
        assert_eq!(read().unwrap(), (vec![known], 3));

        let error = read_lines::<Line>(&dir).unwrap_err().to_string();
        assert!(error.contains(&dir.display().to_string()), "{error}");
        let _ = fs::remove_dir_all(dir);
    }
}
