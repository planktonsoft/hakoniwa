//! Starting agents from Hakoniwa (#9).
//!
//! A run starts the agent's harness headless in the agent's worktree, with
//! `HAKONIWA_AGENT_ID` set.
//!
//! - **Claude Code** (`claude -p … --output-format stream-json`) gets Hakoniwa's own hooks
//!   through `--settings`. So the run animates the right avatar, and every permission request
//!   waits for Y/N at the approval gate (headless Claude denies what nothing approves).
//! - **Gemini CLI** (`gemini --prompt=… --output-format stream-json`) can't be handed hooks
//!   for one run: it reads an extra settings file only when root owns it. So Hakoniwa animates
//!   the avatar from the run's own stream instead. Gemini keeps its own approval rules, and
//!   headless it denies every tool call that would need approval; the gate can't change that.
//! - **Antigravity** (`agy --output-format stream-json --print=…`) can't be handed hooks for
//!   one run either: its `--settings` refuses a `hooks` key. So it is animated from its stream
//!   too. Headless, agy doesn't stop to ask: tools run as its own permission settings allow,
//!   and the gate never sees them.
//!
//! Each agent runs one prompt at a time; more wait in its queue. A finished run's result and
//! session id go to `.hakoniwa/runs.jsonl`, so a later prompt can resume that session.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{ConfigError, Harness, ModelPrice, PermissionMode, Station, StudioConfig};
use crate::events::WireEvent;
use crate::flags::{Flag, Table};
use crate::hook;
use crate::skills::{RunSkills, SkillIndex};
use crate::usage::{Cost, Tokens, UsageDelta, UsageTotal, Usd};

/// Set on every agent Hakoniwa starts. Hooks without `--run` (from `hakoniwa connect`) see it
/// and stand down, so the run's own hooks are the only ones that report.
pub const RUN_ENV: &str = "HAKONIWA_RUN_ID";
/// Overrides the `claude` program Hakoniwa starts.
pub const CLAUDE_BIN_ENV: &str = "HAKONIWA_CLAUDE_BIN";
/// Overrides the `gemini` program Hakoniwa starts.
pub const GEMINI_BIN_ENV: &str = "HAKONIWA_GEMINI_BIN";
/// Overrides the `agy` program Hakoniwa starts.
pub const AGY_BIN_ENV: &str = "HAKONIWA_AGY_BIN";
/// Overrides the `codex` program Hakoniwa starts.
pub const CODEX_BIN_ENV: &str = "HAKONIWA_CODEX_BIN";
/// Overrides the `opencode` program Hakoniwa starts.
pub const OPENCODE_BIN_ENV: &str = "HAKONIWA_OPENCODE_BIN";
const RUN_VERSION: u32 = 1;
/// How long a cancelled run gets to exit after SIGTERM before it is killed.
const KILL_GRACE: Duration = Duration::from_secs(3);
/// How long a failed run waits for the rest of its stderr. Something it left running can hold
/// it open for much longer.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// Lines of stderr kept to explain a failed run.
const STDERR_TAIL: usize = 20;

/// Which session a run continues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resume {
    /// A fresh session.
    New,
    /// The agent's most recent session, looked up when the run starts.
    Last,
    /// This session id.
    Session(String),
}

/// One prompt for one agent.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpec {
    pub agent_id: String,
    pub harness: Option<Harness>,
    pub model: Option<String>,
    /// What `[pricing]` says `model` costs, if anything.
    pub price: Option<ModelPrice>,
    /// Claude Code's `--effort`, or Codex's `model_reasoning_effort`.
    pub effort: Option<String>,
    /// What the run may do without asking; for Claude, Gemini and Antigravity.
    pub permission_mode: PermissionMode,
    /// Folder to run in; created as a git worktree when missing. `None` runs in the project.
    pub worktree: Option<PathBuf>,
    /// Folder to run in instead of `worktree`, used as it is: whoever asked has made it.
    pub folder: Option<PathBuf>,
    /// Extra environment for the harness, on top of `HAKONIWA_AGENT_ID` and `HAKONIWA_RUN_ID`.
    pub env: Vec<(String, String)>,
    /// `[studio] plans_dir`, when tickets are local: the run may write there too, wherever it
    /// runs. Relative to the project, unless it is a full path.
    pub plans: Option<PathBuf>,
    /// Skills the agent's harness must see in that folder (`[[agents]] skills`).
    pub skills: Vec<String>,
    pub prompt: String,
    pub resume: Resume,
    /// Comes back in the run's result, so whoever asked can tell its runs apart.
    pub tag: Option<String>,
}

impl RunSpec {
    fn is_tagged(&self, tag: &str) -> bool {
        self.tag.as_deref() == Some(tag)
    }
}

/// Builds the run for `agent_id` from its `[[agents]]` entry. An agent that isn't in the
/// config (one that joined the office on its own) gets no harness, so it won't start.
pub fn spec_for(cfg: &StudioConfig, agent_id: &str, prompt: String, resume: Resume) -> RunSpec {
    let agent = cfg
        .agents
        .iter()
        .find(|a| a.id.eq_ignore_ascii_case(agent_id));
    RunSpec {
        agent_id: agent_id.to_string(),
        harness: agent.and_then(|a| a.harness),
        model: agent.and_then(|a| a.model.clone()),
        price: agent
            .and_then(|a| a.model.as_ref())
            .and_then(|model| cfg.pricing.get(model))
            .copied(),
        effort: agent.and_then(|a| a.effort.clone()),
        permission_mode: agent
            .and_then(|a| a.permission_mode)
            .unwrap_or(cfg.permission_mode),
        worktree: agent.and_then(|a| a.worktree.clone()),
        folder: None,
        env: Vec::new(),
        plans: cfg.local_plans().map(Path::to_path_buf),
        skills: agent.map(|a| a.skills.clone()).unwrap_or_default(),
        prompt,
        resume,
        tag: None,
    }
}

/// Where runs start and report. Every path is absolute, because runs work in other folders.
#[derive(Clone, Debug)]
pub struct RunPaths {
    pub project: PathBuf,
    pub events: PathBuf,
    pub decisions: PathBuf,
    pub runs_log: PathBuf,
    /// The `hakoniwa` the run's hooks call.
    pub hakoniwa_bin: PathBuf,
    pub claude_bin: PathBuf,
    pub gemini_bin: PathBuf,
    pub agy_bin: PathBuf,
    pub codex_bin: PathBuf,
    pub opencode_bin: PathBuf,
    /// Your home folder, for user and plugin skills an agent's `skills` name.
    pub home: Option<PathBuf>,
}

impl RunPaths {
    pub fn from_config(cfg: &StudioConfig) -> Result<Self, ConfigError> {
        let project = std::env::current_dir()
            .map_err(|e| ConfigError::with_cause("failed to read the current folder", e))?;
        let abs = |p: &Path| {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                project.join(p)
            }
        };
        let events = abs(&cfg.events_file);
        Ok(Self {
            runs_log: runs_log(&events),
            decisions: abs(&cfg.decisions_file),
            hakoniwa_bin: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("hakoniwa")),
            claude_bin: bin_from_env(CLAUDE_BIN_ENV, "claude"),
            gemini_bin: bin_from_env(GEMINI_BIN_ENV, "gemini"),
            agy_bin: bin_from_env(AGY_BIN_ENV, "agy"),
            codex_bin: bin_from_env(CODEX_BIN_ENV, "codex"),
            opencode_bin: bin_from_env(OPENCODE_BIN_ENV, "opencode"),
            home: std::env::var_os("HOME").map(PathBuf::from),
            events,
            project,
        })
    }
}

fn bin_from_env(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

/// Quotes `s` for the shell that runs hook commands.
fn shell_quote(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The `--settings` JSON for a run: Hakoniwa's hooks for `agent`, with permission requests
/// going to the approval gate.
pub fn hook_settings(paths: &RunPaths, agent: &str) -> String {
    let base = format!(
        "{} hook --agent {} --run --events {} --decisions {}",
        shell_quote(&paths.hakoniwa_bin.to_string_lossy()),
        shell_quote(agent),
        shell_quote(&paths.events.to_string_lossy()),
        shell_quote(&paths.decisions.to_string_lossy()),
    );
    let plain = json!([{ "type": "command", "command": base }]);
    json!({
        "hooks": {
            "PreToolUse": [{ "matcher": "*", "hooks": plain }],
            "PermissionRequest": [{ "matcher": "*", "hooks": [{
                "type": "command",
                "command": format!("{base} --gate"),
                "timeout": crate::connect::GATE_HOOK_TIMEOUT_SECS,
            }]}],
            "Notification": [{ "hooks": plain }],
            "UserPromptSubmit": [{ "hooks": plain }],
            "Stop": [{ "hooks": plain }],
        }
    })
    .to_string()
}

/// `flag` with the harness's name for the run's permission mode; nothing for the default.
fn permission_args(spec: &RunSpec, flag: &str, accept_edits: &str, auto: &str) -> Vec<String> {
    let mode = match spec.permission_mode {
        PermissionMode::Default => return Vec::new(),
        PermissionMode::AcceptEdits => accept_edits,
        PermissionMode::Auto => auto,
    };
    vec![flag.to_string(), mode.to_string()]
}

/// Arguments for a headless Claude Code run.
pub fn claude_args(spec: &RunSpec, session: Option<&str>, settings: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--settings",
        settings,
    ]
    .map(String::from)
    .to_vec();
    if let Some(model) = &spec.model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(effort) = &spec.effort {
        args.extend(["--effort".to_string(), effort.clone()]);
    }
    args.extend(permission_args(
        spec,
        "--permission-mode",
        "acceptEdits",
        "auto",
    ));
    if let Some(session) = session {
        args.extend(["--resume".to_string(), session.to_string()]);
    }
    if spec.prompt.starts_with('-') {
        args.push("--".to_string());
    }
    args.push(spec.prompt.clone());
    args
}

/// Arguments for a headless Gemini CLI run. The prompt goes in `--prompt=…`, so one that
/// starts with `-` can't be read as a flag.
pub fn gemini_args(spec: &RunSpec, session: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["--output-format".into(), "stream-json".into()];
    if let Some(model) = &spec.model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    // Never `--yolo` for `auto`: that would run every shell command unasked.
    args.extend(permission_args(
        spec,
        "--approval-mode",
        "auto_edit",
        "auto_edit",
    ));
    if let Some(session) = session {
        args.extend(["--resume".to_string(), session.to_string()]);
    }
    args.push(format!("--prompt={}", spec.prompt));
    args
}

/// Arguments for a headless Antigravity run. `--print` takes the prompt as its value, so one
/// that starts with `-` can't be read as a flag.
pub fn agy_args(spec: &RunSpec, session: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["--output-format".into(), "stream-json".into()];
    if let Some(model) = &spec.model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    // Without `--sandbox`: that is the user's setting, and it can keep cargo from downloading.
    args.extend(permission_args(spec, "--mode", "accept-edits", "auto"));
    if let Some(session) = session {
        args.extend(["--conversation".to_string(), session.to_string()]);
    }
    args.push(format!("--print={}", spec.prompt));
    args
}

/// Arguments for a headless Codex CLI run (`codex exec --json`, or `codex exec resume`).
pub fn codex_args(spec: &RunSpec, session: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into()];
    if let Some(session) = session {
        args.push("resume".into());
        args.push(session.to_string());
    }
    args.push("--json".into());
    if let Some(model) = &spec.model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    // Codex has no effort flag; the config override also applies on `exec resume`.
    if let Some(effort) = &spec.effort {
        args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
    }
    if spec.prompt.starts_with('-') {
        args.push("--".to_string());
    }
    args.push(spec.prompt.clone());
    args
}

/// Arguments for a headless OpenCode run (`opencode run --format json`).
pub fn opencode_args(spec: &RunSpec, session: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
    if let Some(model) = &spec.model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(session) = session {
        args.extend(["--session".to_string(), session.to_string()]);
    }
    if spec.prompt.starts_with('-') {
        args.push("--".to_string());
    }
    args.push(spec.prompt.clone());
    args
}

/// The flag that lets a run of `harness` write to one more folder. OpenCode has none: by
/// default it lets a run write anywhere, and otherwise asks its own `external_directory` rule.
fn folder_flag(harness: Harness) -> Option<&'static str> {
    match harness {
        Harness::Claude | Harness::Antigravity | Harness::Codex => Some("--add-dir"),
        Harness::Gemini => Some("--include-directories"),
        Harness::OpenCode => None,
    }
}

/// Lets the run that `args` starts also write to `dir`, as far as its harness has a flag for
/// it. How much it may write there is still up to its permission mode or sandbox.
fn allow_folder(harness: Harness, args: &mut Vec<String>, dir: &Path) {
    let Some(flag) = folder_flag(harness) else {
        return;
    };
    // Codex takes it after `exec`, but not after `resume`. Joined with `=`, as Claude Code
    // would take what follows for more folders.
    let at = usize::from(harness == Harness::Codex);
    args.insert(at, format!("{flag}={}", dir.display()));
}

/// What a run's final `result` line says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunResult {
    pub text: Option<String>,
    pub is_error: bool,
    /// How Claude Code names the ending (`success`, `error_max_turns`). `success` can come with
    /// `is_error`, as at a usage limit, so this alone doesn't say that a run went well.
    pub subtype: Option<String>,
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
}

/// The stream-json lines Hakoniwa reads. For Claude most activity is left to the hooks.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamItem {
    /// `system`/`init` (Claude), `init` (Gemini, Antigravity), `thread.started` (Codex),
    /// or `step_start` (OpenCode): the run's session id.
    Session(String),
    /// The final `result` (or terminal error event).
    Result(RunResult),
    /// A piece of the assistant's answer.
    Text(String),
    /// The agent calls a tool.
    Tool { name: String, input: Value },
    /// Token and/or cost telemetry from a turn or step.
    Usage(UsageDelta),
    /// A problem the harness reports and gets past (Codex's `error` item): shown in the run's
    /// output, but it neither ends the run nor fails it.
    Notice(String),
}

/// Reads one line of a run's stream-json, in its harness's format.
pub fn parse_stream_line(harness: Harness, line: &str) -> Option<StreamItem> {
    let line: Value = serde_json::from_str(line.trim()).ok()?;
    Profile::of(harness).stream.read(&line)
}

/// What Hakoniwa knows about a harness: how to start it, and how to read what it prints.
struct Profile {
    harness: Harness,
    /// The program, as an error calls it.
    name: &'static str,
    bin: fn(&RunPaths) -> &PathBuf,
    /// The variable that overrides `bin`.
    bin_env: &'static str,
    args: fn(&RunSpec, Option<&str>, &RunPaths) -> Vec<String>,
    stream: Format,
    /// What its `result` line says was used, where it says so.
    result_usage: fn(&Value) -> UsageDelta,
    /// The first turn of a run reports what its whole session used, earlier runs included.
    first_turn_covers_session: bool,
    /// Shows an item of its stream in the office, as its hooks would.
    wire_event: fn(&str, &StreamItem) -> Option<WireEvent>,
    /// It sends whole messages, not pieces of one.
    whole_messages: bool,
    /// Its turn may end without a line that says so.
    may_end_silently: bool,
    /// What `hakoniwa run` says about a run of it. `None`: its permission requests come to
    /// the gate.
    headless: Option<&'static str>,
}

/// In the order of [`Harness`], for [`Profile::of`].
const PROFILES: [Profile; 5] = [
    Profile {
        harness: Harness::Claude,
        name: "Claude Code",
        bin: |paths| &paths.claude_bin,
        bin_env: CLAUDE_BIN_ENV,
        args: |spec, session, paths| {
            claude_args(spec, session, &hook_settings(paths, &spec.agent_id))
        },
        stream: CLAUDE_STREAM,
        result_usage: claude_usage,
        first_turn_covers_session: false,
        // Its runs have real hooks.
        wire_event: |_, _| None,
        whole_messages: true,
        may_end_silently: false,
        headless: None,
    },
    Profile {
        harness: Harness::Gemini,
        name: "Gemini CLI",
        bin: |paths| &paths.gemini_bin,
        bin_env: GEMINI_BIN_ENV,
        args: |spec, session, _| gemini_args(spec, session),
        stream: GEMINI_STREAM,
        result_usage: gemini_usage,
        first_turn_covers_session: false,
        wire_event: |agent, item| GEMINI_HOOKS.wire_event(agent, item),
        whole_messages: false,
        may_end_silently: false,
        headless: Some("Gemini CLI runs headless, so it denies any tool call that needs approval"),
    },
    Profile {
        harness: Harness::Antigravity,
        name: "the Antigravity CLI",
        bin: |paths| &paths.agy_bin,
        bin_env: AGY_BIN_ENV,
        args: |spec, session, _| agy_args(spec, session),
        stream: AGY_STREAM,
        result_usage: |_| UsageDelta::default(),
        first_turn_covers_session: false,
        wire_event: agy_wire_event,
        whole_messages: false,
        may_end_silently: false,
        headless: Some(
            "Antigravity runs headless without asking: its tools run as its own permission \
             settings allow, and the gate isn't used",
        ),
    },
    Profile {
        harness: Harness::Codex,
        name: "Codex CLI",
        bin: |paths| &paths.codex_bin,
        bin_env: CODEX_BIN_ENV,
        args: |spec, session, _| codex_args(spec, session),
        stream: CODEX_STREAM,
        result_usage: |_| UsageDelta::default(),
        first_turn_covers_session: true,
        wire_event: |agent, item| CODEX_HOOKS.wire_event(agent, item),
        whole_messages: true,
        may_end_silently: true,
        headless: Some(
            "Codex CLI runs headless via `codex exec --json` using its configured sandbox policy",
        ),
    },
    Profile {
        harness: Harness::OpenCode,
        name: "OpenCode",
        bin: |paths| &paths.opencode_bin,
        bin_env: OPENCODE_BIN_ENV,
        args: |spec, session, _| opencode_args(spec, session),
        stream: OPENCODE_STREAM,
        result_usage: |_| UsageDelta::default(),
        first_turn_covers_session: false,
        wire_event: |agent, item| OPENCODE_HOOKS.wire_event(agent, item),
        whole_messages: true,
        may_end_silently: true,
        headless: Some("OpenCode runs headless via `opencode run --format json`"),
    },
];

/// Every harness has its profile, at its own place.
const _: () = {
    let mut i = 0;
    while i < PROFILES.len() {
        assert!(PROFILES[i].harness as usize == i);
        i += 1;
    }
};

impl Profile {
    fn of(harness: Harness) -> &'static Self {
        const { &PROFILES }
            .get(harness as usize)
            .expect("every harness has a profile")
    }

    /// Why its program didn't start.
    fn start_error(&self, bin: &Path, e: &std::io::Error) -> String {
        let bin = bin.display();
        if e.kind() == std::io::ErrorKind::NotFound {
            let (name, bin_env) = (self.name, self.bin_env);
            format!("couldn't find '{bin}': install {name}, or set {bin_env}")
        } else {
            format!("couldn't start '{bin}': {e}")
        }
    }
}

/// How to read a JSON line: the kinds of line there are, and what each says. The paths here
/// and below are JSON pointers (`/part/text`).
struct Format {
    /// Where a line gives its kind.
    kind: &'static str,
    kinds: &'static [(&'static str, Reader)],
}

type Reader = fn(&Value) -> Option<StreamItem>;

impl Format {
    /// What `line` says, if it is of a kind Hakoniwa reads.
    fn read(&self, line: &Value) -> Option<StreamItem> {
        let kind = line.pointer(self.kind)?.as_str()?;
        let (_, reader) = self.kinds.iter().find(|(name, _)| *name == kind)?;
        reader(line)
    }
}

/// The text at the first of `paths` that has some.
fn text(v: &Value, paths: &[&str]) -> Option<String> {
    let found = paths.iter().filter_map(|p| v.pointer(p)?.as_str());
    found.map(str::to_string).find(|s| !s.is_empty())
}

/// The value at the first of `paths` that is there.
fn first<'a>(v: &'a Value, paths: &[&str]) -> Option<&'a Value> {
    paths.iter().find_map(|p| v.pointer(p))
}

fn count(v: &Value, paths: &[&str]) -> u64 {
    first(v, paths).and_then(Value::as_u64).unwrap_or(0)
}

/// The cost the line reports at `path`: unpriced when it has none, which isn't $0.
fn cost(v: &Value, path: &str) -> Cost {
    Cost::reported(v.pointer(path).and_then(Value::as_f64))
}

fn is(v: &Value, path: &str, word: &str) -> bool {
    v.pointer(path).and_then(Value::as_str) == Some(word)
}

/// A tool call, when the line names the tool.
fn tool(v: &Value, name: &[&str], input: &[&str]) -> Option<StreamItem> {
    Some(StreamItem::Tool {
        name: text(v, name)?,
        input: first(v, input).cloned().unwrap_or(Value::Null),
    })
}

/// What a turn used, when it says anything.
fn used(usage: UsageDelta) -> Option<StreamItem> {
    (!usage.is_empty()).then_some(StreamItem::Usage(usage))
}

/// The end of a run that failed, for the reason at the first of `paths`.
fn failure(v: &Value, paths: &[&str]) -> Option<StreamItem> {
    Some(StreamItem::Result(RunResult {
        text: text(v, paths),
        is_error: true,
        ..RunResult::default()
    }))
}

/// Extracts token/cost telemetry carried on a Claude or Gemini `result` line.
fn parse_result_usage(harness: Harness, line: &str) -> Option<UsageDelta> {
    let line: Value = serde_json::from_str(line.trim()).ok()?;
    let result = Some(line).filter(|v| is(v, "/type", "result"))?;
    Some((Profile::of(harness).result_usage)(&result)).filter(|u| !u.is_empty())
}

fn claude_usage(result: &Value) -> UsageDelta {
    UsageDelta {
        tokens: Tokens::new(
            count(result, &["/usage/input_tokens"]),
            count(result, &["/usage/cache_read_input_tokens"]),
            count(result, &["/usage/output_tokens"]),
        ),
        cost: cost(result, "/total_cost_usd"),
    }
}

/// Gemini's `input_tokens` is the whole prompt, `cached` included, and its `input` is the part
/// that wasn't cached. The stats cover only this run, resumed or not. No recorded stream was at
/// hand, so this is from Gemini CLI 0.74's source (`convertToStreamStats`, `uiTelemetry.ts`).
fn gemini_usage(result: &Value) -> UsageDelta {
    let mut input = count(result, &["/stats/input_tokens"]);
    let output = count(result, &["/stats/output_tokens", "/stats/output"]);
    let cached = count(result, &["/stats/cached", "/stats/cached_tokens"]);
    if input == 0 && output == 0 {
        input = count(result, &["/stats/total_tokens"]);
    }
    UsageDelta {
        tokens: Tokens::with_cache_in_input(input, cached, output),
        cost: Cost::Unpriced,
    }
}

const CLAUDE_STREAM: Format = Format {
    kind: "/type",
    kinds: &[
        ("system", |v| {
            let session = text(v, &["/session_id"]).filter(|_| is(v, "/subtype", "init"));
            session.map(StreamItem::Session)
        }),
        ("assistant", claude_message),
        ("result", |v| {
            Some(StreamItem::Result(RunResult {
                // A run that failed early has no `result`, only its `errors`.
                text: text(v, &["/result"]).or_else(|| claude_errors(v)),
                is_error: v["is_error"].as_bool().unwrap_or(false),
                subtype: text(v, &["/subtype"]),
                session_id: text(v, &["/session_id"]),
                cost_usd: v["total_cost_usd"].as_f64(),
            }))
        }),
    ],
};

fn claude_errors(result: &Value) -> Option<String> {
    let errors = result["errors"].as_array()?.iter();
    let errors: Vec<&str> = errors.filter_map(Value::as_str).collect();
    Some(errors.join("; ")).filter(|e| !e.is_empty())
}

/// The text blocks of an assistant's message.
fn claude_message(message: &Value) -> Option<StreamItem> {
    let blocks = message.pointer("/message/content")?.as_array()?.iter();
    let texts: Vec<String> = blocks
        .filter(|b| is(b, "/type", "text"))
        .filter_map(|b| text(b, &["/text"]))
        .collect();
    (!texts.is_empty()).then(|| StreamItem::Text(texts.join("\n")))
}

/// Gemini CLI's stream-json. Its `result` carries no answer, so the dispatcher puts the
/// answer together from the assistant's `message` pieces.
const GEMINI_STREAM: Format = Format {
    kind: "/type",
    kinds: &[
        ("init", |v| {
            text(v, &["/session_id"]).map(StreamItem::Session)
        }),
        ("message", |v| {
            let said = text(v, &["/content"]).filter(|_| is(v, "/role", "assistant"));
            said.map(StreamItem::Text)
        }),
        ("tool_use", |v| tool(v, &["/tool_name"], &["/parameters"])),
        ("result", |v| {
            Some(StreamItem::Result(RunResult {
                text: text(v, &["/error/message"]),
                is_error: !is(v, "/status", "success"),
                ..RunResult::default()
            }))
        }),
    ],
};

/// Antigravity's stream-json: `init`, then `step_update`s, then `result`.
const AGY_STREAM: Format = Format {
    kind: "/event",
    kinds: &[
        ("init", |v| {
            text(v, &["/conversation_id"]).map(StreamItem::Session)
        }),
        ("step_update", |v| AGY_STEP.read(v)),
        ("result", |v| {
            v.get("result").map(agy_result).map(StreamItem::Result)
        }),
    ],
};

const AGY_STEP: Format = Format {
    kind: "/step_update/step_type",
    kinds: &[
        ("agent_response", |v| {
            text(v, &["/step_update/text_delta"]).map(StreamItem::Text)
        }),
        // Reported twice (`ACTIVE`, then `DONE`); only the first counts as the call.
        ("tool", |v| {
            let name = ["/step_update/tool_name", "/step_update/tool_info/name"];
            let input = ["/step_update/tool_info/parameters"];
            tool(v, &name, &input).filter(|_| is(v, "/step_update/state", "ACTIVE"))
        }),
    ],
};

fn agy_result(result: &Value) -> RunResult {
    let is_error = !is(result, "/status", "SUCCESS");
    let said: &[&str] = if is_error {
        &["/error", "/response"]
    } else {
        &["/response"]
    };
    RunResult {
        // agy ends its answer with a newline; the record keeps just the answer.
        text: text(result, said)
            .map(|t| t.trim_end().to_string())
            .filter(|t| !t.is_empty()),
        is_error,
        session_id: text(result, &["/conversation_id"]),
        ..RunResult::default()
    }
}

/// Codex CLI's JSONL (`codex exec --json`).
///
/// `turn.completed` follows the OpenAI convention: `input_tokens` includes
/// `cached_input_tokens`. Which turns it covers depends on the version. No recorded stream was
/// at hand, so this is from Codex's source and openai/codex#49574, where resuming a thread of
/// 11 input tokens for a turn of 17 reported 28:
/// - Up to 0.177 it is the total of the whole thread, and a run ends after its first turn.
/// - From 0.178 a run can have more turns, and each reports what the thread's total grew by.
///   But a run starts counting from zero, not from the total it restores, so the first turn of
///   a resumed run still reports the whole thread.
///
/// So in every version a run's first turn covers the thread so far, and later ones only
/// themselves: see [`Active::newly_used`].
const CODEX_STREAM: Format = Format {
    kind: "/type",
    kinds: &[
        ("thread.started", |v| {
            text(v, &["/thread_id"]).map(StreamItem::Session)
        }),
        ("item.started", |v| CODEX_STARTED.read(v)),
        ("item.completed", |v| CODEX_COMPLETED.read(v)),
        ("turn.completed", |v| {
            used(UsageDelta {
                tokens: Tokens::with_cache_in_input(
                    count(v, &["/usage/input_tokens"]),
                    count(v, &["/usage/cached_input_tokens"]),
                    count(v, &["/usage/output_tokens"]),
                ),
                cost: Cost::Unpriced,
            })
        }),
        ("turn.failed", |v| {
            failure(v, &["/error/message", "/message"])
        }),
        ("error", |v| failure(v, &["/message"])),
    ],
};

/// The items that are tool calls.
const CODEX_STARTED: Format = Format {
    kind: "/item/type",
    kinds: &[
        ("command_execution", |v| {
            let command = text(v, &["/item/command"]).unwrap_or_default();
            Some(StreamItem::Tool {
                name: "command_execution".into(),
                input: json!({ "command": command }),
            })
        }),
        ("file_change", |v| tool(v, &["/item/type"], &["/item"])),
        ("mcp_tool_call", |v| {
            tool(v, &["/item/tool", "/item/type"], &["/item/arguments"])
        }),
        ("web_search", |v| tool(v, &["/item/type"], &["/item"])),
    ],
};

const CODEX_COMPLETED: Format = Format {
    kind: "/item/type",
    kinds: &[
        ("agent_message", |v| {
            text(v, &["/item/text"]).map(StreamItem::Text)
        }),
        // "A non-fatal error surfaced as an item" (Codex's SDK, 0.178): the turn goes on. Only
        // `turn.failed` and a top-level `error` end it.
        ("error", |v| {
            text(v, &["/item/message"]).map(StreamItem::Notice)
        }),
    ],
};

/// OpenCode's JSONL (`opencode run --format json`).
const OPENCODE_STREAM: Format = Format {
    kind: "/type",
    kinds: &[
        ("step_start", |v| {
            let session = text(v, &["/sessionID", "/sessionId", "/session_id"]);
            session.map(StreamItem::Session)
        }),
        ("text", |v| text(v, &["/part/text"]).map(StreamItem::Text)),
        ("tool_use", |v| {
            let name = ["/part/tool", "/part/name"];
            tool(v, &name, &["/part/state/input", "/part/input"])
        }),
        ("step_finish", |v| {
            used(UsageDelta {
                tokens: Tokens::new(
                    count(v, &["/part/tokens/input"]),
                    count(v, &["/part/tokens/cache/read"]),
                    count(v, &["/part/tokens/output"]),
                ),
                cost: cost(v, "/part/cost"),
            })
        }),
        ("error", |v| {
            failure(v, &["/error/data/message", "/error/message", "/message"])
        }),
    ],
};

/// What a stream-driven run's item shows in the office: the same stations and log lines that
/// harness's hooks would give. Claude runs have real hooks, so they get none.
fn stream_wire_event(harness: Harness, agent: &str, item: &StreamItem) -> Option<WireEvent> {
    (Profile::of(harness).wire_event)(agent, item)
}

/// The end of a turn, for a harness whose hooks don't say how it went.
fn turn_ended(agent: &str, ok: bool) -> WireEvent {
    let log = if ok { "Turn complete" } else { "Turn failed" };
    WireEvent {
        agent: Some(agent.to_string()),
        station: Some(Station::Lounge.as_str().to_string()),
        alert: Some(false),
        log: Some(log.to_string()),
        ..Default::default()
    }
}

/// A harness's names for the hooks that report what its stream says.
struct HookNames {
    harness: hook::Harness,
    turn_starts: &'static str,
    tool_starts: &'static str,
    turn_ends: &'static str,
}

const GEMINI_HOOKS: HookNames = HookNames {
    harness: hook::Harness::Gemini,
    turn_starts: "BeforeAgent",
    tool_starts: "BeforeTool",
    turn_ends: "AfterAgent",
};
const CODEX_HOOKS: HookNames = HookNames {
    harness: hook::Harness::Codex,
    turn_starts: "UserPromptSubmit",
    tool_starts: "PreToolUse",
    turn_ends: "Stop",
};
const OPENCODE_HOOKS: HookNames = HookNames {
    harness: hook::Harness::OpenCode,
    ..CODEX_HOOKS
};

impl HookNames {
    fn wire_event(&self, agent: &str, item: &StreamItem) -> Option<WireEvent> {
        if matches!(item, StreamItem::Result(r) if r.is_error) {
            return Some(turn_ended(agent, false));
        }
        let payload = self.payload(item)?.to_string();
        let reply = hook::classify(&payload, agent, self.harness, None);
        reply.ok()?.event
    }

    /// What the harness's hook would send.
    fn payload(&self, item: &StreamItem) -> Option<Value> {
        match item {
            StreamItem::Session(_) => Some(json!({ "hook_event_name": self.turn_starts })),
            StreamItem::Tool { name, input } => Some(json!({
                "hook_event_name": self.tool_starts,
                "tool_name": name,
                "tool_input": input,
            })),
            StreamItem::Result(_) => Some(json!({ "hook_event_name": self.turn_ends })),
            StreamItem::Text(_) | StreamItem::Usage(_) | StreamItem::Notice(_) => None,
        }
    }
}

fn agy_wire_event(agent: &str, item: &StreamItem) -> Option<WireEvent> {
    let (event, payload) = agy_payload(item)?;
    let agy = hook::Harness::Antigravity;
    let reply = hook::classify(&payload.to_string(), agent, agy, Some(event));
    reply.ok()?.event
}

/// The hook Antigravity would call, and what it would send.
fn agy_payload(item: &StreamItem) -> Option<(&'static str, Value)> {
    match item {
        StreamItem::Session(_) => Some(("PreInvocation", json!({ "invocationNum": 0 }))),
        StreamItem::Tool { name, input } => Some((
            "PreToolUse",
            json!({ "toolCall": { "name": name, "args": input } }),
        )),
        StreamItem::Result(r) => {
            let why = r.is_error.then_some("ERROR");
            Some(("Stop", json!({ "terminationReason": why })))
        }
        StreamItem::Text(_) | StreamItem::Usage(_) | StreamItem::Notice(_) => None,
    }
}

fn format_tool_output(name: &str, input: &Value) -> String {
    let detail = input
        .get("command")
        .or_else(|| input.get("CommandLine"))
        .or_else(|| input.get("file_path"))
        .or_else(|| input.get("path"))
        .or_else(|| input.get("absolute_path"))
        .or_else(|| input.get("pattern"))
        .and_then(Value::as_str);
    match detail {
        Some(d) if !d.is_empty() => format!("[tool] {name}: {d}"),
        _ => format!("[tool] {name}"),
    }
}

/// One finished run, as kept in `.hakoniwa/runs.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub v: u32,
    pub agent: String,
    /// Unique per run; also in the run's `HAKONIWA_RUN_ID` and its gate requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub prompt: String,
    /// The run finished, exited 0 and reported no error.
    pub ok: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the harness's result event reported an error. `None`: there was no such event,
    /// or an older Hakoniwa recorded the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// The result event's `subtype`, where the harness gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// `cost_usd` is an estimate from `[pricing]`, not what the harness reported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    /// What the whole session had used by the end of this run, for a harness that reports
    /// that: a later run of the session counts from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_tokens: Option<Tokens>,
    /// When the run's process started, in Unix time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// How long the run took, from its process's start to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// How long the run waited before that, from when it was handed over. Not in `duration_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_ms: Option<u64>,
    /// Why a failed run failed: the end of its stderr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The tag the run was started with (a pipeline stage, say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

impl RunRecord {
    /// The cost of the run, by where the amount came from.
    pub fn cost(&self) -> Cost {
        match Cost::reported(self.cost_usd) {
            Cost::Reported(usd) if self.cost_estimated => Cost::Estimated(usd),
            cost => cost,
        }
    }

    /// A run that wasn't cancelled replied but exited badly when its result event reported no
    /// error, its reply isn't blank, and only its program's exit code is non-zero. A run without
    /// a result event, or killed by a signal (so without an exit code), just failed.
    pub fn exited_after_reply(&self) -> Option<ExitedAfterReply> {
        let code = self.exit_code.filter(|&code| code != 0)?;
        let reply = self.result.as_ref().filter(|r| !r.trim().is_empty())?;
        let reported_well = self.is_error == Some(false) && !self.cancelled;
        reported_well.then(|| ExitedAfterReply {
            code,
            reply: reply.clone(),
        })
    }
}

/// How a run ended whose agent replied, but whose program then exited with a non-zero code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedAfterReply {
    pub code: i32,
    pub reply: String,
}

/// `runs.jsonl`, next to the events file.
pub fn runs_log(events_file: &Path) -> PathBuf {
    events_file.with_file_name("runs.jsonl")
}

/// The runs kept in `runs.jsonl`, oldest first. There are none before the first run, and a line
/// that is no record is skipped.
fn load_records(runs_log: &Path) -> Vec<RunRecord> {
    let text = fs::read_to_string(runs_log).unwrap_or_default();
    let records = text.lines().map(serde_json::from_str);
    records.filter_map(Result::ok).collect()
}

/// Each agent's most recent session id.
fn last_sessions(records: &[RunRecord]) -> HashMap<String, String> {
    let session = |r: &RunRecord| Some((r.agent.clone(), r.session_id.clone()?));
    records.iter().filter_map(session).collect()
}

/// What each session had used by the end of its most recent run that says so.
fn session_tokens(records: &[RunRecord]) -> HashMap<String, Tokens> {
    let used = |r: &RunRecord| Some((r.session_id.clone()?, r.session_tokens?));
    records.iter().filter_map(used).collect()
}

fn append_record(runs_log: &Path, rec: &RunRecord) -> std::io::Result<()> {
    if let Some(dir) = runs_log.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(runs_log)?;
    let line = serde_json::to_string(rec).map_err(std::io::Error::other)?;
    writeln!(f, "{line}")
}

/// The folder `agent`'s runs work in: its worktree (made when missing), or the project.
pub fn agent_folder(cfg: &StudioConfig, project: &Path, agent: &str) -> Result<PathBuf, String> {
    match spec_for(cfg, agent, String::new(), Resume::New).worktree {
        Some(w) => ensure_worktree(project, &w, agent).map_err(|e| e.to_string()),
        None => Ok(project.to_path_buf()),
    }
}

/// Makes sure the agent's worktree exists, and returns its absolute path. A missing one is
/// added with `git worktree add` on branch `hakoniwa/<agent>`, made from the current branch
/// unless it already exists.
pub fn ensure_worktree(
    project: &Path,
    worktree: &Path,
    agent: &str,
) -> Result<PathBuf, ConfigError> {
    let path = project.join(worktree);
    if path.is_dir() {
        return Ok(path);
    }
    if path.exists() {
        return Err(ConfigError::new(format!(
            "worktree '{}' exists but isn't a folder",
            path.display()
        )));
    }
    let branch = agent_branch(agent);
    let target = path.to_string_lossy();
    let start: &[&str] = if has_branch(project, &branch) {
        &["worktree", "add", &target, &branch]
    } else {
        &["worktree", "add", "-b", &branch, &target]
    };
    git(project, start)?;
    Ok(path)
}

/// The branch an agent's own worktree is on.
fn agent_branch(agent: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    let name = agent.replace(|c| !safe(c), "-");
    format!("hakoniwa/{name}")
}

fn has_branch(project: &Path, branch: &str) -> bool {
    let name = format!("refs/heads/{branch}");
    git(project, &["rev-parse", "--verify", "--quiet", &name]).is_ok()
}

/// Adds `patterns` to the git exclude file of the checkout at `dir`, once each.
///
/// The file is the user's, so it is only added to: what is in it stays, byte for byte.
pub(crate) fn exclude_from_git(dir: &Path, patterns: &[String]) -> Result<(), ConfigError> {
    let file = dir.join(git(dir, &["rev-parse", "--git-path", "info/exclude"])?);
    let text = read_if_there(&file)
        .map_err(|e| ConfigError::with_cause(format!("failed to read {}", file.display()), e))?;
    // Git reads any encoding, so a comment that isn't UTF-8 is no error here either.
    match missing_lines(&String::from_utf8_lossy(&text), patterns) {
        Some(missing) => append(&file, &missing)
            .map_err(|e| ConfigError::with_cause(format!("failed to write {}", file.display()), e)),
        None => Ok(()),
    }
}

/// What `file` holds: nothing if it doesn't exist.
fn read_if_there(file: &Path) -> std::io::Result<Vec<u8>> {
    match fs::read(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// Adds `text` at the end of `file`, which is made with its folder if it doesn't exist.
fn append(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    file.write_all(text.as_bytes())
}

/// What to add at the end of `text` for it to have all the `lines`; `None` when it does.
fn missing_lines(text: &str, lines: &[String]) -> Option<String> {
    let have: Vec<&str> = text.lines().map(str::trim).collect();
    let missing = lines.iter().filter(|l| !have.contains(&l.as_str()));
    let missing: String = missing.map(|l| format!("{l}\n")).collect();
    if missing.is_empty() {
        return None;
    }
    let unfinished = !text.is_empty() && !text.ends_with('\n');
    Some(if unfinished { "\n" } else { "" }.to_string() + &missing)
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, ConfigError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| ConfigError::with_cause("failed to run git", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(ConfigError::new(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// What happened to a run, for the activity log.
#[derive(Clone, Debug, PartialEq)]
pub enum RunUpdate {
    /// The agent was busy; the prompt waits with `waiting - 1` others ahead of it.
    Queued {
        agent: String,
        waiting: usize,
    },
    /// The agent was free, but `limit` runs already go at once (`max_parallel_runs`): the
    /// prompt waits for one to end, with `ahead` others before it.
    Capped {
        agent: String,
        ahead: usize,
        limit: usize,
    },
    Started {
        agent: String,
        prompt: String,
        resumed: Option<String>,
        /// What happened before the harness started, for the log (`installed skills: tdd`).
        notes: Vec<String>,
    },
    /// Live text or tool line from a running agent's stream.
    Output {
        agent: String,
        line: String,
    },
    /// More of the last [`Self::Output`] line came: `line` is all of it so far.
    OutputGrew {
        agent: String,
        line: String,
    },
    /// Token/cost usage delta from a running agent's stream.
    Usage {
        agent: String,
        usage: UsageDelta,
    },
    Finished(Box<RunRecord>),
    /// The run couldn't start.
    Failed {
        agent: String,
        prompt: String,
        error: String,
        tag: Option<String>,
    },
}

impl RunUpdate {
    pub fn agent(&self) -> &str {
        match self {
            Self::Finished(rec) => &rec.agent,
            Self::Queued { agent, .. }
            | Self::Capped { agent, .. }
            | Self::Started { agent, .. }
            | Self::Output { agent, .. }
            | Self::OutputGrew { agent, .. }
            | Self::Usage { agent, .. }
            | Self::Failed { agent, .. } => agent,
        }
    }
}

/// `[studio] max_parallel_runs`: how many runs may go at once, shared by the dispatcher
/// (agent runs) and the worktree worker (setup and teardown commands).
#[derive(Debug)]
pub struct RunCap {
    limit: usize,
    used: Mutex<usize>,
    freed: Condvar,
}

impl RunCap {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: limit.max(1),
            used: Mutex::new(0),
            freed: Condvar::new(),
        })
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// How many runs go now.
    #[cfg(test)]
    pub fn used(&self) -> usize {
        *self.used.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes a place if one is free, without waiting.
    pub fn try_take(&self) -> bool {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if *used < self.limit {
            *used += 1;
            true
        } else {
            false
        }
    }

    /// Waits for a free place and takes it; it is given back when the guard drops.
    pub fn take(self: &Arc<Self>) -> CapGuard {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= self.limit {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        CapGuard(Arc::clone(self))
    }

    pub fn give_back(&self) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(1);
        self.freed.notify_one();
    }
}

/// A place taken with [`RunCap::take`], given back on drop.
pub struct CapGuard(Arc<RunCap>);

impl Drop for CapGuard {
    fn drop(&mut self) {
        self.0.give_back();
    }
}

/// What to show for a piece of a run's stream.
#[derive(Clone, Debug, PartialEq)]
enum Shown {
    Line(String),
    /// The last line again, now longer.
    Grew(String),
}

impl Shown {
    fn update(self, agent: String) -> RunUpdate {
        match self {
            Self::Line(line) => RunUpdate::Output { agent, line },
            Self::Grew(line) => RunUpdate::OutputGrew { agent, line },
        }
    }
}

/// Text that comes in pieces, shown as it comes. A new line starts only where the text has a
/// line break, wherever the pieces were cut. Blank lines and spaces at a line's end aren't shown.
#[derive(Default)]
struct LiveText {
    /// The line that may still grow.
    open: String,
}

impl LiveText {
    fn add(&mut self, piece: &str) -> Vec<Shown> {
        let parts = piece.split_inclusive('\n');
        parts.filter_map(|part| self.add_to_line(part)).collect()
    }

    /// Takes in text with no line break, except maybe at its end.
    fn add_to_line(&mut self, part: &str) -> Option<Shown> {
        let before = self.open.trim_end().len();
        self.open.push_str(part);
        let line = self.open.trim_end().to_string();
        if part.ends_with('\n') {
            self.end_line();
        }
        match before {
            _ if line.len() == before => None,
            0 => Some(Shown::Line(line)),
            _ => Some(Shown::Grew(line)),
        }
    }

    /// What comes next starts a new line.
    fn end_line(&mut self) {
        self.open.clear();
    }
}

enum Msg {
    Line(u64, String),
    Eof(u64),
}

/// A run handed over to the dispatcher.
struct Submitted {
    spec: RunSpec,
    at: Instant,
}

impl Submitted {
    fn now(spec: RunSpec) -> Self {
        let at = Instant::now();
        Self { spec, at }
    }
}

/// The start of a run's process.
struct Start {
    /// The time of day, to tell when it was. The system clock can change during a run, so how
    /// long things took comes from the `Instant`s.
    wall: SystemTime,
    at: Instant,
    /// From when the run was handed over: behind its agent's run, the cap, or both in turn.
    queued: Duration,
}

impl Start {
    /// The start, just now, of a run handed over at `submitted`.
    fn now(submitted: Instant) -> Self {
        let at = Instant::now();
        Self {
            wall: SystemTime::now(),
            at,
            queued: at.duration_since(submitted),
        }
    }
}

struct Active {
    serial: u64,
    run_id: String,
    spec: RunSpec,
    start: Start,
    child: Child,
    session_id: Option<String>,
    result: Option<RunResult>,
    /// The answer so far, since the last tool call.
    answer: String,
    /// The same text, as the output shows it.
    live: LiveText,
    /// Accumulated token/cost usage for this run.
    usage: UsageTotal,
    /// What its whole session has used so far, once a turn has said so.
    session_tokens: Option<Tokens>,
    /// Whether any live assistant text line was already emitted to the output stream.
    emitted_text: bool,
    /// Whether a terminal Stop/Turn wire event was already written for stream-driven harnesses.
    emitted_stop: bool,
    stderr: ErrorTail,
    cancelled_at: Option<Instant>,
    killed: bool,
}

impl Active {
    fn harness(&self) -> Harness {
        self.spec.harness.unwrap_or(Harness::Claude)
    }

    /// The part of a turn's `usage` that wasn't counted before, so that each token of a session
    /// is counted once however many runs resume it. `counted` holds what each session used so
    /// far. Tokens nobody counted, such as those of a run cancelled before it reported any or of
    /// a session started outside Hakoniwa, count for the run that first reports them.
    fn newly_used(
        &mut self,
        usage: UsageDelta,
        counted: &mut HashMap<String, Tokens>,
    ) -> UsageDelta {
        let covers_session = Profile::of(self.harness()).first_turn_covers_session;
        let Some(session) = self.session_id.clone().filter(|_| covers_session) else {
            return usage;
        };
        let before = counted.get(&session).copied().unwrap_or_default();
        let (tokens, total) = match self.session_tokens {
            None => (usage.tokens.since(before), usage.tokens),
            Some(so_far) => (usage.tokens, so_far.plus(usage.tokens)),
        };
        self.session_tokens = Some(total);
        counted.insert(session, total);
        UsageDelta { tokens, ..usage }
    }

    /// Takes in an item of the run's stream, and returns what to show for it.
    fn hear(&mut self, item: StreamItem) -> Vec<Shown> {
        if let StreamItem::Session(s)
        | StreamItem::Result(RunResult {
            session_id: Some(s),
            ..
        }) = &item
        {
            self.session_id = Some(s.clone());
        }
        let lines = self.shown(&item);
        self.keep(item);
        lines
    }

    fn shown(&mut self, item: &StreamItem) -> Vec<Shown> {
        match item {
            StreamItem::Tool { name, input } => self.own_line(format_tool_output(name, input)),
            StreamItem::Notice(n) => self.own_line(format!("⚠ {n}")),
            _ => {
                let said = self.said(item).unwrap_or_default();
                let shown = self.live.add(&said);
                if Profile::of(self.harness()).whole_messages {
                    self.live.end_line();
                }
                shown
            }
        }
    }

    /// A line that isn't part of the answer, so the answer goes on below it.
    fn own_line(&mut self, line: String) -> Vec<Shown> {
        self.live.end_line();
        vec![Shown::Line(line)]
    }

    /// The text to show for an item: a piece of the answer as it comes, or all of it at the
    /// end when no piece came.
    fn said(&self, item: &StreamItem) -> Option<String> {
        match item {
            StreamItem::Text(t) => Some(t.clone()),
            StreamItem::Result(r) if !self.emitted_text => r.text.clone().or(self.answer()),
            _ => None,
        }
    }

    /// The answer put together from the stream, if any came.
    fn answer(&self) -> Option<String> {
        let answer = self.answer.trim();
        (!answer.is_empty()).then(|| answer.to_string())
    }

    fn keep(&mut self, item: StreamItem) {
        match item {
            StreamItem::Text(t) => self.add_to_answer(&t),
            StreamItem::Tool { .. } => self.answer.clear(),
            StreamItem::Result(r) => self.end_with(r),
            StreamItem::Session(_) | StreamItem::Usage(_) | StreamItem::Notice(_) => {}
        }
    }

    fn add_to_answer(&mut self, piece: &str) {
        // Whole messages stay on separate lines, so a closing `Verdict:` line stays one.
        let whole = Profile::of(self.harness()).whole_messages;
        if whole && !self.answer.is_empty() && !self.answer.ends_with('\n') {
            self.answer.push('\n');
        }
        self.answer.push_str(piece);
        self.emitted_text = true;
    }

    fn end_with(&mut self, mut result: RunResult) {
        self.emitted_stop = true;
        result.text = result.text.or(self.answer());
        self.result = Some(result);
    }

    /// Asks the run to stop, once.
    fn cancel(&mut self, own_group: bool) {
        if self.cancelled_at.is_none() {
            self.cancelled_at = Some(Instant::now());
            signal(&mut self.child, own_group, false);
        }
    }

    /// Kills a cancelled run that didn't stop in time.
    fn kill_overdue(&mut self, own_group: bool) {
        let overdue = |t: Instant| t.elapsed() >= KILL_GRACE;
        if !self.killed && self.cancelled_at.is_some_and(overdue) {
            signal(&mut self.child, own_group, true);
            self.killed = true;
        }
    }

    /// The end of what the run wrote to stderr, if anything.
    fn last_errors(&self) -> Option<String> {
        let tail = self.stderr.read_out();
        let skipped = tail.len().saturating_sub(5);
        let lines: Vec<String> = tail.into_iter().skip(skipped).collect();
        Some(lines.join("\n")).filter(|s| !s.trim().is_empty())
    }
}

/// What an item says was used. `line` is where it came from: a `result` line can carry more
/// than its [`StreamItem::Result`].
fn usage_of(harness: Harness, item: &StreamItem, line: &str) -> Option<UsageDelta> {
    match item {
        StreamItem::Usage(u) => Some(*u),
        StreamItem::Result(_) => parse_result_usage(harness, line),
        _ => None,
    }
}

/// Starts runs, queues prompts for busy agents, and collects what finished.
pub struct Dispatcher {
    paths: RunPaths,
    /// Start each run in its own process group, so cancelling also stops what it started.
    /// The CLI keeps runs in its own group instead, so Ctrl-C reaches them.
    own_group: bool,
    active: HashMap<String, Active>,
    queues: HashMap<String, VecDeque<Submitted>>,
    /// With a cap: runs whose agent was free, waiting for a place, first come first served.
    cap: Option<Arc<RunCap>>,
    capped: VecDeque<Submitted>,
    last_session: HashMap<String, String>,
    /// What each session used so far, by session id: see [`Active::newly_used`].
    session_tokens: HashMap<String, Tokens>,
    serial: u64,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    updates: Vec<RunUpdate>,
    /// Notes already logged, so the log says each one once (`kept .claude/skills/tdd …`).
    noted: std::collections::HashSet<String>,
}

impl Dispatcher {
    pub fn new(paths: RunPaths, own_group: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let records = load_records(&paths.runs_log);
        Self {
            last_session: last_sessions(&records),
            session_tokens: session_tokens(&records),
            paths,
            own_group,
            active: HashMap::new(),
            queues: HashMap::new(),
            cap: None,
            capped: VecDeque::new(),
            serial: 0,
            tx,
            rx,
            updates: Vec::new(),
            noted: std::collections::HashSet::new(),
        }
    }

    /// Runs at most `cap.limit()` runs at once, counting what else holds the cap.
    pub fn with_cap(mut self, cap: Arc<RunCap>) -> Self {
        self.cap = Some(cap);
        self
    }

    /// Whether the agent has a run going, or one waiting for a place under the cap.
    fn busy(&self, agent: &str) -> bool {
        self.active.contains_key(agent) || self.capped.iter().any(|r| r.spec.agent_id == agent)
    }

    /// Starts `spec`, or queues it behind the agent's current run.
    pub fn submit(&mut self, spec: RunSpec) {
        let agent = spec.agent_id.clone();
        let run = Submitted::now(spec);
        if self.busy(&agent) {
            let queue = self.queues.entry(agent.clone()).or_default();
            queue.push_back(run);
            let waiting = queue.len();
            self.updates.push(RunUpdate::Queued { agent, waiting });
        } else {
            self.admit(run);
        }
    }

    /// Starts `run` if the cap has a place for it; else it waits for one.
    fn admit(&mut self, run: Submitted) {
        let Some(cap) = &self.cap else {
            return self.start(run);
        };
        if self.capped.is_empty() && cap.try_take() {
            return self.start(run);
        }
        let (ahead, limit) = (self.capped.len(), cap.limit());
        self.updates.push(RunUpdate::Capped {
            agent: run.spec.agent_id.clone(),
            ahead,
            limit,
        });
        self.capped.push_back(run);
    }

    /// Starts the runs waiting for the cap, oldest first, while it has places.
    fn start_capped(&mut self) {
        while !self.capped.is_empty() && self.cap.as_ref().is_some_and(|c| c.try_take()) {
            if let Some(run) = self.capped.pop_front() {
                self.start(run);
            }
        }
    }

    /// Stops the agent's run and drops its queue. Returns whether there was anything to stop.
    pub fn cancel(&mut self, agent: &str) -> bool {
        let before = self.capped.len();
        self.capped.retain(|r| r.spec.agent_id != agent);
        let dropped = self.queues.remove(agent).map_or(0, |q| q.len()) + before - self.capped.len();
        match self.active.get_mut(agent) {
            Some(a) => {
                a.cancel(self.own_group);
                true
            }
            None => dropped > 0,
        }
    }

    /// Stops the run tagged `tag`, or drops it from its agent's queue, and leaves the agent's
    /// other runs alone. Returns whether there was anything to stop.
    pub fn cancel_tag(&mut self, tag: &str) -> bool {
        let freed = self.drop_capped(tag);
        let dropped = self.drop_queued(tag);
        let stopped = self.stop_tagged(tag);
        let found = dropped || stopped || !freed.is_empty();
        // An agent whose waiting run went is free for its next one.
        for agent in freed {
            if !self.busy(&agent) {
                self.start_next(&agent);
            }
        }
        found
    }

    /// Drops the runs tagged `tag` that wait for the cap, and returns their agents.
    fn drop_capped(&mut self, tag: &str) -> Vec<String> {
        let tagged = self.capped.iter().filter(|r| r.spec.is_tagged(tag));
        let agents = tagged.map(|r| r.spec.agent_id.clone()).collect();
        self.capped.retain(|r| !r.spec.is_tagged(tag));
        agents
    }

    /// Drops the runs tagged `tag` from every agent's queue; whether there were any.
    fn drop_queued(&mut self, tag: &str) -> bool {
        let mut found = false;
        for queue in self.queues.values_mut() {
            let before = queue.len();
            queue.retain(|r| !r.spec.is_tagged(tag));
            found |= queue.len() < before;
        }
        self.queues.retain(|_, q| !q.is_empty());
        found
    }

    /// Stops the runs tagged `tag` that go now; whether there were any.
    fn stop_tagged(&mut self, tag: &str) -> bool {
        let mut found = false;
        for a in self.active.values_mut().filter(|a| a.spec.is_tagged(tag)) {
            a.cancel(self.own_group);
            found = true;
        }
        found
    }

    /// Whether the agent is running, and how many prompts wait behind it.
    pub fn status(&self, agent: &str) -> (bool, usize) {
        let capped = self.capped.iter();
        let capped = capped.filter(|r| r.spec.agent_id == agent).count();
        (
            self.active.contains_key(agent),
            self.queues.get(agent).map_or(0, VecDeque::len) + capped,
        )
    }

    /// Reads the runs' output and returns what happened since the last call.
    pub fn poll(&mut self) -> Vec<RunUpdate> {
        // A place may have come free outside the dispatcher (a setup ended).
        self.start_capped();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Line(serial, line) => self.heard(serial, &line),
                Msg::Eof(serial) => self.ended(serial),
            }
        }
        for a in self.active.values_mut() {
            a.kill_overdue(self.own_group);
        }
        std::mem::take(&mut self.updates)
    }

    /// Takes in a line that run `serial` printed.
    fn heard(&mut self, serial: u64, line: &str) {
        let Some(a) = self.active.values_mut().find(|a| a.serial == serial) else {
            return;
        };
        let harness = a.harness();
        let agent = a.spec.agent_id.clone();
        let Some(item) = parse_stream_line(harness, line) else {
            return;
        };
        if let Some(event) = stream_wire_event(harness, &agent, &item) {
            // Like a hook, a run never stalls because the office can't hear it.
            let _ = crate::events::append_wire_event(&self.paths.events, &event);
        }
        let usage = usage_of(harness, &item, line)
            .map(|usage| a.newly_used(usage, &mut self.session_tokens))
            .map(|usage| usage.priced(harness, a.spec.price));
        if let Some(usage) = usage {
            a.usage.add(UsageTotal::of(usage, Some(harness)));
        }
        let shown = a.hear(item).into_iter();
        self.updates
            .extend(shown.map(|shown| shown.update(agent.clone())));
        self.updates
            .extend(usage.map(|usage| RunUpdate::Usage { agent, usage }));
    }

    /// Run `serial` printed its last line.
    fn ended(&mut self, serial: u64) {
        let run = self.active.iter().find(|(_, a)| a.serial == serial);
        if let Some(agent) = run.map(|(agent, _)| agent.clone()) {
            self.finish(&agent);
        }
    }

    /// Stops every run (recording each as cancelled) and drops the queues. Called on quit.
    pub fn shutdown(&mut self) {
        self.queues.clear();
        self.capped.clear();
        for a in self.active.values_mut() {
            a.cancelled_at.get_or_insert_with(Instant::now);
            signal(&mut a.child, self.own_group, false);
        }
        let agents: Vec<String> = self.active.keys().cloned().collect();
        for agent in agents {
            let Some(mut a) = self.active.remove(&agent) else {
                continue;
            };
            let status = wait_or_kill(&mut a.child, self.own_group, KILL_GRACE);
            // A worktree job waiting for a place mustn't wait forever.
            if let Some(cap) = &self.cap {
                cap.give_back();
            }
            let rec = record(a, status);
            let _ = append_record(&self.paths.runs_log, &rec);
        }
    }

    fn start(&mut self, run: Submitted) {
        let started = self.spawn(&run);
        let spec = run.spec;
        match started {
            Ok((active, notes)) => {
                self.updates.push(RunUpdate::Started {
                    agent: spec.agent_id.clone(),
                    prompt: spec.prompt.clone(),
                    resumed: active.session_id.clone(),
                    notes,
                });
                self.active.insert(spec.agent_id.clone(), active);
            }
            Err(error) => {
                if let Some(cap) = &self.cap {
                    cap.give_back();
                }
                self.updates.push(RunUpdate::Failed {
                    agent: spec.agent_id.clone(),
                    prompt: spec.prompt.clone(),
                    error,
                    tag: spec.tag.clone(),
                });
                self.start_capped();
                self.start_next(&spec.agent_id);
            }
        }
    }

    fn start_next(&mut self, agent: &str) {
        let next = self.queues.get_mut(agent).and_then(VecDeque::pop_front);
        if self.queues.get(agent).is_some_and(VecDeque::is_empty) {
            self.queues.remove(agent);
        }
        if let Some(run) = next {
            self.admit(run);
        }
    }

    /// Starts the run, and returns it with what to log about it.
    fn spawn(&mut self, run: &Submitted) -> Result<(Active, Vec<String>), String> {
        let spec = &run.spec;
        let harness = spec.harness.ok_or_else(|| {
            format!(
                "{} has no harness; set harness = \"claude\", \"gemini\", \"antigravity\", \
                 \"codex\" or \"opencode\" in hakoniwa.toml",
                spec.agent_id
            )
        })?;
        let session = self.session_for(spec)?;
        let cwd = self.run_folder(spec)?;
        let notes = self.install_skills(spec, harness, &cwd)?;
        let active = self.launch(run, harness, session, &cwd);
        active.map(|active| (active, notes))
    }

    /// The session the run continues, if any.
    fn session_for(&self, spec: &RunSpec) -> Result<Option<String>, String> {
        let last = self.last_session.get(&spec.agent_id);
        match &spec.resume {
            Resume::New => Ok(None),
            Resume::Session(s) => Ok(Some(s.clone())),
            Resume::Last => last.cloned().map(Some).ok_or_else(|| {
                format!(
                    "{} has no earlier session to resume; start one with /run",
                    spec.agent_id
                )
            }),
        }
    }

    /// The folder the run works in; an agent's own worktree is made when missing.
    fn run_folder(&self, spec: &RunSpec) -> Result<PathBuf, String> {
        let project = &self.paths.project;
        if let Some(folder) = &spec.folder {
            let folder = project.join(folder);
            return if folder.is_dir() {
                Ok(folder)
            } else {
                Err(format!(
                    "couldn't run in {}: no such folder",
                    folder.display()
                ))
            };
        }
        match &spec.worktree {
            Some(w) => ensure_worktree(project, w, &spec.agent_id).map_err(|e| e.to_string()),
            None => Ok(project.clone()),
        }
    }

    /// Starts the harness's program in `cwd`, and the threads that read what it prints.
    fn launch(
        &mut self,
        run: &Submitted,
        harness: Harness,
        session: Option<String>,
        cwd: &Path,
    ) -> Result<Active, String> {
        let spec = &run.spec;
        let profile = Profile::of(harness);
        self.serial += 1;
        let serial = self.serial;
        let run_id = format!("{}-{:x}-{serial}", spec.agent_id, std::process::id());
        let bin = (profile.bin)(&self.paths);
        let mut cmd = Command::new(bin);
        let mut args = (profile.args)(spec, session.as_deref(), &self.paths);
        if let Some(plans) = &spec.plans {
            allow_folder(harness, &mut args, &self.paths.project.join(plans));
        }
        cmd.args(args)
            .current_dir(cwd)
            .env("HAKONIWA_AGENT_ID", &spec.agent_id)
            .env(RUN_ENV, &run_id)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        if self.own_group {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| profile.start_error(bin, &e))?;
        let start = Start::now(run.at);

        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        read_stdout(stdout, serial, self.tx.clone());
        Ok(Active {
            serial,
            run_id,
            spec: spec.clone(),
            start,
            child,
            session_id: session,
            result: None,
            answer: String::new(),
            live: LiveText::default(),
            usage: UsageTotal::default(),
            session_tokens: None,
            emitted_text: false,
            emitted_stop: false,
            stderr: ErrorTail::of(stderr),
            cancelled_at: None,
            killed: false,
        })
    }

    /// Installs the agent's `skills` for a run in `cwd`, and returns what to log about it.
    fn install_skills(
        &mut self,
        spec: &RunSpec,
        harness: Harness,
        cwd: &Path,
    ) -> Result<Vec<String>, String> {
        if spec.skills.is_empty() {
            return Ok(Vec::new());
        }
        let done = self.put_skills(spec, harness, cwd)?;
        let mut notes = skill_notes(&done);
        // What was kept is said once, not on every run.
        let kept = done.kept.iter().map(|(name, rel)| {
            format!(
                "kept {} as it is: Hakoniwa didn't install it, so {name} isn't updated",
                rel.display()
            )
        });
        let agent = &spec.agent_id;
        notes.extend(kept.filter(|note| self.noted.insert(format!("{agent}\n{note}"))));
        Ok(notes)
    }

    /// Puts the agent's `skills` where its harness reads them in `cwd`. In a worktree,
    /// Hakoniwa's copies are kept out of git.
    fn put_skills(
        &self,
        spec: &RunSpec,
        harness: Harness,
        cwd: &Path,
    ) -> Result<RunSkills, String> {
        let index = SkillIndex::discover(&self.paths.project, self.paths.home.as_deref());
        let done =
            crate::skills::install_for_run(&index, &self.paths.project, cwd, harness, &spec.skills)
                .map_err(|e| e.to_string())?;
        if spec.worktree.is_some() && !done.copies.is_empty() {
            exclude_from_git(cwd, &done.copies).map_err(|e| e.to_string())?;
        }
        Ok(done)
    }

    /// The run's output ended: collect its exit, record it, and start the next prompt.
    fn finish(&mut self, agent: &str) {
        let Some(mut a) = self.active.remove(agent) else {
            return;
        };
        let status = wait_or_kill(&mut a.child, self.own_group, Duration::from_secs(5));
        // Given back once the process is gone, so two never overlap past the cap.
        if let Some(cap) = &self.cap {
            cap.give_back();
        }
        let silent = Profile::of(a.harness()).may_end_silently && !a.emitted_stop;
        let rec = record(a, status);
        if silent {
            let event = turn_ended(&rec.agent, rec.ok);
            let _ = crate::events::append_wire_event(&self.paths.events, &event);
        }
        self.log_run(rec);
        self.start_capped();
        self.start_next(agent);
    }

    /// Keeps a finished run in `runs.jsonl`, and its session to resume.
    fn log_run(&mut self, rec: RunRecord) {
        if let Err(e) = append_record(&self.paths.runs_log, &rec) {
            self.updates.push(RunUpdate::Failed {
                agent: rec.agent.clone(),
                prompt: rec.prompt.clone(),
                error: format!("couldn't write '{}': {e}", self.paths.runs_log.display()),
                tag: None,
            });
        }
        if let Some(s) = &rec.session_id {
            self.last_session.insert(rec.agent.clone(), s.clone());
        }
        self.updates.push(RunUpdate::Finished(Box::new(rec)));
    }
}

/// What to log about the skills installed for a run.
fn skill_notes(done: &RunSkills) -> Vec<String> {
    let did = [("installed", &done.installed), ("updated", &done.updated)];
    did.into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(did, names)| format!("{did} skills: {}", names.join(", ")))
        .collect()
}

/// Whole milliseconds, unless there are too many to count.
fn millis(d: Duration) -> Option<u64> {
    u64::try_from(d.as_millis()).ok()
}

/// The record of a run that ended with `status`.
fn record(mut a: Active, status: Option<ExitStatus>) -> RunRecord {
    // First: reading why a run failed can wait for its stderr.
    let took = a.start.at.elapsed();
    let exit_code = status.and_then(|s| s.code());
    let cancelled = a.cancelled_at.is_some();
    let answer = a.answer();
    let reported = a.result.take();
    let is_error = reported.as_ref().map(|r| r.is_error);
    let result = reported.unwrap_or_default();
    let ok = !cancelled && exit_code == Some(0) && !result.is_error;
    let failed = !ok && !cancelled;
    let error = failed.then(|| a.last_errors()).flatten();
    let cost = a.usage.priced.map(Usd::amount);
    RunRecord {
        v: RUN_VERSION,
        agent: a.spec.agent_id,
        run_id: Some(a.run_id),
        prompt: a.spec.prompt,
        ok,
        cancelled,
        session_id: a.session_id,
        exit_code,
        is_error,
        subtype: result.subtype,
        result: result.text.or(answer),
        cost_usd: result.cost_usd.or(cost),
        cost_estimated: result.cost_usd.is_none() && a.usage.estimated,
        session_tokens: a.session_tokens,
        // A system clock set before 1970 gives no start.
        started_at_ms: a
            .start
            .wall
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(millis),
        duration_ms: millis(took),
        queued_ms: millis(a.start.queued),
        error,
        tag: a.spec.tag,
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Reads stdout line by line (lossily, so odd bytes can't end the run early).
fn read_stdout(stdout: ChildStdout, serial: u64, tx: mpsc::Sender<Msg>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(Msg::Line(serial, line)).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = tx.send(Msg::Eof(serial));
    });
}

/// The last lines of a run's stderr, to explain a failure.
struct ErrorTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    /// Closes once stderr has been read to its end.
    end: mpsc::Receiver<()>,
}

impl ErrorTail {
    fn of(stderr: ChildStderr) -> Self {
        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let (open, end) = mpsc::channel();
        let tail = Arc::clone(&lines);
        std::thread::spawn(move || {
            read_stderr(stderr, &tail);
            drop(open);
        });
        Self { lines, end }
    }

    /// The lines, once the run is over. It ends when its stdout does, and stderr may be a
    /// moment behind.
    fn read_out(&self) -> VecDeque<String> {
        // Either way there is nothing more to wait for: it was all read, or time is up.
        let _ = self.end.recv_timeout(STDERR_GRACE);
        self.lines.lock().map(|t| t.clone()).unwrap_or_default()
    }
}

fn read_stderr(stderr: ChildStderr, tail: &Mutex<VecDeque<String>>) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => keep_line(tail, String::from_utf8_lossy(&buf).trim_end()),
        }
    }
}

fn keep_line(tail: &Mutex<VecDeque<String>>, line: &str) {
    if let Ok(mut t) = tail.lock() {
        t.push_back(line.to_string());
        while t.len() > STDERR_TAIL {
            t.pop_front();
        }
    }
}

/// Sends SIGTERM (or SIGKILL with `kill`) to the run, and to everything it started when it
/// has its own process group.
fn signal(child: &mut Child, group: bool, kill: bool) {
    #[cfg(unix)]
    {
        let sig = if kill { libc::SIGKILL } else { libc::SIGTERM };
        let pid = child.id() as libc::pid_t;
        // SAFETY: plain signal syscalls on a process id we started; failure only means the
        // process is already gone.
        unsafe {
            if group {
                libc::killpg(pid, sig);
            } else {
                libc::kill(pid, sig);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (group, kill);
        let _ = child.kill();
    }
}

/// Waits up to `grace` for the run to exit, then kills it.
fn wait_or_kill(child: &mut Child, group: bool, grace: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        if let Some(exited) = child.try_wait().transpose() {
            return exited.ok();
        }
        if Instant::now() >= deadline {
            signal(child, group, true);
            return child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Options for `hakoniwa run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOptions {
    pub agent: String,
    pub prompt: String,
    pub resume: Resume,
    pub config_path: Option<PathBuf>,
}

#[derive(Default)]
struct RunArgs {
    agent: Option<String>,
    resume: Option<Resume>,
    config_path: Option<PathBuf>,
    words: Vec<String>,
}

const FLAGS: Table<RunArgs> = Table {
    kind: "run flag",
    word: Some(|o, word| {
        o.words.push(word);
        Ok(())
    }),
    flags: &[
        Flag::value(&["--agent", "-a"], |o, v| {
            o.agent = Some(v);
            Ok(())
        }),
        Flag::value(&["--resume", "-r"], |o, v| {
            o.resume = Some(match v.as_str() {
                "last" => Resume::Last,
                _ => Resume::Session(v),
            });
            Ok(())
        }),
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
        Flag::rest(&["--"], |o, words| o.words.extend(words)),
    ],
};

/// Parses the arguments after `run`.
pub fn parse_args(args: &[String]) -> Result<RunOptions, ConfigError> {
    let mut opts = RunArgs::default();
    FLAGS.parse(args, &mut opts)?;
    let agent = opts
        .agent
        .ok_or_else(|| ConfigError::new("run needs --agent <id>"))?;
    let prompt = opts.words.join(" ");
    if prompt.trim().is_empty() {
        return Err(ConfigError::new(
            "run needs a prompt, like: hakoniwa run --agent dev \"fix the build\"",
        ));
    }
    Ok(RunOptions {
        agent,
        prompt,
        resume: opts.resume.unwrap_or(Resume::New),
        config_path: opts.config_path,
    })
}

/// `hakoniwa run`: starts one run, waits for it, prints its result, and returns the exit code.
pub fn run_cli(opts: &RunOptions) -> Result<i32, ConfigError> {
    let cfg = StudioConfig::load_or_default(opts.config_path.as_deref())?;
    let app = crate::app::App::from_config(&cfg);
    let idx = app.resolve_agent(&opts.agent).map_err(ConfigError::new)?;
    let agent = &app.agents[idx].id;
    let spec = spec_for(&cfg, agent, opts.prompt.clone(), opts.resume.clone());
    let paths = RunPaths::from_config(&cfg)?;
    if let Some(note) = spec
        .harness
        .and_then(|h| headless_note(h, agent, &paths.events))
    {
        eprintln!("hakoniwa run: {note}");
    }
    let mut dispatcher = Dispatcher::new(paths, false);
    dispatcher.submit(spec);
    Ok(wait_for_run(&mut dispatcher, agent))
}

/// What to know about how a run's tool permissions are handled, if anything.
fn headless_note(harness: Harness, agent: &str, events: &Path) -> Option<String> {
    if let Some(note) = Profile::of(harness).headless {
        return Some(note.to_string());
    }
    let open = crate::gate::is_alive(&crate::gate::alive_file(events));
    (!open).then(|| {
        format!(
            "Hakoniwa isn't open, so any tool permission {agent} asks for is denied. Open \
             Hakoniwa to answer them at the gate."
        )
    })
}

/// Prints how the run goes until it ends, and returns the exit code.
fn wait_for_run(dispatcher: &mut Dispatcher, agent: &str) -> i32 {
    loop {
        let updates = dispatcher.poll();
        if let Some(code) = updates.iter().find_map(|u| print_update(agent, u)) {
            return code;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Prints what happened to the run. Returns the exit code when that was its end.
fn print_update(agent: &str, update: &RunUpdate) -> Option<i32> {
    match update {
        RunUpdate::Started { resumed, notes, .. } => {
            print_start(agent, resumed.as_deref(), notes);
            None
        }
        RunUpdate::Failed { error, .. } => {
            eprintln!("hakoniwa run: {error}");
            Some(1)
        }
        RunUpdate::Finished(rec) => Some(print_result(agent, rec)),
        _ => None,
    }
}

fn print_start(agent: &str, resumed: Option<&str>, notes: &[String]) {
    for note in notes {
        eprintln!("hakoniwa run: {agent} {note}");
    }
    let started = resumed.map_or("started".into(), |s| format!("resumed session {s}"));
    eprintln!("hakoniwa run: {agent} {started}");
}

fn print_result(agent: &str, rec: &RunRecord) -> i32 {
    if let Some(text) = &rec.result {
        println!("{text}");
    }
    if let Some(err) = &rec.error {
        eprintln!("{err}");
    }
    let session = rec.session_id.as_deref().unwrap_or("-");
    let (how, code) = if rec.ok {
        ("finished", 0)
    } else {
        ("failed", rec.exit_code.filter(|&c| c != 0).unwrap_or(1))
    };
    eprintln!("hakoniwa run: {agent} {how} (session {session})");
    code
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hakoniwa-run-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A stand-in for `claude`: records its arguments, environment and folder, then prints
    /// stream-json. A prompt containing `slow` keeps it busy (through a child process, as a
    /// real tool call would); `brief` makes it take a moment; `fail` makes it fail.
    fn fake_claude(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$(dirname "$0")/calls.log"
{ printf 'agent=%s run=%s cwd=%s\n' "$HAKONIWA_AGENT_ID" "$HAKONIWA_RUN_ID" "$(pwd)"; [ -n "$HAKONIWA_TICKET" ] && printf 'ticket=%s\n' "$HAKONIWA_TICKET"; for a in "$@"; do printf 'arg=%s\n' "$a"; done; echo end; } >> "$log"
prompt=""
for a in "$@"; do prompt="$a"; done
echo '{"type":"system","subtype":"init","session_id":"sess-'"$$"'"}'
case "$prompt" in
  *slow*) sleep 30 ;;
  *brief*) sleep 0.3 ;;
esac
case "$prompt" in
  *fail*) echo "boom: no credit" >&2; exit 3 ;;
esac
echo '{"type":"assistant","message":{"content":[]}}'
first=$(printf '%s\n' "$prompt" | head -n 1)
# A folder that asks for it gets a change from every run, for the ship tests: in a file of
# its ticket's own with .fake-writes-own, so parallel tickets don't conflict.
if [ -f .fake-writes-own ]; then printf '%s\n' "$first" >> "work-$HAKONIWA_TICKET.txt"
elif [ -f .fake-writes ]; then printf '%s\n' "$first" >> work-log.txt; fi
echo '{"type":"result","subtype":"success","is_error":false,"result":"Did: '"$first"'","session_id":"sess-'"$$"'","total_cost_usd":0.25}'
"#;
        fake_bin(dir, "fake-claude", script)
    }

    /// A stand-in for `gemini`, with Gemini CLI's stream-json: it reads a file, then answers
    /// in pieces. A prompt containing `fail` ends in an error `result`.
    fn fake_gemini(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$(dirname "$0")/calls.log"
{ printf 'agent=%s run=%s cwd=%s\n' "$HAKONIWA_AGENT_ID" "$HAKONIWA_RUN_ID" "$(pwd)"; for a in "$@"; do printf 'arg=%s\n' "$a"; done; echo end; } >> "$log"
echo '{"type":"init","timestamp":"t","session_id":"gem-'"$$"'","model":"gemini-x"}'
echo '{"type":"message","role":"user","content":"hi"}'
echo '{"type":"message","role":"assistant","content":"Let me look.","delta":true}'
echo '{"type":"tool_use","tool_name":"read_file","tool_id":"t1","parameters":{"absolute_path":"/w/src/main.rs"}}'
echo '{"type":"tool_result","tool_id":"t1","status":"success","output":"..."}'
case "$*" in
  *fail*) echo '{"type":"result","status":"error","error":{"type":"FatalTurnLimitedError","message":"turn limit reached"},"stats":{}}'; exit 53 ;;
esac
echo '{"type":"message","role":"assistant","content":"All ","delta":true}'
echo '{"type":"message","role":"assistant","content":"done.","delta":true}'
echo '{"type":"result","status":"success","stats":{"total_tokens":10}}'
"#;
        fake_bin(dir, "fake-gemini", script)
    }

    /// A stand-in for `agy`, with Antigravity's stream-json (as agy 1.5.31 writes it): it runs
    /// a command, then answers in pieces. A prompt containing `fail` ends in an `ERROR` result.
    fn fake_agy(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$(dirname "$0")/calls.log"
{ printf 'agent=%s run=%s cwd=%s\n' "$HAKONIWA_AGENT_ID" "$HAKONIWA_RUN_ID" "$(pwd)"; for a in "$@"; do printf 'arg=%s\n' "$a"; done; echo end; } >> "$log"
c="agy-$$"
echo '{"event":"init","conversation_id":"'"$c"'","init":{"cwd":"/w","tools":["run_command"],"permission_mode":"request-review"}}'
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":0,"state":"DONE","step_type":"user_input"}}'
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Let me check."}}'
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test"}}}}'
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test"},"output":"ok"}}}'
case "$*" in
  *fail*) echo '{"event":"result","result":{"conversation_id":"'"$c"'","status":"ERROR","response":"","error":"quota exhausted","finished_reason":"error"}}'; echo 'error: quota exhausted' >&2; exit 1 ;;
esac
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"All "}}'
echo '{"event":"step_update","step_update":{"conversation_id":"'"$c"'","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"green."}}'
echo '{"event":"result","result":{"conversation_id":"'"$c"'","status":"SUCCESS","response":"All green.","num_turns":1}}'
"#;
        fake_bin(dir, "fake-agy", script)
    }

    fn fake_bin(dir: &Path, name: &str, script: &str) -> PathBuf {
        let bin = dir.join(name);
        fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A thread that forked while the script was open for writing holds it open until it
        // execs, and running the script meanwhile fails with "Text file busy". Wait that out.
        const ETXTBSY: i32 = 26;
        for _ in 0..200 {
            match Command::new(&bin).arg("--probe").status() {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => break,
            }
        }
        bin
    }

    /// A stand-in for `codex` (`codex exec --json`).
    fn fake_codex(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$(dirname "$0")/calls.log"
{ printf 'agent=%s run=%s cwd=%s\n' "$HAKONIWA_AGENT_ID" "$HAKONIWA_RUN_ID" "$(pwd)"; for a in "$@"; do printf 'arg=%s\n' "$a"; done; echo end; } >> "$log"
echo '{"type":"thread.started","thread_id":"th-'"$$"'"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cargo test"}}'
case "$*" in
  *fail*) echo '{"type":"turn.failed","error":{"message":"rate limit"}}'; exit 1 ;;
  *review*)
    echo '{"type":"item.completed","item":{"id":"e1","type":"error","message":"stream disconnected; retrying","severity":"warning"}}'
    echo '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"Looks fine overall."}}'
    echo '{"type":"item.completed","item":{"id":"m2","type":"agent_message","text":"Verdict: block"}}'
    echo '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}'
    exit 0 ;;
esac
echo '{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"Tests pass."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":1200,"cached_input_tokens":400,"output_tokens":180}}'
"#;
        fake_bin(dir, "fake-codex", script)
    }

    /// A stand-in for `opencode` (`opencode run --format json`).
    fn fake_opencode(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$(dirname "$0")/calls.log"
{ printf 'agent=%s run=%s cwd=%s\n' "$HAKONIWA_AGENT_ID" "$HAKONIWA_RUN_ID" "$(pwd)"; for a in "$@"; do printf 'arg=%s\n' "$a"; done; echo end; } >> "$log"
echo '{"type":"step_start","sessionID":"ses-'"$$"'"}'
echo '{"type":"tool_use","part":{"tool":"edit","state":{"input":{"file_path":"src/lib.rs"}}}}'
case "$*" in
  *fail*) echo '{"type":"error","error":{"data":{"message":"provider timeout"}}}'; exit 1 ;;
esac
echo '{"type":"text","part":{"text":"Patched src/lib.rs."}}'
echo '{"type":"step_finish","part":{"tokens":{"input":800,"output":200,"cache":{"read":100}},"cost":0.04}}'
"#;
        fake_bin(dir, "fake-opencode", script)
    }

    /// Paths in `dir`, with a stand-in for each harness.
    pub(crate) fn paths(dir: &Path) -> RunPaths {
        RunPaths {
            project: dir.to_path_buf(),
            events: dir.join(".hakoniwa/events.jsonl"),
            decisions: dir.join(".hakoniwa/decisions.jsonl"),
            runs_log: dir.join(".hakoniwa/runs.jsonl"),
            hakoniwa_bin: PathBuf::from("/opt/hakoniwa"),
            claude_bin: fake_claude(dir),
            gemini_bin: fake_gemini(dir),
            agy_bin: fake_agy(dir),
            codex_bin: fake_codex(dir),
            opencode_bin: fake_opencode(dir),
            home: None,
        }
    }

    #[test]
    fn a_run_may_write_to_the_plans_where_its_harness_has_a_flag_for_it() {
        let args = |harness, session: Option<&str>| {
            let mut args = match harness {
                Harness::Claude => claude_args(&spec("a", "go"), session, "{}"),
                Harness::Gemini => gemini_args(&spec("a", "go"), session),
                Harness::Antigravity => agy_args(&spec("a", "go"), session),
                Harness::Codex => codex_args(&spec("a", "go"), session),
                Harness::OpenCode => opencode_args(&spec("a", "go"), session),
            };
            allow_folder(harness, &mut args, Path::new("/p/.scratch"));
            args
        };
        let flag = "--add-dir=/p/.scratch";
        assert_eq!(args(Harness::Claude, None)[..2], [flag, "-p"]);
        assert_eq!(args(Harness::Antigravity, None)[0], flag);
        assert_eq!(args(Harness::Codex, None)[..2], ["exec", flag]);
        assert_eq!(
            args(Harness::Codex, Some("s"))[..3],
            ["exec", flag, "resume"]
        );
        assert_eq!(
            args(Harness::Gemini, None)[0],
            "--include-directories=/p/.scratch"
        );
        assert_eq!(
            args(Harness::OpenCode, None),
            opencode_args(&spec("a", "go"), None)
        );
    }

    #[test]
    fn a_run_from_a_config_with_local_tickets_gets_the_plans_full_path() {
        let dir = temp_dir("plans-flag");
        let toml =
            "[studio]\ntickets = \"local\"\n[[agents]]\nid = \"dev\"\nharness = \"claude\"\n";
        let cfg = StudioConfig::parse_toml(toml).unwrap();
        let mut d = Dispatcher::new(paths(&dir), false);
        d.submit(spec_for(&cfg, "dev", "go".into(), Resume::New));
        settle(&mut d, 1);
        let calls = fs::read_to_string(dir.join("calls.log")).unwrap();
        let flag = format!("arg=--add-dir={}", dir.join(".scratch").display());
        assert!(calls.lines().any(|l| l == flag), "{calls}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn spec(agent: &str, prompt: &str) -> RunSpec {
        RunSpec {
            agent_id: agent.to_string(),
            harness: Some(Harness::Claude),
            model: None,
            price: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            worktree: None,
            folder: None,
            env: Vec::new(),
            plans: None,
            skills: Vec::new(),
            prompt: prompt.to_string(),
            resume: Resume::New,
            tag: None,
        }
    }

    /// Polls until `n` runs have finished or failed, or panics after 10 s.
    fn settle(d: &mut Dispatcher, n: usize) -> Vec<RunUpdate> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        loop {
            all.extend(d.poll());
            let done = all
                .iter()
                .filter(|u| matches!(u, RunUpdate::Finished(_) | RunUpdate::Failed { .. }))
                .count();
            if done >= n {
                return all;
            }
            assert!(Instant::now() < deadline, "runs didn't finish: {all:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Real `git`, and the fake `gh` a test put in `dir`.
    fn ship_tools(dir: &Path) -> crate::ship::Tools {
        crate::ship::Tools {
            git: PathBuf::from("git"),
            gh: dir.join("fake-gh"),
            glab: dir.join("fake-glab"),
        }
    }

    /// Runs `/pipeline <input>` through a real dispatcher and the fake harness, answering
    /// each gate with `answer`, until the chain ends. Returns the app and the prompts sent.
    fn drive_pipeline(
        dir: &Path,
        toml: &str,
        input: &str,
        answer: bool,
    ) -> (crate::app::App, Vec<String>) {
        use crate::app::{AgentAction, App, RunAction, TicketAction, WorktreeAction};
        let cfg = StudioConfig::parse_toml(toml).unwrap();
        let mut app = App::from_config(&cfg);
        app.set_project_dir(dir.to_path_buf());
        let mut d = Dispatcher::new(paths(dir), true);
        if let Some(n) = cfg.max_parallel_runs {
            d = d.with_cap(RunCap::new(n));
        }
        app.input.set(format!("/pipeline {input}"));
        app.submit_command();
        let mut prompts = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            for action in app.take_run_actions() {
                match action {
                    RunAction::Agent(AgentAction::Run {
                        agent,
                        prompt,
                        resume: _,
                        tag,
                        folder,
                        env,
                    }) => {
                        prompts.push(prompt.clone());
                        let mut spec = spec_for(&cfg, &agent, prompt, Resume::New);
                        spec.tag = tag;
                        spec.folder = folder;
                        spec.env = env;
                        d.submit(spec);
                    }
                    RunAction::Agent(AgentAction::Cancel { agent }) => {
                        d.cancel(&agent);
                    }
                    RunAction::Agent(AgentAction::CancelRun { tag }) => {
                        d.cancel_tag(&tag);
                    }
                    // Each worktree is made at once here, so nothing is left to cancel.
                    RunAction::CancelWorktree { .. } => {}
                    RunAction::Ticket(TicketAction::ReadyPlans { tag, project, dir }) => {
                        app.apply_plans_ready(&tag, crate::plans::get_ready(&project, &dir));
                    }
                    RunAction::Ticket(TicketAction::List {
                        tag,
                        local: Some(query),
                        ..
                    }) => app.apply_ticket_list(&tag, crate::plans::list_kept(&query)),
                    RunAction::Ticket(TicketAction::List {
                        tag, forge, named, ..
                    }) => {
                        let list =
                            crate::tickets::list_issues(&ship_tools(dir), forge, dir, &named);
                        app.apply_ticket_list(&tag, list);
                    }
                    RunAction::Ticket(TicketAction::Prepare { tag, agent }) => {
                        let answer = agent_folder(&cfg, dir, &agent)
                            .and_then(|f| crate::ship::prepare(&ship_tools(dir), &f));
                        app.apply_ship_answer(&tag, crate::ship::ShipAnswer::Prepared(answer));
                    }
                    RunAction::Ticket(TicketAction::Ship {
                        tag,
                        agent,
                        request,
                        folder,
                    }) => {
                        let answer = folder
                            .map_or_else(|| agent_folder(&cfg, dir, &agent), Ok)
                            .map_err(crate::ship::ShipError::from)
                            .and_then(|f| crate::ship::ship(&ship_tools(dir), &f, &request));
                        app.apply_ship_answer(&tag, crate::ship::ShipAnswer::Shipped(answer));
                    }
                    RunAction::Worktree(WorktreeAction::Prepare { tag, request }) => {
                        let answer = crate::worktrees::ensure(&ship_tools(dir), &request);
                        app.apply_worktree_answer(
                            &tag,
                            crate::worktrees::WorktreeAnswer::Ready(answer),
                        );
                    }
                    RunAction::Worktree(WorktreeAction::Integrate { tag, request }) => {
                        let answer = crate::worktrees::integrate(&ship_tools(dir), &request);
                        app.apply_worktree_answer(
                            &tag,
                            crate::worktrees::WorktreeAnswer::Integrated(answer),
                        );
                    }
                    RunAction::Worktree(WorktreeAction::Clean { tag, request }) => {
                        let answer = crate::worktrees::clean_now(&ship_tools(dir), &request);
                        app.apply_worktree_answer(
                            &tag,
                            crate::worktrees::WorktreeAnswer::Cleaned(answer),
                        );
                    }
                    RunAction::Worktree(WorktreeAction::Remove { tag, removal }) => {
                        let answer = crate::worktrees::remove(&ship_tools(dir), &removal);
                        app.apply_worktree_answer(
                            &tag,
                            crate::worktrees::WorktreeAnswer::Removed(answer),
                        );
                    }
                }
            }
            for update in d.poll() {
                app.apply_run_update(&update);
            }
            if app
                .current_approval()
                .is_some_and(|r| r.kind == crate::app::RequestKind::Pipeline)
            {
                app.approve(answer);
            }
            // Like the app's loop, which goes on after the chain: the last git work runs too.
            if app.chain.is_none() && !app.has_run_actions() {
                return (app, prompts);
            }
            assert!(
                Instant::now() < deadline,
                "the chain didn't end: {:?}",
                app.chain
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    const CHAIN: &str = r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "claude"

[[pipeline]]
name = "spec"
role = "dev"
skill = "to-spec"
reviewers = ["security"]
gate = true

[[pipeline]]
name = "build"
role = "dev"
skill = "tdd"
"#;

    #[test]
    fn a_pipeline_runs_a_full_chain_through_a_fake_harness() {
        use crate::config::StageStatus::Done;
        let dir = temp_dir("pipeline-full");
        let (app, prompts) = drive_pipeline(&dir, CHAIN, "fix login", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        let log: Vec<_> = app.logs.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(statuses, [Done, Done], "{log:#?}");
        assert_eq!(prompts.len(), 3, "{prompts:?}");
        assert_eq!(prompts[0], "/to-spec fix login");
        assert!(prompts[1].starts_with("Review the result of the spec stage"));
        // The build stage hears what spec and its reviewer said, through the real runs.
        assert!(prompts[2].starts_with(
            "/tdd fix login\n\nThe previous stage (spec) handed on:\nDid: /to-spec fix login"
        ));
        assert!(
            prompts[2].contains("Review by Kai:\nDid: Review the result"),
            "{}",
            prompts[2]
        );
        let runs = fs::read_to_string(dir.join(".hakoniwa/runs.jsonl")).unwrap();
        assert_eq!(
            runs.matches("\"tag\":\"pipeline:").count(),
            3,
            "every run is tagged"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pipeline_stops_at_a_rejected_gate_through_a_fake_harness() {
        use crate::config::StageStatus::{Done, Pending};
        let dir = temp_dir("pipeline-reject");
        let (app, prompts) = drive_pipeline(&dir, CHAIN, "fix login", false);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [Done, Pending]);
        assert_eq!(prompts.len(), 2, "the build stage never runs: {prompts:?}");
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("rejected at the gate"))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pipeline_stage_fails_through_a_fake_harness() {
        use crate::config::StageStatus::{Failed, Pending};
        let dir = temp_dir("pipeline-fail");
        // The fake harness fails any prompt that mentions "fail".
        let (app, prompts) = drive_pipeline(&dir, CHAIN, "make it fail", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [Failed, Pending]);
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        let why = app
            .logs
            .iter()
            .find(|l| l.text.contains("spec failed"))
            .unwrap();
        assert!(
            why.text.contains("Mina's run failed: boom: no credit"),
            "{}",
            why.text
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reviewer_with_its_own_worktree_reviews_in_the_workers_folder() {
        const TWO_FOLDERS: &str = r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"
worktree = "wt-mina"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "claude"
worktree = "wt-kai"

[[pipeline]]
name = "build"
role = "dev"
reviewers = ["security"]
"#;
        let dir = temp_dir("review-folder");
        git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git(
            &dir,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        )
        .unwrap();
        // The fake reviewer gives no verdict, so the work waits for a yes, which it gets.
        let (app, prompts) = drive_pipeline(&dir, TWO_FOLDERS, "add login", true);
        use crate::config::StageStatus::Done;
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [Done], "{:?}", app.logs);
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        let minas = format!(
            "cwd={}",
            dir.join("wt-mina").canonicalize().unwrap().display()
        );
        let cwds: Vec<String> = calls(&dir).iter().map(|c| c[0].clone()).collect();
        assert!(
            cwds[0].starts_with("agent=dev ") && cwds[0].ends_with(&minas),
            "{cwds:?}"
        );
        assert!(
            cwds[1].starts_with("agent=sec ") && cwds[1].ends_with(&minas),
            "{cwds:?}"
        );
        assert!(
            !dir.join("wt-kai").exists(),
            "Kai's own worktree isn't needed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ship_stage_opens_stacked_pull_requests_through_real_git_and_a_fake_gh() {
        const SHIP: &str = r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"
worktree = "work"

[[pipeline]]
name = "tdd"
role = "dev"
skill = "tdd"
per_ticket = true
ship = true

[[pipeline]]
name = "check"
role = "dev"
prompt = "Run the tests."
"#;
        let dir = temp_dir("ship");
        let g = |args: &[&str]| git(&dir.join("work"), args).unwrap();
        git(
            &dir,
            &["init", "--quiet", "--bare", "-b", "main", "origin.git"],
        )
        .unwrap();
        git(&dir, &["clone", "--quiet", "origin.git", "work"]).unwrap();
        g(&["config", "user.name", "Test"]);
        g(&["config", "user.email", "test@example.com"]);
        fs::write(dir.join("work/.fake-writes"), "").unwrap();
        g(&["add", ".fake-writes"]);
        g(&["commit", "--quiet", "-m", "first"]);
        g(&["push", "--quiet", "origin", "main"]);
        g(&["remote", "set-head", "origin", "--auto"]);
        crate::tickets::tests::fake_gh(
            &dir,
            r#"printf '%s\n' "$*" >> "$(dirname "$0")/gh-calls.log"
case "$1 $2" in
  'issue list') echo '[{"number":21,"title":"Add a parser"},{"number":20,"title":"Fix login"}]' ;;
  'pr create') echo "https://github.com/o/r/pull/$6" | sed 's|hakoniwa/issue-||' ;;
esac"#,
        );

        let (app, prompts) = drive_pipeline(&dir, SHIP, "work the backlog", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        use crate::config::StageStatus::Done;
        assert_eq!(statuses, [Done, Done], "{:?}", app.logs);

        // One ticket at a time, each told that Hakoniwa ships it.
        assert_eq!(prompts.len(), 3, "{prompts:?}");
        assert!(prompts[0].starts_with("/tdd #20 Fix login\n\n"));
        assert!(prompts[0].ends_with(&crate::pipeline::ship_note(crate::forge::Forge::Github)));
        assert!(prompts[1].starts_with("/tdd #21 Add a parser"));
        assert!(prompts[2].contains("Pull request: https://github.com/o/r/pull/20"));
        assert!(prompts[2].contains("Pull request: https://github.com/o/r/pull/21"));

        // Stacked: #21's branch holds #20's commit, and its pull request goes into #20's branch.
        assert_eq!(
            g(&[
                "log",
                "--format=%s",
                "origin/main..origin/hakoniwa/issue-21"
            ]),
            "Add a parser\nFix login"
        );
        let calls = fs::read_to_string(dir.join("gh-calls.log")).unwrap();
        assert!(calls.contains("pr create --base main --head hakoniwa/issue-20 --title Fix login"));
        assert!(calls.contains(
            "pr create --base hakoniwa/issue-20 --head hakoniwa/issue-21 --title Add a parser"
        ));
        assert!(calls.contains("issue edit 20 --remove-label ready-for-agent"));
        assert!(calls.contains("issue edit 21 --remove-label ready-for-agent"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A git repository at `dir` whose `origin` (beside it) has `main` with one commit.
    /// Its `.fake-writes` makes the fake harness leave a change in every folder it runs in.
    fn repo_with_origin(dir: &Path) -> PathBuf {
        let origin = dir.with_extension("origin.git");
        let _ = fs::remove_dir_all(&origin);
        git(
            dir,
            &[
                "init",
                "--quiet",
                "--bare",
                "-b",
                "main",
                &origin.to_string_lossy(),
            ],
        )
        .unwrap();
        let g = |args: &[&str]| git(dir, args).unwrap();
        g(&["init", "--quiet", "-b", "main"]);
        g(&["config", "user.name", "Test"]);
        g(&["config", "user.email", "test@example.com"]);
        fs::write(dir.join(".fake-writes"), "").unwrap();
        g(&["add", ".fake-writes"]);
        g(&["commit", "--quiet", "-m", "first"]);
        g(&["remote", "add", "origin", &origin.to_string_lossy()]);
        g(&["push", "--quiet", "origin", "main"]);
        g(&["remote", "set-head", "origin", "--auto"]);
        origin
    }

    #[test]
    fn with_worktrees_each_ticket_is_set_up_worked_and_reviewed_in_its_own() {
        const TICKETS: &str = r#"
[worktrees]
port_base = 23000 # its own ports, below those the system gives to outgoing connections
setup = "pwd > setup-ran; echo \"$HAKONIWA_PORT_BASE $APP_URL\" > setup-env"

[worktrees.env]
APP_URL = "http://localhost:{port_base}"

[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"
worktree = "wt-mina"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "dev"
per_ticket = true
reviewers = ["qa"]
"#;
        let dir = temp_dir("ticket-worktrees");
        let origin = repo_with_origin(&dir);
        crate::tickets::tests::fake_gh(
            &dir,
            r#"echo '[{"number":21,"title":"Add a parser"},{"number":20,"title":"Fix login"}]'"#,
        );
        let (app, prompts) = drive_pipeline(&dir, TICKETS, "work the backlog", true);
        use crate::config::StageStatus::Done;
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [Done], "{:?}", app.logs);
        assert_eq!(
            prompts.len(),
            4,
            "a work run and a review per ticket: {prompts:?}"
        );

        let real = dir.canonicalize().unwrap();
        let wt = |n: u64| real.join(format!(".worktrees/issue-{n}"));
        for n in [20, 21] {
            let cwd = format!("cwd={}", wt(n).display());
            let here: Vec<String> = calls(&dir)
                .iter()
                .filter(|c| c[0].ends_with(&cwd))
                .map(|c| format!("{} {}", c[0].split(' ').next().unwrap(), c[1]))
                .collect();
            assert_eq!(
                here,
                [
                    format!("agent=dev ticket={n}"),
                    format!("agent=ren ticket={n}")
                ],
                "every run for the ticket gets its env: {:?}",
                calls(&dir)
            );
            let port = 23_000 + 10 * (n - 20);
            assert_eq!(
                fs::read_to_string(wt(n).join("setup-env")).unwrap().trim(),
                format!("{port} http://localhost:{port}"),
                "setup gets the ticket's env, its own variables filled in"
            );
            assert!(
                fs::read_to_string(wt(n).join(".hakoniwa/ticket.env"))
                    .unwrap()
                    .contains(&format!("export HAKONIWA_TICKET='{n}'"))
            );
            assert_eq!(
                fs::read_to_string(wt(n).join("setup-ran")).unwrap().trim(),
                wt(n).display().to_string(),
                "set up in its worktree before the work"
            );
            assert_eq!(
                git(&wt(n), &["branch", "--show-current"]).unwrap(),
                format!("hakoniwa/issue-{n}")
            );
            // Each starts from origin's main, not from the ticket before.
            assert!(
                fs::read_to_string(wt(n).join("work-log.txt"))
                    .unwrap()
                    .contains(&format!("#{n}"))
            );
            assert!(
                !fs::read_to_string(wt(n).join("work-log.txt"))
                    .unwrap()
                    .contains(&format!("#{}", 41 - n))
            );
        }
        assert!(
            !dir.join("wt-mina").exists(),
            "Mina's own worktree isn't used"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_pool_works_the_backlog_under_the_run_cap_and_a_failed_ticket_waits_for_you() {
        const POOL: &str = r#"
[studio]
max_parallel_runs = 1

[worktrees]
port_base = 43000
test = 'echo "$HAKONIWA_TICKET" > suite-ran'

[[agents]]
id = "dev"
name = "Mina"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
harness = "claude"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "tdd"
role = ["dev", "kai"]
per_ticket = true
reviewers = ["qa"]

[[pipeline]]
name = "qa"
role = "ren"
"#;
        let dir = temp_dir("pool");
        let origin = repo_with_origin(&dir);
        // The fake harness fails a prompt that mentions "fail".
        crate::tickets::tests::fake_gh(
            &dir,
            r#"echo '[{"number":20,"title":"Fix login"},{"number":21,"title":"Add a parser"},{"number":22,"title":"Make the import fail"}]'"#,
        );
        let (app, _) = drive_pipeline(&dir, POOL, "work the backlog", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        // QA is handed #22's failure, and the fake harness fails any prompt that says "fail".
        assert_eq!(
            statuses,
            [
                crate::config::StageStatus::Done,
                crate::config::StageStatus::Failed
            ],
            "{:?}",
            app.logs
        );
        let logs: Vec<&str> = app.logs.iter().map(|l| l.text.as_str()).collect();
        assert!(
            logs.iter()
                .any(|l| l.starts_with("[warn] [Pipeline] #22 Make the import fail failed: ")),
            "{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|l| l.starts_with("[GATE] Pipeline: tdd needs you. ")
                    && l.contains("#22 Make the import fail: Mina's run failed: ")),
            "{logs:?}"
        );
        assert!(logs.contains(&"[Pipeline] tdd: going on without what failed"));

        let real = dir.canonicalize().unwrap();
        let in_worktree = |n: u64| -> Vec<String> {
            let cwd = format!(
                "cwd={}",
                real.join(format!(".worktrees/issue-{n}")).display()
            );
            calls(&dir)
                .iter()
                .filter(|c| c[0].ends_with(&cwd))
                .map(|c| c[0].split(' ').next().unwrap().to_string())
                .collect()
        };
        // Both pool agents took a ticket; each ticket was worked once, in its worktree.
        assert_eq!(in_worktree(20), ["agent=dev", "agent=ren"]);
        assert_eq!(in_worktree(21), ["agent=kai", "agent=ren"]);
        let failed = in_worktree(22);
        assert_eq!(failed.len(), 1, "worked, failed, not reviewed: {failed:?}");
        // The two done were integrated. Both agents appended to work-log.txt, so #21
        // conflicts with #20: answered Y, #20 is integrated and tested alone, and QA runs there.
        for line in [
            "[Pipeline] tdd: integrating #20, #21 in .worktrees/integration (slot 3)",
            "[GATE] Pipeline: tdd needs you. #21 Add a parser conflicts with #20 in work-log.txt. \
             Go on without #21? Its issue stays open and its worktree and branch stay.",
            "[Pipeline] tdd: integrating #20 in .worktrees/integration (slot 3)",
            "[Pipeline] qa: working in the integration worktree .worktrees/integration",
        ] {
            assert!(logs.contains(&line), "{line:?} not in {logs:#?}");
        }
        assert!(
            logs.iter()
                .any(|l| l.starts_with("[Pipeline] tdd: integrated at "))
        );
        let integration = real.join(".worktrees/integration");
        assert_eq!(
            fs::read_to_string(integration.join("suite-ran")).unwrap(),
            "integration\n"
        );
        let qa: Vec<_> = calls(&dir)
            .into_iter()
            .filter(|c| c[0].ends_with(&format!("cwd={}", integration.display())))
            .collect();
        assert_eq!(qa.len(), 1, "{qa:?}");
        assert!(qa[0][0].starts_with("agent=ren"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn with_worktrees_a_ship_stage_stacks_its_tickets_and_removes_each_worktree_once_shipped() {
        const SHIP: &str = r#"
[worktrees]
dir = ".tickets"
port_base = 42000
teardown = "echo \"$HAKONIWA_TICKET\" >> ../../torn-down"

[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "dev"
per_ticket = true
ship = true
"#;
        let dir = temp_dir("ship-worktrees");
        let origin = repo_with_origin(&dir);
        // Left in the project by someone: it stays, since tickets don't work there.
        fs::write(dir.join("mine.txt"), "draft").unwrap();
        crate::tickets::tests::fake_gh(
            &dir,
            r#"printf '%s\n' "$*" >> "$(dirname "$0")/gh-calls.log"
case "$1 $2" in
  'issue list') echo '[{"number":21,"title":"Add a parser"},{"number":20,"title":"Fix login"}]' ;;
  'pr create') echo "https://github.com/o/r/pull/$6" | sed 's|hakoniwa/issue-||' ;;
esac"#,
        );
        let (app, prompts) = drive_pipeline(&dir, SHIP, "work the backlog", true);
        use crate::config::StageStatus::Done;
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [Done], "{:?}", app.logs);
        assert_eq!(prompts.len(), 2, "{prompts:?}");

        let real = dir.canonicalize().unwrap();
        let cwds: Vec<String> = calls(&dir).iter().map(|c| c[0].clone()).collect();
        assert!(cwds[0].ends_with(&format!("cwd={}", real.join(".tickets/issue-20").display())));
        assert!(cwds[1].ends_with(&format!("cwd={}", real.join(".tickets/issue-21").display())));
        let calls = fs::read_to_string(dir.join("gh-calls.log")).unwrap();
        assert!(calls.contains("pr create --base main --head hakoniwa/issue-20 --title Fix login"));
        assert!(calls.contains(
            "pr create --base hakoniwa/issue-20 --head hakoniwa/issue-21 --title Add a parser"
        ));
        let g = |args: &[&str]| git(&dir, args).unwrap();
        assert_eq!(
            g(&[
                "log",
                "--format=%s",
                "origin/main..origin/hakoniwa/issue-21"
            ]),
            "Add a parser\nFix login",
            "stacked on the ticket before"
        );
        // Shipped: the worktrees are gone, the branches stay, the project is as it was.
        assert!(!dir.join(".tickets/issue-20").exists());
        assert!(!dir.join(".tickets/issue-21").exists());
        assert_eq!(g(&["branch", "--show-current"]), "main");
        assert_eq!(fs::read_to_string(dir.join("mine.txt")).unwrap(), "draft");
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("removed its worktree .tickets/issue-21"))
        );
        assert_eq!(
            fs::read_to_string(dir.join("torn-down")).unwrap(),
            "20\n21\n",
            "each torn down, with its env, before it went"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_rate_limited_pull_request_is_tried_again_without_another_run() {
        const SHIP: &str = r#"
[worktrees]
port_base = 45000

[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "dev"
per_ticket = true
ship = true
"#;
        let dir = temp_dir("ship-rate-limit");
        let origin = repo_with_origin(&dir);
        crate::tickets::tests::fake_gh(
            &dir,
            r#"here="$(dirname "$0")"
printf '%s\n' "$*" >> "$here/gh-calls.log"
case "$1 $2" in
  'issue list') echo '[{"number":20,"title":"Fix login"}]' ;;
  'pr create')
    if [ ! -e "$here/limited" ]; then
      touch "$here/limited"
      echo 'GraphQL: API rate limit already exceeded' >&2
      exit 1
    fi
    echo 'https://github.com/o/r/pull/20' ;;
esac"#,
        );
        let (app, prompts) = drive_pipeline(&dir, SHIP, "work the backlog", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            [crate::config::StageStatus::Done],
            "{:?}",
            app.logs
        );
        assert_eq!(prompts.len(), 1, "the agent ran once: {prompts:?}");
        assert!(app.logs.iter().any(|l| l.text.contains(
            "couldn't open its pull request: fake-gh pr failed: GraphQL: API rate limit already \
             exceeded. Try again?"
        )));
        let calls = fs::read_to_string(dir.join("gh-calls.log")).unwrap();
        assert_eq!(calls.matches("pr create").count(), 2, "{calls}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_shipping_pool_opens_a_pull_request_per_integrated_ticket_then_clean_removes_the_rest() {
        const SHIP: &str = r#"
[worktrees]
port_base = 44000
teardown = "echo \"$HAKONIWA_TICKET\" >> ../../torn-down"
test = "test -f work-20.txt && test -f work-21.txt"

[[agents]]
id = "dev"
name = "Mina"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
harness = "claude"

[[pipeline]]
name = "tdd"
role = ["dev", "kai"]
per_ticket = true
ship = true
"#;
        let dir = temp_dir("ship-pool");
        let origin = repo_with_origin(&dir);
        let g = |args: &[&str]| git(&dir, args).unwrap();
        fs::write(dir.join(".fake-writes-own"), "").unwrap();
        g(&["add", ".fake-writes-own"]);
        g(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "own",
        ]);
        g(&["push", "-q", "origin", "main"]);
        crate::tickets::tests::fake_gh(
            &dir,
            r#"printf '%s\n' "$*" >> "$(dirname "$0")/gh-calls.log"
case "$1 $2" in
  'issue list') echo '[{"number":21,"title":"Add a parser"},{"number":20,"title":"Fix login"}]' ;;
  'pr create') echo "https://github.com/o/r/pull/$6" | sed 's|hakoniwa/issue-||' ;;
esac"#,
        );
        let (mut app, _) = drive_pipeline(&dir, SHIP, "work the backlog", true);
        let statuses: Vec<_> = app.pipeline.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            [crate::config::StageStatus::Done],
            "{:?}",
            app.logs
        );

        // One pull request each, into main, opened after both passed the suite together.
        let calls = fs::read_to_string(dir.join("gh-calls.log")).unwrap();
        for n in [20, 21] {
            assert!(
                calls.contains(&format!("pr create --base main --head hakoniwa/issue-{n}")),
                "{calls}"
            );
            assert_eq!(
                g(&[
                    "diff",
                    "--name-only",
                    "origin/main",
                    &format!("origin/hakoniwa/issue-{n}")
                ]),
                format!("work-{n}.txt"),
                "only its own work"
            );
        }
        assert!(
            calls.contains("Merge in this order: #20, #21. The full suite passed"),
            "{calls}"
        );
        let shipped = calls.find("--head hakoniwa/issue-20").unwrap();
        assert!(
            shipped < calls.find("--head hakoniwa/issue-21").unwrap(),
            "in merge order"
        );

        // Shipped tickets' worktrees went, torn down with their env; the integration's stays.
        assert!(!dir.join(".worktrees/issue-20").exists());
        assert!(!dir.join(".worktrees/issue-21").exists());
        assert_eq!(
            fs::read_to_string(dir.join("torn-down")).unwrap(),
            "20\n21\n"
        );
        assert!(dir.join(".worktrees/integration").exists());

        // /pipeline clean takes the rest, with its own env for the teardown; branches stay.
        app.input.set("/pipeline clean");
        app.submit_command();
        for action in app.take_run_actions() {
            if let crate::app::RunAction::Worktree(crate::app::WorktreeAction::Clean {
                tag,
                request,
            }) = action
            {
                let answer = crate::worktrees::clean_now(&ship_tools(&dir), &request);
                app.apply_worktree_answer(&tag, crate::worktrees::WorktreeAnswer::Cleaned(answer));
            }
        }
        assert!(!dir.join(".worktrees/integration").exists());
        assert_eq!(
            fs::read_to_string(dir.join("torn-down")).unwrap(),
            "20\n21\nintegration\n"
        );
        assert!(
            app.logs
                .iter()
                .any(|l| l.text == "[Pipeline] clean: removed .worktrees/integration")
        );
        assert!(g(&["branch", "--list", "hakoniwa/*"]).contains("hakoniwa/integration"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    /// A `gh` that opens pull requests and refuses everything about issues, after `first`.
    fn gh_without_issues(dir: &Path, first: &str) {
        let script = r#"
printf '%s\n' "$*" >> "$(dirname "$0")/gh-calls.log"
case "$1 $2" in
  issue*) echo 'no issues here' >&2; exit 1 ;;
  'pr create') echo "https://github.com/o/r/pull/$6" | sed 's|hakoniwa/plan-auth-||' ;;
esac"#;
        crate::tickets::tests::fake_gh(dir, &format!("{first}{script}"));
    }

    /// Writes ticket `n` of the feature `auth`, and returns its file.
    fn put_ticket(dir: &Path, n: u64, title: &str, blocked_by: &str) -> PathBuf {
        let folder = dir.join(".scratch/auth/issues");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{n:02}-ticket.md"));
        let text = format!(
            "# {n:02}: {title}\n\nCloses #5.\n\n**Blocked by:** {blocked_by}\n\n\
             **Status:** ready-for-agent\n"
        );
        fs::write(&file, text).unwrap();
        file
    }

    /// Everything git and GitHub were told: commit messages, branches, and calls to `gh`.
    fn told_to_github(dir: &Path) -> String {
        let git = |args: &[&str]| git(dir, args).unwrap();
        let calls = fs::read_to_string(dir.join("gh-calls.log")).unwrap();
        let commits = git(&["log", "--branches", "--format=%B"]);
        let branches = git(&["branch", "--format=%(refname:short)"]);
        [calls, commits, branches].join("\n")
    }

    fn assert_no_issue_told(told: &str) {
        let is_issue = |part: &str| part.starts_with(|c: char| c.is_ascii_digit());
        assert!(!told.split('#').skip(1).any(is_issue), "{told}");
        assert!(!told.lines().any(|l| l.starts_with("issue ")), "{told}");
    }

    const SHIP_LOCAL: &str = r#"
[studio]
tickets = "local"

[worktrees]
port_base = 46000

[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "dev"
per_ticket = true
ship = true
"#;

    #[test]
    fn local_tickets_ship_stacked_and_what_waits_for_one_starts_once_it_is_done() {
        use crate::config::StageStatus::Done;
        let dir = temp_dir("ship-local");
        let origin = repo_with_origin(&dir);
        gh_without_issues(&dir, "");
        let first = put_ticket(&dir, 1, "Fix #5", "None");
        let second = put_ticket(&dir, 2, "Add retry", "1");
        let (app, prompts) = drive_pipeline(&dir, SHIP_LOCAL, "auth", true);
        assert_eq!(app.pipeline[0].status, Done, "{:?}", app.logs);
        assert_eq!(prompts.len(), 2, "{prompts:?}");

        let g = |args: &[&str]| git(&dir, args).unwrap();
        let stack = "origin/main..origin/hakoniwa/plan-auth-2";
        assert_eq!(
            g(&["log", "--format=%B", stack]),
            "Add retry\n\nPlan: auth ticket 2\n\nFix #\u{200b}5\n\nPlan: auth ticket 1"
        );
        assert_eq!(
            g(&["diff", "--name-only", "origin/main", "hakoniwa/plan-auth-2"]),
            "work-log.txt"
        );
        let told = told_to_github(&dir);
        assert_no_issue_told(&told);
        assert!(told.contains("pr create --base main --head hakoniwa/plan-auth-1"));
        assert!(told.contains("pr create --base hakoniwa/plan-auth-1 --head hakoniwa/plan-auth-2"));
        assert!(told.contains(
            "Plan: `auth` (ticket 2).\n\nStacked on ticket 1, https://github.com/o/r/pull/1 "
        ));
        for (n, file) in [(1, &first), (2, &second)] {
            let text = fs::read_to_string(file).unwrap();
            let end = format!(
                "**Status:** shipped\nPR: https://github.com/o/r/pull/{n}\n\
                 Branch: hakoniwa/plan-auth-{n}\n"
            );
            assert!(text.ends_with(&end), "{text}");
            assert!(text.contains("Closes #5."), "the file keeps its words");
        }

        // The next run leaves both alone, and what waits for them until you say it is merged.
        put_ticket(&dir, 3, "Cap tries", "2");
        let (app, prompts) = drive_pipeline(&dir, SHIP_LOCAL, "auth", false);
        assert_eq!(prompts, [] as [String; 0]);
        let blocked =
            "ticket 3 is blocked by ticket 2 (shipped, so mark it done once it is merged)";
        assert!(
            app.logs.iter().any(|l| l.text.contains(blocked)),
            "{:?}",
            app.logs
        );
        let text = fs::read_to_string(&second).unwrap();
        fs::write(&second, text.replace("shipped", "done")).unwrap();
        let (app, prompts) = drive_pipeline(&dir, SHIP_LOCAL, "auth", true);
        assert_eq!(app.pipeline[0].status, Done, "{:?}", app.logs);
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].contains("auth ticket 3: Cap tries"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_pools_local_tickets_ship_once_integrated_then_clean_removes_only_ours() {
        let dir = temp_dir("ship-local-pool");
        let origin = repo_with_origin(&dir);
        let g = |args: &[&str]| git(&dir, args).unwrap();
        fs::write(dir.join(".fake-writes-own"), "").unwrap();
        g(&["add", ".fake-writes-own"]);
        g(&["commit", "-qm", "own"]);
        g(&["push", "-q", "origin", "main"]);
        gh_without_issues(&dir, "");
        put_ticket(&dir, 1, "Fix #5", "None");
        put_ticket(&dir, 2, "Add retry", "None");
        let pool = SHIP_LOCAL
            .replace(
                "role = \"dev\"\nper_ticket",
                "role = [\"dev\", \"kai\"]\nper_ticket",
            )
            .replace("port_base = 46000", "port_base = 47000\ntest = \"true\"");
        let (mut app, _) = drive_pipeline(&dir, &pool, "auth", true);
        let done = crate::config::StageStatus::Done;
        assert_eq!(app.pipeline[0].status, done, "{:?}", app.logs);
        assert_eq!(
            g(&[
                "log",
                "--merges",
                "--reverse",
                "--format=%s",
                "hakoniwa/integration"
            ]),
            "Merge ticket 1 (hakoniwa/plan-auth-1)\nMerge ticket 2 (hakoniwa/plan-auth-2)"
        );
        let told = told_to_github(&dir);
        assert_no_issue_told(&told);
        for n in [1, 2] {
            let opened = format!("pr create --base main --head hakoniwa/plan-auth-{n} ");
            assert!(told.contains(&opened), "{told}");
            let branch = format!("origin/hakoniwa/plan-auth-{n}");
            assert_eq!(
                g(&["diff", "--name-only", "origin/main", &branch]),
                format!("work-{n}.txt")
            );
            let file = dir.join(format!(".scratch/auth/issues/{n:02}-ticket.md"));
            assert!(
                fs::read_to_string(file)
                    .unwrap()
                    .contains("**Status:** shipped\n")
            );
        }
        assert!(told.contains("Merge in this order: ticket 1, ticket 2. The full suite passed"));

        // One a stopped run left, and one of yours.
        for name in ["plan-auth-9", "plan-mine"] {
            g(&[
                "worktree",
                "add",
                "-q",
                "--detach",
                &format!(".worktrees/{name}"),
            ]);
        }
        app.input.set("/pipeline clean");
        app.submit_command();
        for action in app.take_run_actions() {
            let crate::app::RunAction::Worktree(crate::app::WorktreeAction::Clean {
                request, ..
            }) = action
            else {
                panic!("{action:?}")
            };
            crate::worktrees::clean_now(&ship_tools(&dir), &request).unwrap();
        }
        let left = fs::read_dir(dir.join(".worktrees")).unwrap();
        let left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["plan-mine"]);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    /// What `glab` was told, and that `gh` never ran.
    fn told_to_gitlab(dir: &Path) -> String {
        assert!(!dir.join("gh.log").exists(), "gh ran");
        let calls = fs::read_to_string(dir.join("glab-calls.log")).unwrap();
        let commands = |line: &&str| line.starts_with("mr ") || line.starts_with("issue ");
        assert!(calls.lines().filter(commands).all(|l| l.starts_with("mr ")));
        calls
    }

    /// Nothing an agent or you read on a GitLab project may speak of GitHub.
    fn assert_speaks_gitlab(app: &crate::app::App, prompts: &[String], calls: &str) {
        let logs = app.logs.iter().map(|l| l.text.as_str());
        let read = logs
            .chain(prompts.iter().map(String::as_str))
            .chain([calls]);
        for text in read {
            let text = text.to_lowercase();
            assert!(
                !text.contains("pull request") && !text.contains("github"),
                "{text}"
            );
        }
    }

    fn on_gitlab(toml: &str) -> String {
        toml.replace("[studio]", "[studio]\nforge = \"gitlab\"")
    }

    #[test]
    fn local_tickets_ship_as_stacked_merge_requests_through_a_fake_glab() {
        use crate::config::StageStatus::Done;
        let dir = temp_dir("ship-gitlab");
        let origin = repo_with_origin(&dir);
        gh_without_issues(&dir, "");
        crate::gitlab::tests::fake_glab(&dir, "");
        let first = put_ticket(&dir, 1, "Fix #5", "None");
        let second = put_ticket(&dir, 2, "Add retry", "1");
        let text = fs::read_to_string(&second).unwrap();
        fs::write(
            &second,
            text.replace("Closes #5.", "/merge\n  /approve\n\n/close"),
        )
        .unwrap();
        let toml = on_gitlab(SHIP_LOCAL).replace("46000", "49000");
        let (app, prompts) = drive_pipeline(&dir, &toml, "auth", true);
        assert_eq!(app.pipeline[0].status, Done, "{:?}", app.logs);

        let calls = told_to_gitlab(&dir);
        let link = |n: u64| format!("https://gitlab.example.org/o/r/-/merge_requests/{n}");
        for (n, base, file) in [(1, "main", &first), (2, "hakoniwa/plan-auth-1", &second)] {
            let create =
                format!("mr create --source-branch hakoniwa/plan-auth-{n} --target-branch {base} ");
            assert!(calls.contains(&create), "{calls}");
            let marked = format!(
                "**Status:** shipped\nPR: {}\nBranch: hakoniwa/plan-auth-{n}\n",
                link(n)
            );
            assert!(fs::read_to_string(file).unwrap().ends_with(&marked));
            let logged = format!("merge request {}", link(n));
            assert!(
                app.logs.iter().any(|l| l.text.ends_with(&logged)),
                "{:?}",
                app.logs
            );
        }
        let stacked = format!(
            "Plan: `auth` (ticket 2).\n\nStacked on ticket 1, {} (`hakoniwa/plan-auth-1`): merge \
             that first. When the merge deletes its branch, GitLab moves this merge request",
            link(1)
        );
        assert!(calls.contains(&stacked), "{calls}");
        assert!(
            calls.contains("\n\\/merge\n  \\/approve\n\n\\/close\n"),
            "{calls}"
        );
        assert!(
            !calls.lines().any(|l| l.trim_start().starts_with('/')),
            "{calls}"
        );
        assert_no_issue_told(&calls);
        assert_speaks_gitlab(&app, &prompts, &calls);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_pools_local_tickets_open_merge_requests_into_the_default_branch() {
        let dir = temp_dir("ship-gitlab-pool");
        let origin = repo_with_origin(&dir);
        fs::write(dir.join(".fake-writes-own"), "").unwrap();
        for args in [
            &["add", ".fake-writes-own"][..],
            &["commit", "-qm", "own"],
            &["push", "-q", "origin", "main"],
        ] {
            git(&dir, args).unwrap();
        }
        gh_without_issues(&dir, "");
        crate::gitlab::tests::fake_glab(&dir, "");
        put_ticket(&dir, 1, "Fix login", "None");
        put_ticket(&dir, 2, "Add retry", "None");
        let pool = on_gitlab(SHIP_LOCAL)
            .replace(
                "role = \"dev\"\nper_ticket",
                "role = [\"dev\", \"kai\"]\nper_ticket",
            )
            .replace("port_base = 46000", "port_base = 50000\ntest = \"true\"");
        let (app, prompts) = drive_pipeline(&dir, &pool, "auth", true);
        let done = crate::config::StageStatus::Done;
        assert_eq!(app.pipeline[0].status, done, "{:?}", app.logs);
        let calls = told_to_gitlab(&dir);
        for n in [1, 2] {
            let create =
                format!("mr create --source-branch hakoniwa/plan-auth-{n} --target-branch main ");
            assert!(calls.contains(&create), "{calls}");
        }
        assert!(calls.contains("Merge in this order: ticket 1, ticket 2. The full suite passed"));
        assert_speaks_gitlab(&app, &prompts, &calls);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_gitlab_projects_issues_are_worked_and_ship_as_merge_requests_that_close_them() {
        use crate::config::StageStatus::Done;
        let dir = temp_dir("gitlab-issues");
        let origin = repo_with_origin(&dir);
        gh_without_issues(&dir, "");
        crate::gitlab::tests::fake_glab(&dir, "");
        crate::gitlab::tests::put_page(
            &dir,
            1,
            r#"[{"iid":12,"title":"Add retry","description":"Part of #7","epic_iid":9},
                {"iid":11,"title":"Fix login","description":"Part of #7"},
                {"iid":30,"title":"Not asked for","description":null}]"#,
        );
        let toml = on_gitlab(SHIP_LOCAL)
            .replace("tickets = \"local\"", "")
            .replace("46000", "51000");
        let input = "https://gitlab.example.org/o/r/-/work_items/7#note_123 and #9";
        let (app, prompts) = drive_pipeline(&dir, &toml, input, true);
        assert_eq!(app.pipeline[0].status, Done, "{:?}", app.logs);
        assert_eq!(prompts.len(), 2, "{prompts:?}");

        assert!(!dir.join("gh.log").exists(), "gh ran");
        let calls = fs::read_to_string(dir.join("glab-calls.log")).unwrap();
        for (n, base) in [(11, "main"), (12, "hakoniwa/issue-11")] {
            let create =
                format!("mr create --source-branch hakoniwa/issue-{n} --target-branch {base} ");
            assert!(calls.contains(&create), "{calls}");
            let description = fs::read_to_string(dir.join(format!("open-{n}"))).unwrap();
            assert!(
                description.starts_with(&format!("Closes #{n}.")),
                "{description}"
            );
            let unlabel = format!("issue update {n} --unlabel ready-for-agent");
            assert!(calls.lines().any(|l| l == unlabel), "{calls}");
        }
        // The epic both are in isn't issue 9, which was named and has no ready ticket.
        let refused = "[warn] tdd: #9 isn't an open issue labelled ready-for-agent";
        let warned = app.logs.iter().any(|l| l.text.contains(refused));
        assert!(warned, "{:?}", app.logs);
        assert_speaks_gitlab(&app, &prompts, &calls);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_ticket_file_that_cant_be_marked_is_a_full_warning_and_the_pipeline_goes_on() {
        let dir = temp_dir("ship-local-unmarked");
        let origin = repo_with_origin(&dir);
        let first = put_ticket(&dir, 1, "Fix login", "None");
        put_ticket(&dir, 2, "Add retry", "1");
        // Somebody moves the first ticket's file while its pull request opens.
        gh_without_issues(&dir, &format!("rm -f '{}'", first.display()));
        let toml = SHIP_LOCAL.replace("46000", "48000");
        let (app, prompts) = drive_pipeline(&dir, &toml, "auth", true);
        let done = crate::config::StageStatus::Done;
        assert_eq!(app.pipeline[0].status, done, "{:?}", app.logs);
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        let warnings: Vec<&str> = app
            .logs
            .iter()
            .map(|l| l.text.as_str())
            .filter(|t| t.starts_with("[warn] "))
            .collect();
        let [warning] = warnings[..] else {
            panic!("{warnings:?}")
        };
        let by_hand = format!(
            "Set these lines in {} by hand, or it is worked again: `Status: shipped`, \
             `PR: https://github.com/o/r/pull/1`, `Branch: hakoniwa/plan-auth-1`",
            first.display()
        );
        assert!(warning.ends_with(&by_hand), "{warning}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&origin);
    }

    #[test]
    fn a_per_ticket_stage_runs_each_ticket_through_a_fake_harness_and_gh() {
        use crate::config::StageStatus::{Done, Failed};
        const TICKETS: &str = r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "dev"
skill = "tdd"
per_ticket = true

[[pipeline]]
name = "check"
role = "dev"
prompt = "Run the tests."
"#;
        let gh = |dir: &Path, body: &str| crate::tickets::tests::fake_gh(dir, body);
        let statuses =
            |app: &crate::app::App| app.pipeline.iter().map(|s| s.status).collect::<Vec<_>>();

        // Several tickets: one run each, oldest first, then the next stage.
        let dir = temp_dir("tickets-some");
        gh(
            &dir,
            r#"echo '[{"number":21,"title":"Add a parser"},{"number":20,"title":"Fix login"}]'"#,
        );
        let (app, prompts) = drive_pipeline(&dir, TICKETS, "work the backlog", true);
        assert_eq!(statuses(&app), [Done, Done]);
        assert_eq!(prompts.len(), 3, "{prompts:?}");
        assert_eq!(prompts[0], "/tdd #20 Fix login");
        assert_eq!(prompts[1], "/tdd #21 Add a parser");
        assert!(
            prompts[2].contains(
                "## #20 Fix login\nDid: /tdd #20 Fix login\n\n## #21 Add a parser\nDid: /tdd #21 Add a parser"
            ),
            "{}",
            prompts[2]
        );
        let _ = fs::remove_dir_all(&dir);

        // None: the stage says so and the chain moves on.
        let dir = temp_dir("tickets-none");
        gh(&dir, "echo '[]'");
        let (app, prompts) = drive_pipeline(&dir, TICKETS, "work the backlog", true);
        assert_eq!(statuses(&app), [Done, Done]);
        assert_eq!(prompts.len(), 1, "only the check stage runs: {prompts:?}");
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("tdd: no ready-for-agent tickets"))
        );
        let _ = fs::remove_dir_all(&dir);

        // One failing (the fake harness fails a prompt that mentions "fail").
        let dir = temp_dir("tickets-fail");
        gh(
            &dir,
            r#"echo '[{"number":5,"title":"Make it fail"},{"number":6,"title":"Fine"}]'"#,
        );
        let (app, _) = drive_pipeline(&dir, TICKETS, "work the backlog", true);
        assert_eq!(statuses(&app)[0], Failed);
        let why = app
            .logs
            .iter()
            .find(|l| l.text.contains("tdd failed"))
            .unwrap();
        assert!(
            why.text
                .contains("#5 Make it fail: Mina's run failed: boom: no credit"),
            "{}",
            why.text
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn finished(updates: &[RunUpdate]) -> Vec<&RunRecord> {
        updates
            .iter()
            .filter_map(|u| match u {
                RunUpdate::Finished(r) => Some(&**r),
                _ => None,
            })
            .collect()
    }

    /// The output lines these updates leave on screen.
    fn output(updates: &[RunUpdate]) -> Vec<&str> {
        let mut lines = Vec::new();
        for update in updates {
            match update {
                RunUpdate::Output { line, .. } => lines.push(line.as_str()),
                RunUpdate::OutputGrew { line, .. } => {
                    *lines.last_mut().expect("a line to grow") = line.as_str();
                }
                _ => {}
            }
        }
        lines
    }

    #[test]
    fn an_answer_in_pieces_is_shown_in_its_own_lines() {
        let dir = temp_dir("pieces");
        let mut d = Dispatcher::new(paths(&dir), true);
        for (harness, said) in [
            (Harness::Gemini, ["Let me look.", "All done."]),
            (Harness::Antigravity, ["Let me check.", "All green."]),
        ] {
            let mut run = spec("ren", "check it");
            run.harness = Some(harness);
            d.submit(run);
            let updates = settle(&mut d, 1);
            let lines = output(&updates);
            assert_eq!([lines[0], lines[2]], said, "{lines:?}");
            assert!(lines[1].starts_with("[tool]"), "{lines:?}");
            assert_eq!(lines.len(), 3, "{lines:?}");
        }
        let mut run = spec("ren", "review it");
        run.harness = Some(Harness::Codex);
        d.submit(run);
        let updates = settle(&mut d, 1);
        let lines = output(&updates);
        let whole = ["Looks fine overall.", "Verdict: block"];
        assert!(whole.iter().all(|m| lines.contains(m)), "{lines:?}");
    }

    /// However a text is cut into pieces, its own lines are shown, without the blank ones.
    #[test]
    fn where_a_text_is_cut_changes_no_line() {
        let mut seed = 7_u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        for _ in 0..5_000 {
            let letters: Vec<&str> = (0..next(30))
                .map(|_| ["a", "語", " ", "\n", "\r\n"][next(5) as usize])
                .collect();
            let mut live = LiveText::default();
            let mut updates = Vec::new();
            let mut rest = letters.as_slice();
            while !rest.is_empty() {
                let (piece, after) = rest.split_at((1 + next(6) as usize).min(rest.len()));
                let shown = live.add(&piece.concat()).into_iter();
                updates.extend(shown.map(|s| s.update("ren".into())));
                rest = after;
            }
            let text = letters.concat();
            let wanted = text.lines().map(str::trim_end).filter(|l| !l.is_empty());
            assert_eq!(output(&updates), wanted.collect::<Vec<_>>(), "{text:?}");
        }
    }

    fn calls(dir: &Path) -> Vec<Vec<String>> {
        let text = fs::read_to_string(dir.join("calls.log")).unwrap_or_default();
        text.split("end\n")
            .filter(|c| !c.trim().is_empty())
            .map(|c| c.lines().map(str::to_string).collect())
            .collect()
    }

    #[test]
    fn the_run_hooks_report_to_hakoniwa_and_gate_permission_requests() {
        let p = RunPaths {
            project: PathBuf::from("/p"),
            events: PathBuf::from("/p/.hakoniwa/events.jsonl"),
            decisions: PathBuf::from("/p/my decisions.jsonl"),
            runs_log: PathBuf::from("/p/.hakoniwa/runs.jsonl"),
            hakoniwa_bin: PathBuf::from("/usr/local/bin/hakoniwa"),
            claude_bin: PathBuf::from("claude"),
            gemini_bin: PathBuf::from("gemini"),
            agy_bin: PathBuf::from("agy"),
            codex_bin: PathBuf::from("codex"),
            opencode_bin: PathBuf::from("opencode"),
            home: None,
        };
        let v: Value = serde_json::from_str(&hook_settings(&p, "mina")).unwrap();
        let base = "/usr/local/bin/hakoniwa hook --agent mina --run \
                    --events /p/.hakoniwa/events.jsonl --decisions '/p/my decisions.jsonl'";
        assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], base);
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], base);
        assert_eq!(
            v["hooks"]["PermissionRequest"][0]["hooks"][0],
            json!({
                "type": "command",
                "command": format!("{base} --gate"),
                "timeout": crate::connect::GATE_HOOK_TIMEOUT_SECS,
            })
        );
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn claude_runs_headless_with_stream_json() {
        let mut s = spec("mina", "/tdd #2");
        assert_eq!(
            claude_args(&s, None, "{}"),
            [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--settings",
                "{}",
                "/tdd #2"
            ]
        );
        s.model = Some("opus".into());
        s.effort = Some("high".into());
        s.prompt = "-x looks like a flag".into();
        let args = claude_args(&s, Some("sess-1"), "{}");
        assert_eq!(
            args[6..],
            [
                "--model",
                "opus",
                "--effort",
                "high",
                "--resume",
                "sess-1",
                "--",
                "-x looks like a flag"
            ]
        );
    }

    #[test]
    fn a_permission_mode_becomes_each_harnesss_own_flag() {
        let mut s = spec("mina", "hi");
        s.model = Some("m".into());
        let args = |s: &RunSpec| {
            [
                claude_args(s, Some("sess"), "{}"),
                gemini_args(s, Some("sess")),
                agy_args(s, Some("sess")),
            ]
        };
        let without = args(&s);
        let flags = without.iter().flatten().filter(|a| a.ends_with("mode"));
        assert_eq!(flags.count(), 0, "{without:?}");
        for (mode, flags) in [
            (
                PermissionMode::AcceptEdits,
                [
                    ["--permission-mode", "acceptEdits"],
                    ["--approval-mode", "auto_edit"],
                    ["--mode", "accept-edits"],
                ],
            ),
            (
                PermissionMode::Auto,
                [
                    ["--permission-mode", "auto"],
                    ["--approval-mode", "auto_edit"],
                    ["--mode", "auto"],
                ],
            ),
        ] {
            s.permission_mode = mode;
            for ((with, without), flag) in args(&s).iter().zip(&without).zip(flags) {
                let at = with.iter().position(|a| a == flag[0]).expect(flag[0]);
                assert_eq!(with[at..at + 2], flag);
                let mut rest = with.clone();
                rest.drain(at..at + 2);
                assert_eq!(rest, *without, "nothing else changes, `--sandbox` included");
            }
        }
    }

    #[test]
    fn a_run_takes_the_agents_permission_mode_over_the_studios() {
        let cfg = StudioConfig::parse_toml(
            "[studio]\npermission_mode = \"accept-edits\"\n\
             [[agents]]\nid = \"a\"\nharness = \"claude\"\n\
             [[agents]]\nid = \"b\"\nharness = \"claude\"\npermission_mode = \"default\"\n",
        )
        .unwrap();
        let mode = |id: &str| spec_for(&cfg, id, "p".into(), Resume::New).permission_mode;
        assert_eq!(mode("a"), PermissionMode::AcceptEdits);
        assert_eq!(mode("b"), PermissionMode::Default);
    }

    #[test]
    fn stream_json_gives_the_session_and_the_result() {
        assert_eq!(
            parse_stream_line(
                Harness::Claude,
                r#"{"type":"system","subtype":"init","session_id":"abc","tools":[]}"#
            ),
            Some(StreamItem::Session("abc".into()))
        );
        assert_eq!(
            parse_stream_line(
                Harness::Claude,
                r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"","session_id":"abc","total_cost_usd":1.5}"#
            ),
            Some(StreamItem::Result(RunResult {
                text: None,
                is_error: true,
                subtype: Some("error_max_turns".into()),
                session_id: Some("abc".into()),
                cost_usd: Some(1.5),
            }))
        );
        // Seen from Claude Code 2.1 when `--resume` names a session that doesn't exist.
        let missing = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"0000","total_cost_usd":0,"errors":["No conversation found with session ID: 0000"]}"#;
        match parse_stream_line(Harness::Claude, missing) {
            Some(StreamItem::Result(r)) => {
                assert!(r.is_error);
                assert_eq!(
                    r.text.as_deref(),
                    Some("No conversation found with session ID: 0000")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse_stream_line(Harness::Claude, r#"{"type":"assistant","message":{}}"#),
            None
        );
        assert_eq!(parse_stream_line(Harness::Claude, "not json"), None);
    }

    #[test]
    fn gemini_runs_headless_with_stream_json() {
        let mut s = spec("ren", "-v is broken");
        s.harness = Some(Harness::Gemini);
        assert_eq!(
            gemini_args(&s, None),
            ["--output-format", "stream-json", "--prompt=-v is broken"]
        );
        s.model = Some("gemini-2.5-pro".into());
        assert_eq!(
            gemini_args(&s, Some("1234-abcd")),
            [
                "--output-format",
                "stream-json",
                "--model",
                "gemini-2.5-pro",
                "--resume",
                "1234-abcd",
                "--prompt=-v is broken"
            ]
        );
    }

    #[test]
    fn gemini_stream_json_gives_the_session_the_answer_and_the_tools() {
        let g = |l: &str| parse_stream_line(Harness::Gemini, l);
        assert_eq!(
            g(r#"{"type":"init","timestamp":"t","session_id":"s-1","model":"m"}"#),
            Some(StreamItem::Session("s-1".into()))
        );
        assert_eq!(
            g(r#"{"type":"message","role":"assistant","content":"Hi","delta":true}"#),
            Some(StreamItem::Text("Hi".into()))
        );
        assert_eq!(
            g(r#"{"type":"message","role":"user","content":"Hi"}"#),
            None
        );
        assert_eq!(
            g(
                r#"{"type":"tool_use","tool_name":"run_shell_command","tool_id":"1","parameters":{"command":"ls"}}"#
            ),
            Some(StreamItem::Tool {
                name: "run_shell_command".into(),
                input: json!({ "command": "ls" }),
            })
        );
        assert_eq!(
            g(r#"{"type":"result","status":"success","stats":{}}"#),
            Some(StreamItem::Result(RunResult::default()))
        );
        assert_eq!(
            g(r#"{"type":"result","status":"error","error":{"type":"X","message":"quota"}}"#),
            Some(StreamItem::Result(RunResult {
                text: Some("quota".into()),
                is_error: true,
                ..RunResult::default()
            }))
        );
        // Claude's lines mean nothing to the Gemini reader.
        assert_eq!(
            g(r#"{"type":"system","subtype":"init","session_id":"abc"}"#),
            None
        );
    }

    #[test]
    fn agy_runs_headless_with_stream_json() {
        let mut s = spec("ren", "-v is broken");
        s.harness = Some(Harness::Antigravity);
        assert_eq!(
            agy_args(&s, None),
            ["--output-format", "stream-json", "--print=-v is broken"]
        );
        s.model = Some("Gemini 4 Neon".into());
        assert_eq!(
            agy_args(&s, Some("1234-abcd")),
            [
                "--output-format",
                "stream-json",
                "--model",
                "Gemini 4 Neon",
                "--conversation",
                "1234-abcd",
                "--print=-v is broken"
            ]
        );
    }

    #[test]
    fn agy_stream_json_gives_the_session_the_answer_and_the_tools() {
        let g = |l: &str| parse_stream_line(Harness::Antigravity, l);
        assert_eq!(
            g(r#"{"event":"init","conversation_id":"c-1","init":{"cwd":"/w"}}"#),
            Some(StreamItem::Session("c-1".into()))
        );
        assert_eq!(
            g(
                r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"PONG"}}"#
            ),
            Some(StreamItem::Text("PONG".into()))
        );
        assert_eq!(
            g(
                r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#
            ),
            None
        );
        let tool = |state: &str| {
            format!(
                r#"{{"event":"step_update","step_update":{{"state":"{state}","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"ls"}}}}}}}}"#
            )
        };
        assert_eq!(
            g(&tool("ACTIVE")),
            Some(StreamItem::Tool {
                name: "run_command".into(),
                input: json!({ "CommandLine": "ls" }),
            })
        );
        // The same call again, finished: not a second call.
        assert_eq!(g(&tool("DONE")), None);
        assert_eq!(
            g(
                r#"{"event":"result","result":{"conversation_id":"c-1","status":"SUCCESS","response":"PONG\n"}}"#
            ),
            Some(StreamItem::Result(RunResult {
                text: Some("PONG".into()),
                session_id: Some("c-1".into()),
                ..RunResult::default()
            }))
        );
        // A bad --model fails before there is a conversation.
        assert_eq!(
            g(
                r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model"}}"#
            ),
            Some(StreamItem::Result(RunResult {
                text: Some("invalid model".into()),
                is_error: true,
                ..RunResult::default()
            }))
        );
        // Gemini's and Claude's lines mean nothing to the Antigravity reader.
        assert_eq!(g(r#"{"type":"init","session_id":"s"}"#), None);
        assert_eq!(
            g(r#"{"type":"system","subtype":"init","session_id":"abc"}"#),
            None
        );
    }

    #[test]
    fn an_agy_run_animates_its_agent_and_records_the_answer() {
        let dir = temp_dir("agy");
        let mut d = Dispatcher::new(paths(&dir), true);
        let mut s = spec("ren", "run the tests");
        s.harness = Some(Harness::Antigravity);
        d.submit(s.clone());
        let rec = finished(&settle(&mut d, 1))[0].clone();
        assert!(rec.ok, "{rec:?}");
        assert_eq!(rec.result.as_deref(), Some("All green."));
        let session = rec.session_id.clone().unwrap();
        assert!(session.starts_with("agy-"), "{session}");
        let call = &calls(&dir)[0];
        assert!(call[0].starts_with("agent=ren run=ren-"), "{call:?}");
        assert_eq!(
            call[1..],
            [
                "arg=--output-format",
                "arg=stream-json",
                "arg=--print=run the tests"
            ]
        );

        // The office saw the prompt, the command and the end of the turn, from the stream.
        let seen: Vec<(String, String, String)> =
            fs::read_to_string(dir.join(".hakoniwa/events.jsonl"))
                .unwrap()
                .lines()
                .map(|l| {
                    let e: Value = serde_json::from_str(l).unwrap();
                    let f = |k: &str| e[k].as_str().unwrap().to_string();
                    (f("agent"), f("station"), f("log"))
                })
                .collect();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0].1, "Whiteboard");
        assert_eq!(seen[0].2, "Reading a new prompt");
        assert_eq!(seen[1].1, "ServerRack");
        assert!(seen[1].2.contains("cargo test"), "{seen:?}");
        assert_eq!(seen[2].1, "Lounge");
        assert_eq!(seen[2].2, "Turn complete");

        // The next prompt continues the conversation, and a failed one keeps agy's error.
        s.prompt = "and fail now".into();
        s.resume = Resume::Last;
        d.submit(s);
        let rec = finished(&settle(&mut d, 1))[0].clone();
        assert!(!rec.ok);
        assert_eq!(rec.exit_code, Some(1));
        assert_eq!(rec.result.as_deref(), Some("quota exhausted"));
        assert_eq!(rec.error.as_deref(), Some("error: quota exhausted"));
        let call = &calls(&dir)[1];
        assert_eq!(
            call[3..5],
            ["arg=--conversation".to_string(), format!("arg={session}")]
        );
        let log = fs::read_to_string(dir.join(".hakoniwa/events.jsonl")).unwrap();
        assert!(log.lines().last().unwrap().contains("Turn failed"), "{log}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_gemini_run_animates_its_agent_and_records_the_answer() {
        let dir = temp_dir("gemini");
        let mut d = Dispatcher::new(paths(&dir), true);
        let mut s = spec("ren", "review the parser");
        s.harness = Some(Harness::Gemini);
        d.submit(s.clone());
        let rec = finished(&settle(&mut d, 1))[0].clone();
        assert!(rec.ok, "{rec:?}");
        // The answer is what came after the last tool call.
        assert_eq!(rec.result.as_deref(), Some("All done."));
        let session = rec.session_id.clone().unwrap();
        assert!(session.starts_with("gem-"), "{session}");
        let call = &calls(&dir)[0];
        assert!(call[0].starts_with("agent=ren run=ren-"), "{call:?}");
        assert_eq!(
            call[1..],
            [
                "arg=--output-format",
                "arg=stream-json",
                "arg=--prompt=review the parser"
            ]
        );

        // The office saw the prompt, the read and the end of the turn, from the stream.
        let events: Vec<Value> = fs::read_to_string(dir.join(".hakoniwa/events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let seen: Vec<(&str, &str, &str)> = events
            .iter()
            .map(|e| {
                (
                    e["agent"].as_str().unwrap(),
                    e["station"].as_str().unwrap(),
                    e["log"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0], ("ren", "Whiteboard", "Reading a new prompt"));
        assert_eq!(seen[1].1, "Whiteboard");
        assert!(seen[1].2.contains("main.rs"), "{seen:?}");
        assert_eq!(seen[2], ("ren", "Lounge", "Turn complete"));

        // The next prompt can resume Gemini's session.
        s.prompt = "and fail now".into();
        s.resume = Resume::Last;
        d.submit(s);
        let rec = finished(&settle(&mut d, 1))[0].clone();
        assert!(!rec.ok);
        assert_eq!(rec.exit_code, Some(53));
        assert_eq!(rec.result.as_deref(), Some("turn limit reached"));
        let call = &calls(&dir)[1];
        assert_eq!(
            call[3..5],
            ["arg=--resume".to_string(), format!("arg={session}")]
        );
        let log = fs::read_to_string(dir.join(".hakoniwa/events.jsonl")).unwrap();
        assert!(log.lines().last().unwrap().contains("Turn failed"), "{log}");
    }

    #[test]
    fn a_run_starts_the_harness_and_records_its_result() {
        let dir = temp_dir("basic");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "write the parser"));
        assert_eq!(d.status("mina"), (true, 0));
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Started { agent, resumed: None, .. } if agent == "mina")
        );

        let rec = finished(&updates)[0].clone();
        assert!(rec.ok, "{rec:?}");
        assert_eq!(rec.exit_code, Some(0));
        assert_eq!(rec.result.as_deref(), Some("Did: write the parser"));
        assert_eq!(rec.cost_usd, Some(0.25));
        let session = rec.session_id.clone().unwrap();
        assert!(session.starts_with("sess-"));
        assert_eq!(d.status("mina"), (false, 0));

        let call = &calls(&dir)[0];
        let run_id = rec.run_id.clone().unwrap();
        assert!(
            run_id.starts_with("mina-") && run_id.ends_with("-1"),
            "{run_id}"
        );
        assert!(
            // `pwd` resolves symlinks (macOS temp folders live under /private/var).
            call[0].starts_with(&format!(
                "agent=mina run={run_id} cwd={}",
                dir.canonicalize().unwrap().display()
            )),
            "{call:?}"
        );
        assert_eq!(
            call[1..6],
            [
                "arg=-p",
                "arg=--output-format",
                "arg=stream-json",
                "arg=--verbose",
                "arg=--settings"
            ]
        );
        assert!(call[6].contains("hook --agent mina --run"));
        assert_eq!(call.last().unwrap(), "arg=write the parser");

        // The record is kept, so a new Hakoniwa (or `hakoniwa run`) can resume the session.
        let kept: RunRecord = serde_json::from_str(
            fs::read_to_string(dir.join(".hakoniwa/runs.jsonl"))
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(kept, rec);
        drop(d);
        let mut d = Dispatcher::new(paths(&dir), true);
        let mut again = spec("mina", "now the tests");
        again.resume = Resume::Last;
        d.submit(again);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Started { resumed: Some(s), .. } if *s == session)
        );
        assert!(
            calls(&dir)[1]
                .windows(2)
                .any(|w| w == ["arg=--resume", &format!("arg={session}")])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_busy_agent_queues_prompts_and_the_next_can_resume_the_last() {
        let dir = temp_dir("queue");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "brief first"));
        let mut second = spec("mina", "second");
        second.resume = Resume::Last;
        d.submit(second);
        d.submit(spec("ren", "brief other agent"));
        assert_eq!(d.status("mina"), (true, 1));
        assert_eq!(d.status("ren"), (true, 0));

        let updates = settle(&mut d, 3);
        assert!(updates.contains(&RunUpdate::Queued {
            agent: "mina".into(),
            waiting: 1
        }));
        let recs = finished(&updates);
        let mina: Vec<_> = recs.iter().filter(|r| r.agent == "mina").collect();
        assert_eq!(mina[0].prompt, "brief first");
        assert_eq!(mina[1].prompt, "second");
        // The queued prompt resumed the session the first one left.
        let first_session = mina[0].session_id.clone().unwrap();
        let second_call = calls(&dir)
            .into_iter()
            .find(|c| c.last().unwrap() == "arg=second")
            .unwrap();
        assert!(
            second_call
                .windows(2)
                .any(|w| w == ["arg=--resume", &format!("arg={first_session}")])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The times of each run in `runs.jsonl`, in the order they ended.
    fn run_times(dir: &Path) -> Vec<RunTimes> {
        let log = fs::read_to_string(dir.join(".hakoniwa/runs.jsonl")).unwrap();
        let times = |line: &str| {
            let rec: Value = serde_json::from_str(line).unwrap();
            let field = |name: &str| {
                let ms = rec[name].as_u64();
                ms.unwrap_or_else(|| panic!("no {name}: {line}"))
            };
            RunTimes {
                started_at: field("started_at_ms"),
                took: field("duration_ms"),
                queued: field("queued_ms"),
            }
        };
        log.lines().map(times).collect()
    }

    /// The times of one line in `runs.jsonl`, in milliseconds.
    struct RunTimes {
        started_at: u64,
        took: u64,
        queued: u64,
    }

    fn millis_since(t: Instant) -> u64 {
        t.elapsed().as_millis().try_into().unwrap()
    }

    #[test]
    fn a_finished_run_is_recorded_with_its_times() {
        let dir = temp_dir("times");
        let mut d = Dispatcher::new(paths(&dir), true);
        let (before, clock) = (crate::gate::unix_secs() * 1000, Instant::now());
        d.submit(spec("mina", "brief one"));
        settle(&mut d, 1);
        let total = millis_since(clock);
        let run = &run_times(&dir)[0];
        // `before` is cut to the second.
        assert!((before..=before + 1000 + total).contains(&run.started_at));
        assert!(run.took >= 300, "it sleeps 0.3 s: {}", run.took);
        assert!(run.queued < 1000, "it started at once: {}", run.queued);
        assert!(run.queued + run.took <= total, "neither covers the other");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_run_is_recorded_with_its_times() {
        let dir = temp_dir("times-failed");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "brief fail"));
        let updates = settle(&mut d, 1);
        assert!(!finished(&updates)[0].ok);
        assert!(run_times(&dir)[0].took >= 300);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_recorded_before_runs_had_times_still_resumes() {
        let dir = temp_dir("times-older");
        let older = r#"{"v":1,"agent":"mina","prompt":"p","ok":true,"session_id":"sess-old"}"#;
        fs::create_dir_all(dir.join(".hakoniwa")).unwrap();
        fs::write(dir.join(".hakoniwa/runs.jsonl"), format!("{older}\n")).unwrap();
        let rec: RunRecord = serde_json::from_str(older).unwrap();
        assert_eq!(serde_json::to_string(&rec).unwrap(), older, "no nulls");

        let mut d = Dispatcher::new(paths(&dir), true);
        let mut again = spec("mina", "go on");
        again.resume = Resume::Last;
        d.submit(again);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Started { resumed: Some(s), .. } if s == "sess-old"),
            "{updates:?}"
        );
        assert_eq!(finished(&updates)[0].v, 1, "still the same version");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_behind_its_agents_run_queues_until_that_ends() {
        let dir = temp_dir("times-queue");
        let mut d = Dispatcher::new(paths(&dir), true);
        let clock = Instant::now();
        d.submit(spec("mina", "brief first"));
        d.submit(spec("mina", "second"));
        settle(&mut d, 2);
        let total = millis_since(clock);
        let second = &run_times(&dir)[1];
        assert!(second.queued >= 250, "{}", second.queued);
        assert!(second.queued + second.took <= total, "queued isn't in took");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_behind_the_cap_queues_for_that_too() {
        let dir = temp_dir("times-cap");
        let mut d = Dispatcher::new(paths(&dir), true).with_cap(RunCap::new(1));
        let clock = Instant::now();
        d.submit(spec("mina", "brief first"));
        d.submit(spec("ren", "brief second"));
        // Waits for Mina's first run, then for Ren's to give back the one place.
        d.submit(spec("mina", "third"));
        settle(&mut d, 3);
        let total = millis_since(clock);
        let runs = run_times(&dir);
        assert!(runs[1].queued >= 250, "{}", runs[1].queued);
        assert!(runs[2].queued >= 550, "both waits: {}", runs[2].queued);
        for run in &runs {
            assert!(run.queued + run.took <= total, "queued isn't in took");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cap_holds_runs_past_it_in_order_and_counts_what_else_holds_it() {
        let dir = temp_dir("cap");
        let cap = RunCap::new(1);
        let mut d = Dispatcher::new(paths(&dir), true).with_cap(cap.clone());
        d.submit(spec("mina", "one"));
        d.submit(spec("ren", "two"));
        d.submit(spec("kai", "three"));
        assert_eq!(cap.used(), 1);
        assert_eq!(d.status("ren"), (false, 1), "waiting for a place");
        let updates = settle(&mut d, 3);
        for (agent, ahead) in [("ren", 0), ("kai", 1)] {
            assert!(
                updates.contains(&RunUpdate::Capped {
                    agent: agent.into(),
                    ahead,
                    limit: 1
                }),
                "{updates:?}"
            );
        }
        let order: Vec<&str> = finished(&updates)
            .iter()
            .map(|r| r.prompt.as_str())
            .collect();
        assert_eq!(order, ["one", "two", "three"], "first come, first served");
        assert_eq!(cap.used(), 0, "every place given back");

        // A place held outside the dispatcher (a setup command) holds runs back too.
        let place = cap.take();
        let mut first = spec("mina", "four");
        first.tag = Some("t4".into());
        d.submit(first);
        d.submit(spec("mina", "five"));
        assert_eq!(d.status("mina"), (false, 2));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !d.poll()
                .iter()
                .any(|u| matches!(u, RunUpdate::Started { .. }))
        );
        // Its waiting run cancelled by tag, the agent's next takes its turn.
        assert!(d.cancel_tag("t4"));
        assert_eq!(d.status("mina"), (false, 1));
        drop(place);
        let updates = settle(&mut d, 1);
        assert_eq!(finished(&updates)[0].prompt, "five");
        assert_eq!(cap.used(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_gives_back_the_places_of_the_runs_it_stops() {
        let dir = temp_dir("cap-shutdown");
        let cap = RunCap::new(2);
        let mut d = Dispatcher::new(paths(&dir), true).with_cap(cap.clone());
        d.submit(spec("mina", "slow one"));
        d.submit(spec("ren", "slow two"));
        assert_eq!(cap.used(), 2);
        d.shutdown();
        assert_eq!(
            cap.used(),
            0,
            "a worktree job waiting for a place can go on"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_with_a_folder_runs_there_with_its_env_and_makes_no_worktree() {
        // The project isn't a git repository, so making the agent's worktree would fail.
        let dir = temp_dir("folder");
        let ticket = dir.join("ticket-7");
        fs::create_dir_all(&ticket).unwrap();
        let mut d = Dispatcher::new(paths(&dir), true);
        let mut s = spec("mina", "hi");
        s.worktree = Some(PathBuf::from("wt-mina"));
        s.folder = Some(PathBuf::from("ticket-7"));
        s.env = vec![("HAKONIWA_TICKET".into(), "7".into())];
        d.submit(s);
        let updates = settle(&mut d, 1);
        assert!(finished(&updates)[0].ok, "{updates:?}");
        let call = &calls(&dir)[0];
        assert!(
            call[0].ends_with(&format!("cwd={}", ticket.canonicalize().unwrap().display())),
            "{call:?}"
        );
        assert_eq!(call[1], "ticket=7", "{call:?}");
        assert!(!dir.join("wt-mina").exists(), "no worktree was made");

        // A folder that isn't there fails the run; it is never made.
        let mut s = spec("mina", "hi");
        s.folder = Some(dir.join("gone"));
        d.submit(s);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[..], [RunUpdate::Failed { error, .. }] if error.contains("no such folder")),
            "{updates:?}"
        );
        assert!(!dir.join("gone").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_by_tag_stops_only_that_run() {
        let dir = temp_dir("cancel-tag");
        let mut d = Dispatcher::new(paths(&dir), true);
        let tagged = |prompt: &str, tag: &str| RunSpec {
            tag: Some(tag.into()),
            ..spec("mina", prompt)
        };
        d.submit(tagged("slow job", "a"));
        d.submit(tagged("queued b", "b"));
        d.submit(tagged("queued c", "c"));
        assert!(d.cancel_tag("b"), "a queued run is dropped");
        assert_eq!(d.status("mina"), (true, 1));
        assert!(!d.cancel_tag("b"));
        assert!(!d.cancel_tag("nope"));
        std::thread::sleep(Duration::from_millis(300));
        assert!(d.cancel_tag("a"), "the running one is stopped");
        let updates = settle(&mut d, 2);
        let recs = finished(&updates);
        assert!(
            recs[0].cancelled && recs[0].tag.as_deref() == Some("a"),
            "{recs:?}"
        );
        assert!(
            recs[1].ok && recs[1].tag.as_deref() == Some("c"),
            "{recs:?}"
        );
        let prompts: Vec<String> = calls(&dir)
            .iter()
            .map(|c| c.last().unwrap().clone())
            .collect();
        assert_eq!(prompts, ["arg=slow job", "arg=queued c"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_stops_the_run_and_what_it_started_and_drops_the_queue() {
        let dir = temp_dir("cancel");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "slow job"));
        d.submit(spec("mina", "never runs"));
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        assert!(d.cancel("mina"));
        let updates = settle(&mut d, 1);
        // The `sleep 30` child held stdout; only stopping the whole group ends the run this fast.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        let rec = finished(&updates)[0];
        assert!(rec.cancelled && !rec.ok, "{rec:?}");
        assert!(
            rec.session_id.is_some(),
            "a cancelled run can still be resumed"
        );
        assert_eq!(d.status("mina"), (false, 0));
        assert!(!d.cancel("mina"), "nothing left to cancel");
        assert_eq!(calls(&dir).len(), 1, "the queued prompt was dropped");
        assert!(run_times(&dir)[0].took >= 300, "it went for that long");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_stops_running_agents() {
        let dir = temp_dir("shutdown");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "slow job"));
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        drop(d);
        assert!(started.elapsed() < Duration::from_secs(2));
        let log = fs::read_to_string(dir.join(".hakoniwa/runs.jsonl")).unwrap();
        let rec: RunRecord = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert!(rec.cancelled);
        assert!(run_times(&dir)[0].took >= 300, "it went for that long");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_says_why_even_when_stderr_comes_after_the_end() {
        let dir = temp_dir("late-stderr");
        let mut paths = paths(&dir);
        // The run is over once its stdout closes; what it left behind explains the failure.
        let script = "#!/bin/sh\n(sleep 0.2; echo 'no credit' >&2) >/dev/null &\nexit 7\n";
        paths.claude_bin = fake_bin(&dir, "late-claude", script);
        let mut d = Dispatcher::new(paths, true);
        d.submit(spec("mina", "check it"));
        let updates = settle(&mut d, 1);
        let rec = finished(&updates)[0];
        assert_eq!(rec.exit_code, Some(7));
        assert_eq!(rec.error.as_deref(), Some("no credit"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// What `claude` prints last in each case, and how it then ends. The lines are as Claude Code
    /// 2.1.358 writes them: a usage limit has `is_error`, but still the subtype `success`.
    #[test]
    fn the_record_tells_a_bad_exit_after_a_reply_from_a_failure() {
        let done = r#"{"type":"result","subtype":"success","is_error":false,"result":"All done."}"#;
        let limit = r#"{"type":"result","subtype":"success","is_error":true,"result":"You've hit your 5-hour limit"}"#;
        let silent = r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#;
        let turns = r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#;
        let said = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Half."}]}}"#;
        let success = Some("success");
        let cases = [
            ("done", done, "exit 0", true, Some(false), success, None),
            ("exit", done, "exit 1", false, Some(false), success, Some(1)),
            ("limit", limit, "exit 1", false, Some(true), success, None),
            (
                "silent",
                silent,
                "exit 1",
                false,
                Some(false),
                success,
                None,
            ),
            (
                "turns",
                turns,
                "exit 1",
                false,
                Some(true),
                Some("error_max_turns"),
                None,
            ),
            ("cut-off", said, "exit 1", false, None, None, None),
            (
                "killed",
                done,
                "kill -9 $$",
                false,
                Some(false),
                success,
                None,
            ),
        ];
        for (name, line, end, ok, is_error, subtype, asks) in cases {
            let dir = temp_dir(&format!("ending-{name}"));
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\ncat <<'END'\n{line}\nEND\n{end}\n"
            );
            let mut paths = paths(&dir);
            paths.claude_bin = fake_bin(&dir, "ending-claude", &script);
            let mut d = Dispatcher::new(paths, true);
            d.submit(spec("mina", "do it"));
            settle(&mut d, 1);
            let log = fs::read_to_string(dir.join(".hakoniwa/runs.jsonl")).unwrap();
            let rec: RunRecord = serde_json::from_str(log.trim()).unwrap();
            assert_eq!(rec.ok, ok, "{name}");
            assert_eq!(rec.is_error, is_error, "{name}");
            assert_eq!(rec.subtype.as_deref(), subtype, "{name}");
            let code = rec.exited_after_reply().map(|e| e.code);
            assert_eq!(code, asks, "{name}: {rec:?}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Every combination of what the rule reads: you are asked about exactly the runs where
    /// nothing but the exit code is wrong.
    #[test]
    fn only_an_exit_code_alone_makes_a_run_one_that_exited_after_its_reply() {
        let older = r#"{"v":1,"agent":"mina","prompt":"p","ok":false}"#;
        let base: RunRecord = serde_json::from_str(older).unwrap();
        let mut asked = Vec::new();
        for cancelled in [false, true] {
            for exit_code in [None, Some(0), Some(1), Some(143)] {
                for is_error in [None, Some(false), Some(true)] {
                    for result in [None, Some(""), Some(" \n"), Some("Done.")] {
                        let rec = RunRecord {
                            cancelled,
                            exit_code,
                            is_error,
                            result: result.map(String::from),
                            ..base.clone()
                        };
                        if let Some(e) = rec.exited_after_reply() {
                            asked.push((cancelled, is_error, e.code, e.reply));
                        }
                    }
                }
            }
        }
        let only = |code| (false, Some(false), code, "Done.".to_string());
        assert_eq!(asked, [only(1), only(143)]);
    }

    #[test]
    fn failures_say_why() {
        let dir = temp_dir("fail");
        let mut d = Dispatcher::new(paths(&dir), true);
        d.submit(spec("mina", "fail please"));
        let mut none = spec("visitor", "hi");
        none.harness = None;
        d.submit(none);
        let mut resume = spec("sora", "hi");
        resume.resume = Resume::Last;
        d.submit(resume);
        let updates = settle(&mut d, 3);

        let rec = finished(&updates)[0];
        assert!(!rec.ok);
        assert_eq!(rec.exit_code, Some(3));
        assert_eq!(rec.error.as_deref(), Some("boom: no credit"));
        let errors: Vec<&str> = updates
            .iter()
            .filter_map(|u| match u {
                RunUpdate::Failed { error, .. } => Some(error.as_str()),
                _ => None,
            })
            .collect();
        assert!(errors[0].contains("has no harness"), "{errors:?}");
        assert!(errors[1].contains("no earlier session"), "{errors:?}");

        let mut missing = paths(&dir);
        missing.claude_bin = dir.join("no-such-claude");
        let mut d = Dispatcher::new(missing, true);
        d.submit(spec("mina", "hi"));
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Failed { error, .. } if error.contains("couldn't find"))
        );
        let mut missing = paths(&dir);
        missing.gemini_bin = dir.join("no-such-gemini");
        let mut d = Dispatcher::new(missing, true);
        let mut s = spec("ren", "hi");
        s.harness = Some(Harness::Gemini);
        d.submit(s);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Failed { error, .. }
                if error.contains("install Gemini CLI, or set HAKONIWA_GEMINI_BIN")),
            "{updates:?}"
        );
        let mut missing = paths(&dir);
        missing.agy_bin = dir.join("no-such-agy");
        let mut d = Dispatcher::new(missing, true);
        let mut s = spec("ren", "hi");
        s.harness = Some(Harness::Antigravity);
        d.submit(s);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Failed { error, .. }
                if error.contains("install the Antigravity CLI, or set HAKONIWA_AGY_BIN")),
            "{updates:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agents_skills_are_in_its_worktree_before_its_harness_starts() {
        let dir = temp_dir("run-skills");
        let repo = dir.join("repo");
        let home = dir.join("home");
        fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| git(&repo, args).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let skill = |folder: PathBuf, name: &str| {
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n---\n"),
            )
            .unwrap();
        };
        // A project skill (untracked, so a worktree doesn't have it) and a plugin skill.
        skill(repo.join(".claude/skills/tdd"), "tdd");
        let plugin = home.join(".claude/plugins/cache/m/pocock/1");
        fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"pocock"}"#,
        )
        .unwrap();
        skill(plugin.join("skills/grill"), "grill");

        // The harness writes down which skills were there when it started.
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
{ ls .claude/skills .agents/skills 2>/dev/null; git status --porcelain; } > "$(dirname "$0")/seen-$HAKONIWA_AGENT_ID.txt"
echo '{"type":"system","subtype":"init","session_id":"s1"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1"}'
"#;
        let bin = fake_bin(&dir, "seeing-harness", script);
        let mut paths = paths(&repo);
        paths.claude_bin = bin.clone();
        paths.agy_bin = bin;
        paths.home = Some(home);
        let mut d = Dispatcher::new(paths, true);

        let mut s = spec("mina", "go");
        s.worktree = Some(PathBuf::from("../wt-mina"));
        s.skills = vec!["tdd".into(), "pocock:grill".into()];
        d.submit(s.clone());
        let updates = settle(&mut d, 1);
        assert!(finished(&updates)[0].ok, "{updates:?}");
        let notes = match &updates[0] {
            RunUpdate::Started { notes, .. } => notes.clone(),
            u => panic!("{u:?}"),
        };
        assert_eq!(notes, ["installed skills: tdd"]);
        let seen = fs::read_to_string(dir.join("seen-mina.txt")).unwrap();
        assert_eq!(
            seen, ".claude/skills:\ntdd\n",
            "in place, and not an untracked change"
        );
        let exclude = git(
            &dir.join("wt-mina"),
            &["rev-parse", "--git-path", "info/exclude"],
        )
        .unwrap();
        let exclude = dir.join("wt-mina").join(exclude);
        assert!(
            fs::read_to_string(&exclude)
                .unwrap()
                .contains("/.claude/skills/tdd/\n")
        );

        // The next run has nothing new to install, and says nothing.
        d.submit(s.clone());
        let updates = settle(&mut d, 1);
        assert!(matches!(&updates[0], RunUpdate::Started { notes, .. } if notes.is_empty()));
        let lines = fs::read_to_string(&exclude).unwrap();
        assert_eq!(lines.matches("/.claude/skills/tdd/").count(), 1, "{lines}");

        // An Antigravity agent gets the plugin's skill where agy reads it.
        let mut ren = spec("ren", "go");
        ren.harness = Some(Harness::Antigravity);
        ren.worktree = Some(PathBuf::from("../wt-ren"));
        ren.skills = vec!["grill".into()];
        d.submit(ren);
        settle(&mut d, 1);
        let seen = fs::read_to_string(dir.join("seen-ren.txt")).unwrap();
        assert_eq!(seen, ".agents/skills:\ngrill\n");

        // A folder of its own by a skill's name is kept, and the log says so once.
        let own = dir.join("wt-ren/.agents/skills/tdd");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join("SKILL.md"), "mine").unwrap();
        let mut ren = spec("ren", "go");
        ren.harness = Some(Harness::Antigravity);
        ren.worktree = Some(PathBuf::from("../wt-ren"));
        ren.skills = vec!["grill".into(), "tdd".into()];
        let mut notes = Vec::new();
        for _ in 0..2 {
            d.submit(ren.clone());
            if let RunUpdate::Started { notes: n, .. } = &settle(&mut d, 1)[0] {
                notes.push(n.clone());
            }
        }
        assert_eq!(
            notes,
            [
                vec![
                    "kept .agents/skills/tdd as it is: Hakoniwa didn't install it, so tdd isn't updated"
                        .to_string()
                ],
                vec![]
            ]
        );
        assert_eq!(fs::read_to_string(own.join("SKILL.md")).unwrap(), "mine");

        // A skill Hakoniwa can't find stops the run before the harness starts.
        let mut lost = spec("kai", "go");
        lost.skills = vec!["nope".into()];
        d.submit(lost);
        let updates = settle(&mut d, 1);
        assert!(
            matches!(&updates[0], RunUpdate::Failed { error, .. } if error.contains("skill 'nope' not found")),
            "{updates:?}"
        );
        assert!(!dir.join("seen-kai.txt").exists());
    }

    #[test]
    fn a_missing_worktree_is_created_from_the_current_branch() {
        let dir = temp_dir("worktree");
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| git(&repo, args).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let wt = ensure_worktree(&repo, Path::new("../wt-mina"), "mina").unwrap();
        assert!(wt.join(".git").exists());
        assert_eq!(
            git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "hakoniwa/mina"
        );
        // Existing: used as it is.
        assert_eq!(
            ensure_worktree(&repo, Path::new("../wt-mina"), "mina").unwrap(),
            wt
        );
        // Removed again: re-added on the branch that is already there.
        g(&["worktree", "remove", &wt.to_string_lossy()]);
        let again = ensure_worktree(&repo, Path::new("../wt-mina"), "mina").unwrap();
        assert_eq!(
            git(&again, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "hakoniwa/mina"
        );

        // A run goes to its worktree.
        let mut d = Dispatcher::new(
            RunPaths {
                project: repo.clone(),
                ..paths(&dir)
            },
            true,
        );
        let mut s = spec("mina", "hi");
        s.worktree = Some(PathBuf::from("../wt-mina"));
        d.submit(s);
        settle(&mut d, 1);
        assert!(
            calls(&dir)[0][0].ends_with(&format!("cwd={}", wt.canonicalize().unwrap().display())),
            "{:?}",
            calls(&dir)
        );

        fs::write(dir.join("a-file"), "").unwrap();
        let err = ensure_worktree(&repo, &dir.join("a-file"), "mina").unwrap_err();
        assert!(err.to_string().contains("isn't a folder"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_flags_parse() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_args(&args(&["--agent", "@qa", "fix", "the", "build"])).unwrap(),
            RunOptions {
                agent: "@qa".into(),
                prompt: "fix the build".into(),
                resume: Resume::New,
                config_path: None,
            }
        );
        let o = parse_args(&args(&[
            "-a", "mina", "-r", "last", "-c", "h.toml", "--", "-v", "again",
        ]))
        .unwrap();
        assert_eq!(o.resume, Resume::Last);
        assert_eq!(o.prompt, "-v again");
        assert_eq!(o.config_path, Some(PathBuf::from("h.toml")));
        assert_eq!(
            parse_args(&args(&["-a", "mina", "--resume", "sess-9", "go"]))
                .unwrap()
                .resume,
            Resume::Session("sess-9".into())
        );
        let err = |v: &[&str]| parse_args(&args(v)).unwrap_err().to_string();
        assert!(err(&["fix"]).contains("--agent"));
        assert!(err(&["-a", "mina"]).contains("needs a prompt"));
        assert!(err(&["-a", "mina", "--bogus", "x"]).contains("--bogus"));
    }

    #[test]
    fn each_harness_names_its_tools_failures_and_warnings_in_its_own_way() {
        let tool = |name: &str, input: Value| {
            let name = name.to_string();
            Some(StreamItem::Tool { name, input })
        };
        let failed = |why: Option<&str>| {
            Some(StreamItem::Result(RunResult {
                text: why.map(str::to_string),
                is_error: true,
                ..RunResult::default()
            }))
        };
        let search = json!({ "type": "web_search", "query": "ratatui" });
        let change = json!({ "type": "file_change", "changes": [] });
        let codex = [
            (
                json!({ "type": "item.started", "item": search }),
                tool("web_search", search),
            ),
            (
                json!({ "type": "item.started", "item": change }),
                tool("file_change", change),
            ),
            (
                json!({ "type": "item.started", "item":
                    { "type": "mcp_tool_call", "tool": "lookup", "arguments": { "id": 1 } } }),
                tool("lookup", json!({ "id": 1 })),
            ),
            (
                json!({ "type": "item.started", "item": { "type": "mcp_tool_call" } }),
                tool("mcp_tool_call", Value::Null),
            ),
            (
                json!({ "type": "item.started", "item": { "type": "reasoning" } }),
                None,
            ),
            (
                json!({ "type": "turn.failed", "error": { "message": "rate limit" } }),
                failed(Some("rate limit")),
            ),
            (
                json!({ "type": "error", "message": "no login" }),
                failed(Some("no login")),
            ),
            (json!({ "type": "turn.completed", "usage": {} }), None),
        ];
        let opencode = [
            (
                json!({ "type": "tool_use", "part": { "name": "bash", "input": { "command": "ls" } } }),
                tool("bash", json!({ "command": "ls" })),
            ),
            (
                json!({ "type": "error", "error": { "data": { "message": "timeout" } } }),
                failed(Some("timeout")),
            ),
            (
                json!({ "type": "error", "error": { "message": "no key" } }),
                failed(Some("no key")),
            ),
            (json!({ "type": "error" }), failed(None)),
        ];
        for (harness, lines) in [
            (Harness::Codex, &codex[..]),
            (Harness::OpenCode, &opencode[..]),
        ] {
            for (line, item) in lines {
                assert_eq!(
                    &parse_stream_line(harness, &line.to_string()),
                    item,
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn a_result_line_says_what_the_run_used() {
        let claude = json!({ "type": "result", "total_cost_usd": 0.5,
            "usage": { "input_tokens": 3, "output_tokens": 2, "cache_read_input_tokens": 1 } });
        let gemini = json!({ "type": "result", "stats": { "total_tokens": 9, "cached": 4 } });
        let used = |harness, line: &Value| parse_result_usage(harness, &line.to_string());
        let stats = |tokens, cost| {
            let cost = Cost::reported(cost);
            Some(UsageDelta { tokens, cost })
        };
        assert_eq!(
            used(Harness::Claude, &claude),
            stats(Tokens::new(3, 1, 2), Some(0.5))
        );
        // Without a split, all of it but the cached part counts as uncached input.
        assert_eq!(
            used(Harness::Gemini, &gemini),
            stats(Tokens::new(5, 4, 0), None)
        );
        for harness in [Harness::Claude, Harness::Gemini, Harness::Codex] {
            assert_eq!(used(harness, &json!({ "type": "result" })), None);
            assert_eq!(used(harness, &json!({ "type": "init", "usage": 1 })), None);
        }
    }

    #[test]
    fn every_harness_counts_a_cached_token_once() {
        let codex = json!({ "type": "turn.completed", "usage": {
            "input_tokens": 1000, "cached_input_tokens": 800, "output_tokens": 50 } });
        let opencode = json!({ "type": "step_finish", "part": { "tokens": {
            "input": 200, "output": 50, "cache": { "read": 800 } } } });
        for (harness, line) in [(Harness::Codex, codex), (Harness::OpenCode, opencode)] {
            let usage = UsageDelta {
                tokens: Tokens::new(200, 800, 50),
                cost: Cost::Unpriced,
            };
            let item = parse_stream_line(harness, &line.to_string());
            assert_eq!(item, Some(StreamItem::Usage(usage)), "{harness:?}");
        }

        let gemini = json!({ "type": "result", "stats": { "total_tokens": 1050,
            "input_tokens": 1000, "cached": 800, "input": 200, "output_tokens": 50 } });
        let usage = parse_result_usage(Harness::Gemini, &gemini.to_string()).unwrap();
        assert_eq!(usage.tokens, Tokens::new(200, 800, 50));
    }

    #[test]
    fn a_free_opencode_step_reports_a_cost_and_codex_never_does() {
        let cost = |harness, line: Value| match parse_stream_line(harness, &line.to_string()) {
            Some(StreamItem::Usage(usage)) => usage.cost,
            other => panic!("expected usage, got {other:?}"),
        };
        let step = |part: Value| json!({ "type": "step_finish", "part": part });
        let free = step(json!({ "cost": 0, "tokens": { "input": 5 } }));
        assert_eq!(cost(Harness::OpenCode, free), Cost::reported(Some(0.0)));
        let silent = step(json!({ "tokens": { "input": 5 } }));
        assert_eq!(cost(Harness::OpenCode, silent), Cost::Unpriced);
        let turn = json!({ "type": "turn.completed", "usage": { "input_tokens": 5 } });
        assert_eq!(cost(Harness::Codex, turn), Cost::Unpriced);
    }

    /// A stand-in for a `codex` whose session goes on: the first turn of a run reports the
    /// whole session so far, and a second turn only itself.
    fn fake_codex_session(dir: &Path) -> PathBuf {
        let script = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
turn() { echo '{"type":"turn.completed","usage":{"input_tokens":'"$1"',"cached_input_tokens":'"$2"',"output_tokens":'"$3"'}}'; }
echo '{"type":"thread.started","thread_id":"th-1"}'
case "$*" in
  *first*) turn 1000 800 50 ;;
  *second*) turn 1500 1100 80; turn 100 40 5 ;;
  *third*) turn 1700 1200 95 ;;
esac
"#;
        fake_bin(dir, "fake-codex-session", script)
    }

    #[test]
    fn a_resumed_codex_run_counts_each_token_once() {
        let dir = temp_dir("codex-session");
        let mut paths = paths(&dir);
        paths.codex_bin = fake_codex_session(&dir);
        let run = |d: &mut Dispatcher, prompt: &str, resume: Resume| -> Vec<Tokens> {
            let mut s = spec("dev", prompt);
            s.harness = Some(Harness::Codex);
            s.resume = resume;
            d.submit(s);
            let updates = settle(d, 1).into_iter();
            let used = updates.filter_map(|u| match u {
                RunUpdate::Usage { usage, .. } => Some(usage.tokens),
                _ => None,
            });
            used.collect()
        };

        let mut d = Dispatcher::new(paths.clone(), true);
        let first = run(&mut d, "first", Resume::New);
        assert_eq!(first, [Tokens::new(200, 800, 50)]);
        let second = run(&mut d, "second", Resume::Last);
        assert_eq!(second, [Tokens::new(200, 300, 30), Tokens::new(60, 40, 5)]);

        // Hakoniwa restarts, and still knows what it counted.
        drop(d);
        let mut d = Dispatcher::new(paths, true);
        let third = run(&mut d, "third", Resume::Last);
        assert_eq!(third, [Tokens::new(40, 60, 10)]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs `prompt` with an agent of `harness`, whose `model` line is as given, in a studio
    /// that has a price for `m`. Returns the cost of each usage it emits, and its line in
    /// `runs.jsonl`.
    fn priced_run(
        d: &mut Dispatcher,
        harness: &str,
        model: &str,
        prompt: &str,
    ) -> (Vec<Cost>, Value) {
        let cfg = StudioConfig::parse_toml(&format!(
            "[[agents]]\nid = \"dev\"\nharness = \"{harness}\"\n{model}\n\
             [pricing.m]\ninput = 1.25\ncached_input = 0.125\noutput = 10\n"
        ))
        .unwrap();
        d.submit(spec_for(&cfg, "dev", prompt.into(), Resume::New));
        let updates = settle(d, 1).into_iter();
        let costs = updates.filter_map(|u| match u {
            RunUpdate::Usage { usage, .. } => Some(usage.cost),
            _ => None,
        });
        let costs = costs.collect();
        let log = fs::read_to_string(&d.paths.runs_log).unwrap();
        (
            costs,
            serde_json::from_str(log.lines().last().unwrap()).unwrap(),
        )
    }

    fn estimated(usd: f64) -> Cost {
        Cost::Estimated(Usd::parse(usd).unwrap())
    }

    #[test]
    fn a_run_whose_harness_reports_no_cost_is_priced_by_its_model() {
        let dir = temp_dir("priced");
        let mut d = Dispatcher::new(paths(&dir), true);
        for (harness, usd) in [("codex", 0.00285), ("gemini", 0.0000125)] {
            let (costs, rec) = priced_run(&mut d, harness, "model = \"m\"", "go");
            assert_eq!(costs, [estimated(usd)], "{harness}");
            assert_eq!(rec["cost_usd"], json!(usd), "{harness}");
            assert_eq!(rec["cost_estimated"], json!(true), "{harness}");
            assert_eq!(rec["v"], json!(1));
        }
        // No price for the model (names match exactly), or no model to look up.
        for model in ["model = \"openai/m\"", "model = \"M\"", ""] {
            let (costs, rec) = priced_run(&mut d, "codex", model, "go");
            assert_eq!(costs, [Cost::Unpriced], "{model}");
            assert_eq!(rec.get("cost_usd"), None, "{model}");
            assert_eq!(rec.get("cost_estimated"), None, "{model}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reported_cost_is_kept_even_when_the_model_has_a_price() {
        let dir = temp_dir("reported");
        let mut d = Dispatcher::new(paths(&dir), true);
        for (harness, usd) in [("opencode", 0.04), ("claude", 0.25)] {
            let (costs, rec) = priced_run(&mut d, harness, "model = \"m\"", "go");
            assert_eq!(costs, [Cost::reported(Some(usd))], "{harness}");
            assert_eq!(rec["cost_usd"], json!(usd), "{harness}");
            assert_eq!(rec.get("cost_estimated"), None, "{harness}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_records_cost_says_whether_it_is_an_estimate() {
        let cost = |fields: &str| {
            let line = format!(r#"{{"v":1,"agent":"a","prompt":"p","ok":true{fields}}}"#);
            let rec: RunRecord = serde_json::from_str(&line).unwrap();
            assert_eq!(
                serde_json::to_string(&rec).unwrap(),
                line,
                "written as read"
            );
            rec.cost()
        };
        // Lines from before `cost_estimated`, then one with it.
        assert_eq!(cost(""), Cost::Unpriced);
        assert_eq!(cost(r#","cost_usd":0.25"#), Cost::reported(Some(0.25)));
        assert_eq!(
            cost(r#","cost_usd":0.25,"cost_estimated":true"#),
            estimated(0.25)
        );
    }

    #[test]
    fn a_resumed_codex_run_is_charged_only_for_its_own_tokens() {
        let dir = temp_dir("priced-session");
        let mut paths = paths(&dir);
        paths.codex_bin = fake_codex_session(&dir);
        let mut d = Dispatcher::new(paths, true);
        let mut run = |prompt| priced_run(&mut d, "codex", "model = \"m\"", prompt);
        assert_eq!(run("first").0, [estimated(0.00085)]);
        // Each turn is priced as it completes: 200 + 300 cached + 30 out, then 60 + 40 + 5.
        let (costs, rec) = run("second");
        assert_eq!(costs, [estimated(0.0005875), estimated(0.00013)]);
        let recorded = rec["cost_usd"].as_f64().unwrap();
        assert!((recorded - 0.0007175).abs() < 1e-12, "{recorded}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_missing_lines_are_added_each_on_its_own_line() {
        let lines = |l: &[&str]| l.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let add = |text: &str, l: &[&str]| missing_lines(text, &lines(l));
        assert_eq!(add("", &["a", "b"]).unwrap(), "a\nb\n");
        assert_eq!(add("# mine", &["a"]).unwrap(), "\na\n");
        assert_eq!(add("a\n", &["a", "b"]).unwrap(), "b\n");
        assert_eq!(add(" a \nb", &["a", "b"]), None);
    }

    #[test]
    fn excluding_keeps_what_the_file_has_in_any_encoding() {
        let dir = temp_dir("exclude");
        git(&dir, &["init", "-q"]).unwrap();
        let file = dir.join(".git/info/exclude");
        let hide = |line: &str| exclude_from_git(&dir, &[line.to_string()]);
        // "# café" in Latin-1, which isn't UTF-8.
        fs::write(&file, b"# caf\xe9\n/mine").unwrap();
        hide("/a").unwrap();
        hide("/a").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"# caf\xe9\n/mine\n/a\n");

        // Without the folder, both are made.
        fs::remove_dir_all(dir.join(".git/info")).unwrap();
        hide("/a").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"/a\n");

        // One that can't be read is an error.
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let error = hide("/a").unwrap_err().to_string();
        assert!(error.contains("failed to read"), "{error}");
        assert!(error.contains("exclude"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_and_opencode_args_and_streams_work() {
        let mut s = spec("dev", "-v check");
        s.harness = Some(Harness::Codex);
        s.model = Some("o3".into());
        assert_eq!(
            codex_args(&s, None),
            ["exec", "--json", "--model", "o3", "--", "-v check"]
        );
        assert_eq!(
            codex_args(&s, Some("th-1")),
            [
                "exec", "resume", "th-1", "--json", "--model", "o3", "--", "-v check"
            ]
        );
        // Codex takes its reasoning effort as a config override, on new and resumed runs.
        s.effort = Some("high".into());
        assert_eq!(
            codex_args(&s, None),
            [
                "exec",
                "--json",
                "--model",
                "o3",
                "-c",
                "model_reasoning_effort=high",
                "--",
                "-v check"
            ]
        );
        assert_eq!(
            codex_args(&s, Some("th-1")),
            [
                "exec",
                "resume",
                "th-1",
                "--json",
                "--model",
                "o3",
                "-c",
                "model_reasoning_effort=high",
                "--",
                "-v check"
            ]
        );
        s.effort = None;

        s.harness = Some(Harness::OpenCode);
        s.model = Some("anthropic/claude-sonnet-4".into());
        assert_eq!(
            opencode_args(&s, Some("ses-9")),
            [
                "run",
                "--format",
                "json",
                "--model",
                "anthropic/claude-sonnet-4",
                "--session",
                "ses-9",
                "--",
                "-v check"
            ]
        );

        let dir = temp_dir("codex-opencode");
        let mut d = Dispatcher::new(paths(&dir), true);

        let mut c = spec("dev", "run tests");
        c.harness = Some(Harness::Codex);
        d.submit(c);
        let updates = settle(&mut d, 1);
        let rec = finished(&updates)[0].clone();
        assert!(rec.ok, "{rec:?}");
        assert_eq!(rec.result.as_deref(), Some("Tests pass."));
        assert!(rec.session_id.as_deref().unwrap().starts_with("th-"));
        assert!(updates.iter().any(|u| matches!(
            u,
            RunUpdate::Usage { usage, .. }
                if usage.tokens == Tokens::new(800, 400, 180)
        )));
        assert!(updates.iter().any(|u| matches!(
            u,
            RunUpdate::Output { line, .. } if line.contains("Tests pass.")
        )));

        // A non-fatal error item is shown, and the run still succeeds; whole messages stay
        // on their own lines, so a reviewer's closing verdict can be read.
        let mut r = spec("dev", "review it");
        r.harness = Some(Harness::Codex);
        d.submit(r);
        let updates = settle(&mut d, 1);
        let rec = finished(&updates)[0].clone();
        assert!(rec.ok, "{rec:?}");
        assert_eq!(
            rec.result.as_deref(),
            Some("Looks fine overall.\nVerdict: block")
        );
        assert_eq!(
            crate::pipeline::verdict(rec.result.as_deref().unwrap()),
            Some(crate::pipeline::Verdict::Block)
        );
        assert!(updates.iter().any(|u| matches!(
            u,
            RunUpdate::Output { line, .. } if line == "⚠ stream disconnected; retrying"
        )));
        let events = fs::read_to_string(dir.join(".hakoniwa/events.jsonl")).unwrap();
        let last_run: Vec<&str> = events
            .lines()
            .rev()
            .take_while(|l| !l.contains("Reading a new prompt"))
            .collect();
        assert!(
            !last_run.iter().any(|l| l.contains("Turn failed")),
            "the warning didn't end the turn: {last_run:?}"
        );

        let mut o = spec("qa", "patch lib");
        o.harness = Some(Harness::OpenCode);
        d.submit(o);
        let updates = settle(&mut d, 1);
        let rec = finished(&updates)[0].clone();
        assert!(rec.ok, "{rec:?}");
        assert_eq!(rec.result.as_deref(), Some("Patched src/lib.rs."));
        assert_eq!(rec.cost_usd, Some(0.04));
        assert!(rec.session_id.as_deref().unwrap().starts_with("ses-"));
        assert!(updates.iter().any(|u| matches!(
            u,
            RunUpdate::Usage { usage, .. }
                if usage.tokens == Tokens::new(800, 100, 200)
        )));
        let _ = fs::remove_dir_all(&dir);
    }
}
