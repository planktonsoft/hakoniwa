//! The two-way approval gate: a requester (`hakoniwa gate`, or `hakoniwa hook --gate`)
//! puts an approval with a `request_id` into the events file, then waits for the TUI to
//! write the matching decision when the human presses Y or N.
//!
//! The gate never wedges an agent. If no Hakoniwa TUI is running (see [`is_alive`]),
//! nobody answers before the timeout, or the TUI closes while waiting, the result is
//! [`Outcome::NoAnswer`] and the agent falls back to asking in its own terminal.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::allow::AllowPattern;
use crate::config::ConfigError;
use crate::events::{WireEvent, append_wire_event};
use crate::flags::{Flag, Table};

/// How the human answered one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Approved,
    Rejected,
    /// No TUI, no answer in time, or the TUI closed: the agent should ask the usual way.
    NoAnswer,
}

/// A heartbeat older than this means the TUI is gone. The TUI refreshes it every second.
pub const ALIVE_FOR: Duration = Duration::from_secs(5);

/// The heartbeat file, next to the events file: `.hakoniwa/tui.alive` by default.
pub fn alive_file(events_path: &Path) -> PathBuf {
    events_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("tui.alive")
}

pub(crate) fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes the current time into the heartbeat file. The TUI calls this about once a second.
///
/// The time goes to a temporary file that is then renamed over the heartbeat, so a
/// requester never reads it half-written (empty) and wrongly decides the TUI is gone.
pub fn mark_alive(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    fs::write(&tmp, format!("{}\n", unix_secs()))?;
    fs::rename(&tmp, path)
}

/// Removes the heartbeat when the TUI quits, so requesters stop waiting at once.
pub fn clear_alive(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Whether a TUI wrote the heartbeat within [`ALIVE_FOR`].
pub fn is_alive(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    match text.trim().parse::<u64>() {
        Ok(stamp) => unix_secs().saturating_sub(stamp) <= ALIVE_FOR.as_secs(),
        Err(_) => false,
    }
}

/// A fresh id such as `req_18c2f0a9b3e1_4d2_1`: time, process and a counter, so two
/// hooks starting in the same instant still differ.
pub fn new_request_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "req_{:x}_{:x}_{:x}",
        nanos,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// The answer to one request, with the rule you made of it if you pressed `[A]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub outcome: Outcome,
    pub rule: Option<AllowPattern>,
}

impl From<Outcome> for Answer {
    fn from(outcome: Outcome) -> Self {
        Self {
            outcome,
            rule: None,
        }
    }
}

/// The decision for `request_id` in `decisions`, if it has been written yet.
fn find_decision(decisions: &Path, request_id: &str) -> Option<Answer> {
    /// The fields the gate needs. Reading only these lets any program answer a request
    /// (the TUI also writes `summary` and `branch`; see [`crate::events::WireDecision`]).
    #[derive(serde::Deserialize)]
    struct Line {
        accepted: bool,
        request_id: Option<String>,
        rule: Option<serde_json::Value>,
    }
    let text = fs::read_to_string(decisions).ok()?;
    let line = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .find(|d| d.request_id.as_deref() == Some(request_id))?;
    if !line.accepted {
        return Some(Outcome::Rejected.into());
    }
    Some(Answer {
        outcome: Outcome::Approved,
        // One it can't read still approves this request.
        rule: line.rule.and_then(|r| serde_json::from_value(r).ok()),
    })
}

/// Waits for the decision on `request_id`, checking every `poll`. Gives up with
/// [`Outcome::NoAnswer`] after `timeout`, or as soon as `still_alive` says the TUI is gone.
pub fn wait_for_decision(
    decisions: &Path,
    request_id: &str,
    timeout: Duration,
    poll: Duration,
    still_alive: impl Fn() -> bool,
) -> Answer {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(answer) = find_decision(decisions, request_id) {
            return answer;
        }
        if Instant::now() >= deadline || !still_alive() {
            return Outcome::NoAnswer.into();
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// How often a waiting requester looks for its decision.
const POLL: Duration = Duration::from_millis(100);

/// Asks the human at the TUI to approve `summary` for `agent`, and waits up to `timeout`.
///
/// Returns [`Outcome::NoAnswer`] at once, writing nothing, when no TUI is running. When
/// nobody answers in time, the request is withdrawn so it doesn't linger in the queue.
pub fn request(
    events: &Path,
    decisions: &Path,
    agent: &str,
    summary: &str,
    branch: &str,
    timeout: Duration,
) -> Result<Outcome, ConfigError> {
    let tool = GatedTool::default();
    request_with_tool(events, decisions, agent, summary, branch, tool, timeout).map(|a| a.outcome)
}

/// The tool call a request is about, so `[A]` Always Allow can remember it.
#[derive(Clone, Copy, Debug, Default)]
pub struct GatedTool<'a> {
    pub name: Option<&'a str>,
    /// For a shell tool: its whole command.
    pub command: Option<&'a str>,
    /// For an edit: see [`WireEvent::protected_or_outside`].
    pub protected_or_outside: Option<bool>,
}

/// Like [`request`], also saying which tool call it is about.
pub fn request_with_tool(
    events: &Path,
    decisions: &Path,
    agent: &str,
    summary: &str,
    branch: &str,
    tool: GatedTool,
    timeout: Duration,
) -> Result<Answer, ConfigError> {
    let alive = alive_file(events);
    if !is_alive(&alive) {
        return Ok(Outcome::NoAnswer.into());
    }
    let id = new_request_id();
    append_wire_event(
        events,
        &WireEvent {
            agent: Some(agent.to_string()),
            approval: Some(summary.to_string()),
            branch: Some(branch.to_string()),
            request_id: Some(id.clone()),
            run_id: std::env::var(crate::dispatch::RUN_ENV)
                .ok()
                .filter(|r| !r.is_empty()),
            tool: tool.name.map(str::to_string),
            command: tool.command.map(str::to_string),
            protected_or_outside: tool.protected_or_outside,
            expires_at: Some(unix_secs().saturating_add(timeout.as_secs())),
            ..WireEvent::default()
        },
    )?;
    let answer = wait_for_decision(decisions, &id, timeout, POLL, || is_alive(&alive));
    if answer.outcome == Outcome::NoAnswer {
        let _ = append_wire_event(
            events,
            &WireEvent {
                request_id: Some(id),
                withdraw: Some(true),
                ..WireEvent::default()
            },
        );
    }
    Ok(answer)
}

/// Options for `hakoniwa gate`, the approval gate for scripts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateOptions {
    pub agent: String,
    pub summary: String,
    /// Label shown next to the summary; defaults to the current git branch.
    pub branch: Option<String>,
    pub timeout: Duration,
    pub events_path: Option<PathBuf>,
    pub decisions_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

const FLAGS: Table<GateOptions> = Table {
    kind: "gate flag",
    word: None,
    flags: &[
        Flag::value(&["--agent", "-a"], |o, v| {
            o.agent = v;
            Ok(())
        }),
        Flag::value(&["--summary", "-s"], |o, v| {
            o.summary = v;
            Ok(())
        }),
        Flag::value(&["--branch", "-b"], |o, v| {
            o.branch = Some(v);
            Ok(())
        }),
        Flag::value(&["--timeout", "-t"], |o, v| {
            o.timeout = parse_seconds("--timeout", &v)?;
            Ok(())
        }),
        Flag::value(&["--events", "-e"], |o, v| {
            o.events_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--decisions"], |o, v| {
            o.decisions_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
    ],
};

/// The value of a flag that takes a time in seconds.
pub(crate) fn parse_seconds(flag: &str, raw: &str) -> Result<Duration, ConfigError> {
    raw.parse()
        .map(Duration::from_secs)
        .map_err(|_| ConfigError::new(format!("{flag} '{raw}' must be a number of seconds")))
}

/// Parses the arguments after `gate`.
pub fn parse_args(args: &[String]) -> Result<GateOptions, ConfigError> {
    let mut opts = GateOptions {
        agent: String::new(),
        summary: String::new(),
        branch: None,
        timeout: crate::hook::DEFAULT_GATE_TIMEOUT,
        events_path: None,
        decisions_path: None,
        config_path: None,
    };
    FLAGS.parse(args, &mut opts)?;
    if opts.agent.trim().is_empty() {
        return Err(ConfigError::new("gate needs --agent <id>"));
    }
    if opts.summary.trim().is_empty() {
        return Err(ConfigError::new("gate needs --summary <what to approve>"));
    }
    Ok(opts)
}

/// Runs `hakoniwa gate`: asks for approval and waits for the answer.
pub fn run(opts: &GateOptions) -> Result<Outcome, ConfigError> {
    let config = opts.config_path.as_deref();
    let events = crate::events::resolve_events_path(opts.events_path.clone(), config)?;
    let decisions = crate::events::resolve_decisions_path(opts.decisions_path.clone(), config)?;
    let branch = opts.branch.clone().unwrap_or_else(current_branch);
    request(
        &events,
        &decisions,
        &opts.agent,
        &opts.summary,
        &branch,
        opts.timeout,
    )
}

/// What `hakoniwa gate` says about the answer.
pub fn describe(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Approved => "approved",
        Outcome::Rejected => "rejected",
        Outcome::NoAnswer => "no answer (Hakoniwa isn't running, or nobody pressed Y/N in time)",
    }
}

/// The exit status of `hakoniwa gate`: 0 approved, 2 rejected, 3 no answer (no TUI running,
/// or nobody answered in time), so a script can choose what to do then.
pub fn exit_code(outcome: Outcome) -> i32 {
    match outcome {
        Outcome::Approved => 0,
        Outcome::Rejected => 2,
        Outcome::NoAnswer => 3,
    }
}

/// The git branch of the current folder, or `-`.
fn current_branch() -> String {
    git_branch(Path::new(".")).unwrap_or_else(|| "-".to_string())
}

/// The branch checked out in `dir`, read from git's files (no `git` process).
pub(crate) fn git_branch(dir: &Path) -> Option<String> {
    let head = fs::read_to_string(git_dir(dir)?.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string)
}

/// The git folder of the checkout at `dir`. In a linked worktree `.git` is a file that points
/// at it.
fn git_dir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if !dot_git.is_file() {
        return Some(dot_git);
    }
    let pointer = fs::read_to_string(&dot_git).ok()?;
    Some(dir.join(pointer.trim().strip_prefix("gitdir:")?.trim()))
}

/// The main checkout that the linked worktree at `dir` belongs to. `None` if it isn't one, or
/// if the repository doesn't know it: anyone can write a `.git` file that names a repository.
pub(crate) fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let git = fs::canonicalize(git_dir(dir)?).ok()?;
    let common = named_in(&git, "commondir").filter(|c| is_known_worktree(dir, &git, c))?;
    // A bare repository has no checkout of its own: its folder stands for the project.
    let bare = !common.ends_with(".git");
    common
        .ancestors()
        .nth(usize::from(!bare))
        .map(Path::to_path_buf)
}

/// Whether the repository at `common` lists the worktree at `dir`, with the git folder `git`.
fn is_known_worktree(dir: &Path, git: &Path, common: &Path) -> bool {
    // Not resolved itself: a `.git` that is a symlink to a worktree's isn't that worktree.
    let dot_git = fs::canonicalize(dir).ok().map(|d| d.join(".git"));
    git.parent() == Some(&common.join("worktrees"))
        && dot_git.is_some()
        && named_in(git, "gitdir") == dot_git
}

/// The path that a file in git's folder holds.
fn named_in(git: &Path, file: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(git.join(file)).ok()?;
    fs::canonicalize(git.join(text.trim())).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::events::WireDecision;
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn a_decision_needs_only_its_id_and_answer() {
        let dir = temp_dir("minimal");
        let decisions = dir.join("decisions.jsonl");
        fs::write(
            &decisions,
            "{\"v\":1,\"accepted\":false,\"request_id\":\"req_a\"}\nnot json\n",
        )
        .unwrap();
        assert_eq!(
            find_decision(&decisions, "req_a"),
            Some(Outcome::Rejected.into())
        );
        assert_eq!(find_decision(&decisions, "req_b"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hakoniwa-gate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_heartbeat_being_rewritten_never_reads_as_dead() {
        let dir = temp_dir("alive_race");
        let alive = alive_file(&dir.join("events.jsonl"));
        mark_alive(&alive).unwrap();
        let writer = {
            let alive = alive.clone();
            std::thread::spawn(move || {
                for _ in 0..2000 {
                    mark_alive(&alive).unwrap();
                }
            })
        };
        while !writer.is_finished() {
            assert!(is_alive(&alive), "read the heartbeat half-written");
        }
        writer.join().unwrap();
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "only tui.alive, no temporary files");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_heartbeat_shows_whether_the_tui_is_running() {
        let dir = temp_dir("alive");
        let events = dir.join(".hakoniwa/events.jsonl");
        let alive = alive_file(&events);
        assert_eq!(alive, dir.join(".hakoniwa/tui.alive"));
        assert!(!is_alive(&alive), "no file yet");

        mark_alive(&alive).unwrap();
        assert!(is_alive(&alive));

        // A heartbeat older than ALIVE_FOR means the TUI stopped (it crashed or was killed).
        fs::write(
            &alive,
            format!("{}\n", unix_secs() - ALIVE_FOR.as_secs() - 5),
        )
        .unwrap();
        assert!(!is_alive(&alive));

        mark_alive(&alive).unwrap();
        clear_alive(&alive);
        assert!(!is_alive(&alive));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_matching_decision_is_found_among_others() {
        let dir = temp_dir("match");
        let decisions = dir.join("decisions.jsonl");
        fs::write(
            &decisions,
            concat!(
                r#"{"v":1,"accepted":true,"summary":"old","branch":"main"}"#,
                "\n",
                "not json\n",
                r#"{"v":1,"accepted":true,"summary":"x","branch":"main","request_id":"req_other"}"#,
                "\n",
                r#"{"v":1,"accepted":false,"summary":"y","branch":"main","request_id":"req_me"}"#,
                "\n",
            ),
        )
        .unwrap();
        let wait = |id: &str| {
            wait_for_decision(
                &decisions,
                id,
                Duration::from_millis(200),
                Duration::from_millis(10),
                || true,
            )
        };
        assert_eq!(wait("req_me"), Outcome::Rejected.into());
        assert_eq!(wait("req_other"), Outcome::Approved.into());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_decision_written_while_waiting_is_picked_up() {
        let dir = temp_dir("later");
        let decisions = dir.join("decisions.jsonl");
        let path = decisions.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            fs::write(
                &path,
                concat!(
                    r#"{"v":1,"accepted":true,"summary":"s","branch":"b","request_id":"req_late"}"#,
                    "\n"
                ),
            )
            .unwrap();
        });
        let outcome = wait_for_decision(
            &decisions,
            "req_late",
            Duration::from_secs(5),
            Duration::from_millis(10),
            || true,
        );
        writer.join().unwrap();
        assert_eq!(outcome, Outcome::Approved.into());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_answer_when_the_time_runs_out_or_the_tui_closes() {
        let dir = temp_dir("timeout");
        let decisions = dir.join("decisions.jsonl");
        let start = Instant::now();
        let outcome = wait_for_decision(
            &decisions,
            "req_x",
            Duration::from_millis(80),
            Duration::from_millis(10),
            || true,
        );
        assert_eq!(outcome, Outcome::NoAnswer.into());
        assert!(start.elapsed() >= Duration::from_millis(80));

        let start = Instant::now();
        let outcome = wait_for_decision(
            &decisions,
            "req_x",
            Duration::from_secs(30),
            Duration::from_millis(10),
            || false,
        );
        assert_eq!(outcome, Outcome::NoAnswer.into());
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "stops as soon as the TUI is gone"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Stands in for the human at the TUI: waits for an unanswered request in `events`,
    /// then writes its decision to `decisions`, as pressing Y or N does.
    pub(crate) fn answer_next_request(
        events: PathBuf,
        decisions: PathBuf,
        accepted: bool,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for _ in 0..500 {
                let answered = fs::read_to_string(&decisions).unwrap_or_default();
                let pending = fs::read_to_string(&events)
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|l| serde_json::from_str::<crate::events::WireEvent>(l).ok())
                    .filter(|e| e.approval.is_some())
                    .filter_map(|e| e.request_id)
                    .find(|id| !answered.contains(id.as_str()));
                if let Some(id) = pending {
                    let d = WireDecision {
                        v: 1,
                        accepted,
                        summary: "s".into(),
                        branch: "b".into(),
                        request_id: Some(id),
                        always: None,
                        rule: None,
                    };
                    crate::events::append_decision(&decisions, &d).unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no request appeared");
        })
    }

    #[test]
    fn an_answer_brings_the_rule_made_with_it() {
        let dir = temp_dir("rule");
        let decisions = dir.join("decisions.jsonl");
        fs::write(
            &decisions,
            concat!(
                r#"{"accepted":true,"request_id":"a","rule":{"shell_prefix":["cargo","test"]}}"#,
                "\n",
                r#"{"accepted":true,"request_id":"b","rule":{"from_the_future":1}}"#,
                "\n",
                r#"{"accepted":false,"request_id":"c","rule":"workspace_edits"}"#,
                "\n",
            ),
        )
        .unwrap();
        let rule = AllowPattern::ShellPrefix(vec!["cargo".into(), "test".into()]);
        let answer = |id| find_decision(&decisions, id).unwrap();
        assert_eq!(answer("a").rule, Some(rule));
        assert_eq!(answer("b"), Outcome::Approved.into());
        assert_eq!(answer("c"), Outcome::Rejected.into());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_running_tui_a_request_returns_at_once_and_writes_nothing() {
        let dir = temp_dir("nobody");
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        let start = Instant::now();
        let outcome = request(
            &events,
            &decisions,
            "mina",
            "Run rm -rf target",
            "main",
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(outcome, Outcome::NoAnswer);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!events.exists(), "nothing to show when nobody is watching");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answered_request_comes_back_approved_or_rejected() {
        let dir = temp_dir("answered");
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        mark_alive(&alive_file(&events)).unwrap();
        for accepted in [true, false] {
            let human = answer_next_request(events.clone(), decisions.clone(), accepted);
            let outcome = request(
                &events,
                &decisions,
                "mina",
                "Push to main",
                "main",
                Duration::from_secs(10),
            )
            .unwrap();
            human.join().unwrap();
            assert_eq!(
                outcome,
                if accepted {
                    Outcome::Approved
                } else {
                    Outcome::Rejected
                }
            );
        }
        let posted = fs::read_to_string(&events).unwrap();
        assert_eq!(posted.lines().count(), 2);
        assert!(
            posted.contains(r#""agent":"mina""#) && posted.contains(r#""approval":"Push to main""#)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unanswered_request_is_withdrawn() {
        let dir = temp_dir("withdrawn");
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        mark_alive(&alive_file(&events)).unwrap();
        let outcome = request(
            &events,
            &decisions,
            "mina",
            "Run make",
            "main",
            Duration::from_millis(300),
        )
        .unwrap();
        assert_eq!(outcome, Outcome::NoAnswer);
        let lines: Vec<crate::events::WireEvent> = fs::read_to_string(&events)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].withdraw, Some(true));
        assert_eq!(lines[1].request_id, lines[0].request_id);
        let _ = fs::remove_dir_all(&dir);
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn gate_command_flags_parse() {
        let o = parse_args(&args(&[
            "--agent",
            "mina",
            "--summary",
            "Deploy",
            "--branch",
            "rel",
            "--timeout",
            "30",
            "--events",
            "e.jsonl",
            "--decisions",
            "d.jsonl",
            "--config",
            "h.toml",
        ]))
        .unwrap();
        assert_eq!(o.agent, "mina");
        assert_eq!(o.summary, "Deploy");
        assert_eq!(o.branch.as_deref(), Some("rel"));
        assert_eq!(o.timeout, Duration::from_secs(30));
        assert_eq!(o.events_path, Some(PathBuf::from("e.jsonl")));
        assert_eq!(o.decisions_path, Some(PathBuf::from("d.jsonl")));
        assert_eq!(o.config_path, Some(PathBuf::from("h.toml")));

        let d = parse_args(&args(&["-a", "ren", "-s", "Ship it"])).unwrap();
        assert_eq!(d.timeout, crate::hook::DEFAULT_GATE_TIMEOUT);
        assert_eq!(d.branch, None);

        let err = |v: &[&str]| parse_args(&args(v)).unwrap_err().to_string();
        assert!(err(&["--summary", "x"]).contains("--agent"));
        assert!(err(&["--agent", "x"]).contains("--summary"));
        assert!(err(&["-a", "x", "-s", "y", "--timeout", "soon"]).contains("--timeout"));
        assert!(err(&["-a", "x", "-s", "y", "--bogus"]).contains("--bogus"));
    }

    #[test]
    fn gate_command_exit_codes() {
        assert_eq!(exit_code(Outcome::Approved), 0);
        assert_eq!(exit_code(Outcome::Rejected), 2);
        assert_eq!(exit_code(Outcome::NoAnswer), 3);

        let dir = temp_dir("cli");
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        let opts = parse_args(&args(&["-a", "mina", "-s", "Deploy", "--timeout", "10"]))
            .map(|o| GateOptions {
                events_path: Some(events.clone()),
                decisions_path: Some(decisions.clone()),
                ..o
            })
            .unwrap();
        assert_eq!(run(&opts).unwrap(), Outcome::NoAnswer, "no TUI running");
        mark_alive(&alive_file(&events)).unwrap();
        let human = answer_next_request(events.clone(), decisions.clone(), true);
        assert_eq!(run(&opts).unwrap(), Outcome::Approved);
        human.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_branch_is_read_in_a_repo_and_in_a_linked_worktree() {
        let dir = temp_dir("branch");
        fs::create_dir_all(dir.join("repo/.git/worktrees/wt")).unwrap();
        fs::write(dir.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            dir.join("repo/.git/worktrees/wt/HEAD"),
            "ref: refs/heads/hakoniwa/dev\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("wt")).unwrap();
        let pointer = format!("gitdir: {}\n", dir.join("repo/.git/worktrees/wt").display());
        fs::write(dir.join("wt/.git"), pointer).unwrap();
        fs::create_dir_all(dir.join("rel")).unwrap();
        fs::write(dir.join("rel/.git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();

        assert_eq!(git_branch(&dir.join("repo")).as_deref(), Some("main"));
        assert_eq!(git_branch(&dir.join("wt")).as_deref(), Some("hakoniwa/dev"));
        assert_eq!(
            git_branch(&dir.join("rel")).as_deref(),
            Some("hakoniwa/dev")
        );
        assert_eq!(git_branch(&dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_ids_are_unique() {
        let a = new_request_id();
        let b = new_request_id();
        assert!(a.starts_with("req_"), "{a}");
        assert_ne!(a, b);
    }
}
