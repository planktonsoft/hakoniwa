//! Versioned JSONL wire protocol (`v = 1`), non-blocking file tailer, and `hakoniwa emit` CLI.
//!
//! External AI agents and shell hooks append JSON lines to `.hakoniwa/events.jsonl` (directly or
//! via `hakoniwa emit ...`), which the TUI tails and folds into studio state.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, StageStatus, Station, StudioConfig};
use crate::flags::{Flag, Table};
use crate::sanitize::{display, visible};

pub const WIRE_VERSION: u32 = 1;

fn default_wire_version() -> u32 {
    WIRE_VERSION
}

/// Versioned wire payload crossing the `.hakoniwa/events.jsonl` boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireEvent {
    #[serde(default = "default_wire_version")]
    pub v: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub station: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolve: Option<bool>,
    /// Ties an `approval` to the decision that answers it (`hakoniwa gate`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// With `request_id`: the requester stopped waiting, so drop that request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdraw: Option<bool>,
    /// With `approval`: the run Hakoniwa started that asks (`HAKONIWA_RUN_ID`). When that
    /// run ends, a request it left behind is dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// With `approval`: the tool name being approved, so `[A]` Always Allow can remember it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// With `approval` for a shell tool: the whole command, so `[A]` Always Allow can
    /// remember that exact command rather than every command the tool runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// With `approval` for an edit: the file is protected or outside the workspace (see
    /// `policy`), or can't be told, so no `[A]` Always Allow rule covers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_or_outside: Option<bool>,
    /// With `approval`: when the asker stops waiting, in seconds since 1970, for the countdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Default for WireEvent {
    fn default() -> Self {
        Self {
            v: WIRE_VERSION,
            agent: None,
            station: None,
            role: None,
            log: None,
            alert: None,
            stage: None,
            status: None,
            approval: None,
            branch: None,
            resolve: None,
            request_id: None,
            withdraw: None,
            run_id: None,
            tool: None,
            command: None,
            protected_or_outside: None,
            expires_at: None,
        }
    }
}

/// Validated domain event ready to fold into `App` state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StudioEvent {
    pub agent: Option<String>,
    pub station: Option<Station>,
    pub role: Option<String>,
    pub log: Option<String>,
    pub alert: Option<bool>,
    pub stage_update: Option<(String, StageStatus)>,
    pub approval: Option<(String, String)>,
    pub resolve: Option<bool>,
    pub request_id: Option<String>,
    /// Drop the queued request `request_id`.
    pub withdraw: bool,
    pub run_id: Option<String>,
    pub tool: Option<String>,
    pub command: Option<String>,
    pub protected_or_outside: bool,
    pub expires: Option<Instant>,
}

/// Versioned human sign-off decision written to `.hakoniwa/decisions.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireDecision {
    pub v: u32,
    pub accepted: bool,
    pub summary: String,
    pub branch: String,
    /// The `request_id` of the approval this answers; absent for requests without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// True when approved with `[A]` Always Allow, or by a rule made with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always: Option<bool>,
    /// That rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<crate::allow::AllowPattern>,
}

impl StudioEvent {
    pub fn from_wire(wire: WireEvent) -> Result<Self, ConfigError> {
        check_wire(&wire)?;
        let station = wire.station.as_deref().map(Station::parse).transpose()?;
        let stage_update = stage_update(wire.stage, wire.status)?;
        let approval = approval(wire.approval, wire.branch)?;
        Ok(Self {
            agent: not_blank(wire.agent).map(|s| visible(&s)),
            station,
            role: not_blank(wire.role).map(|s| display(&s)),
            log: not_blank(wire.log).map(|s| display(&s)),
            alert: wire.alert,
            stage_update,
            approval,
            resolve: wire.resolve,
            request_id: not_blank(wire.request_id),
            withdraw: wire.withdraw.unwrap_or(false),
            run_id: not_blank(wire.run_id),
            tool: not_blank(wire.tool).map(|s| visible(&s)),
            // Kept as sent: Always Allow matches the command the hook will ask about again.
            // It is made visible wherever it is drawn.
            command: not_blank(wire.command),
            protected_or_outside: wire.protected_or_outside.unwrap_or(false),
            expires: wire.expires_at.and_then(instant_of),
        })
    }
}

/// The moment `unix` seconds after 1970, if this clock can tell it. One in the past is now.
fn instant_of(unix: u64) -> Option<Instant> {
    let left = unix.saturating_sub(crate::gate::unix_secs());
    Instant::now().checked_add(Duration::from_secs(left))
}

fn not_blank(text: Option<String>) -> Option<String> {
    text.filter(|s| !s.trim().is_empty())
}

/// What makes an event wrong as a whole, whatever its fields hold.
fn check_wire(wire: &WireEvent) -> Result<(), ConfigError> {
    if wire.v != WIRE_VERSION {
        return Err(ConfigError::new(format!(
            "unsupported event schema version v={} (expected v={WIRE_VERSION})",
            wire.v
        )));
    }
    if wire.withdraw == Some(true) && not_blank(wire.request_id.clone()).is_none() {
        return Err(ConfigError::new(
            "event 'withdraw' needs the 'request_id' to drop",
        ));
    }
    if !has_action(wire) {
        return Err(ConfigError::new(
            "event contains no action (provide station, role, log, alert, stage+status, approval, resolve, or withdraw)",
        ));
    }
    Ok(())
}

fn has_action(wire: &WireEvent) -> bool {
    [
        wire.withdraw == Some(true),
        wire.station.is_some(),
        wire.role.is_some(),
        wire.log.is_some(),
        wire.alert.is_some(),
        // One without the other gets its own error.
        wire.stage.is_some(),
        wire.status.is_some(),
        wire.approval.is_some(),
        wire.resolve.is_some(),
    ]
    .contains(&true)
}

fn stage_update(
    stage: Option<String>,
    status: Option<String>,
) -> Result<Option<(String, StageStatus)>, ConfigError> {
    match (stage, status) {
        (Some(name), Some(st)) => named_stage(&name, &st).map(Some),
        (Some(name), None) => Err(ConfigError::new(format!(
            "event stage '{name}' requires a 'status' (done, active, pending, or failed)"
        ))),
        (None, Some(st)) => Err(ConfigError::new(format!(
            "event status '{st}' requires a 'stage' name"
        ))),
        (None, None) => Ok(None),
    }
}

fn named_stage(name: &str, status: &str) -> Result<(String, StageStatus), ConfigError> {
    if name.trim().is_empty() {
        return Err(ConfigError::new("event 'stage' cannot be empty"));
    }
    Ok((display(name), StageStatus::parse(status)?))
}

/// The summary and branch of an approval request.
fn approval(
    summary: Option<String>,
    branch: Option<String>,
) -> Result<Option<(String, String)>, ConfigError> {
    let Some(summary) = summary else {
        return Ok(None);
    };
    if summary.trim().is_empty() {
        return Err(ConfigError::new("event 'approval' summary cannot be empty"));
    }
    let branch = branch.unwrap_or_else(|| "main".to_string());
    // What a human decides on: hide nothing (see `sanitize`).
    Ok(Some((visible(&summary), visible(&branch))))
}

/// Parses a single JSONL line into a validated `StudioEvent`, ignoring blank or `#` comment lines.
pub fn parse_jsonl_line(line: &str) -> Result<Option<StudioEvent>, ConfigError> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(None);
    }
    let wire: WireEvent = serde_json::from_str(trimmed)
        .map_err(|e| ConfigError::with_cause(format!("invalid event JSON '{trimmed}'"), e))?;
    StudioEvent::from_wire(wire).map(Some)
}

/// Appends one validated `WireEvent` line atomically to `path`, creating parent dirs if needed.
pub fn append_wire_event(path: &Path, wire: &WireEvent) -> Result<(), ConfigError> {
    // Validate before writing so bad CLI invocations fail fast without polluting the log.
    let _ = StudioEvent::from_wire(wire.clone())?;
    append_json_line(path, wire, "event")
}

pub fn append_decision(path: &Path, decision: &WireDecision) -> Result<(), ConfigError> {
    append_json_line(path, decision, "decision")
}

/// Appends `value` as one line; `label` names it in an error.
pub fn append_json_line<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<(), ConfigError> {
    create_parent(path)?;
    let mut line = serde_json::to_string(value)
        .map_err(|e| ConfigError::with_cause(format!("failed to serialize {label}"), e))?;
    line.push('\n');
    let mut file = open_for_append(path)?;
    file.write_all(line.as_bytes()).map_err(|e| {
        ConfigError::with_cause(
            format!("failed to write {label} to '{}'", path.display()),
            e,
        )
    })
}

fn open_for_append(path: &Path) -> Result<File, ConfigError> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| {
            ConfigError::with_cause(format!("failed to open '{}' for append", path.display()), e)
        })
}

fn create_parent(path: &Path) -> Result<(), ConfigError> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    fs::create_dir_all(parent).map_err(|e| {
        ConfigError::with_cause(
            format!("failed to create directory '{}'", parent.display()),
            e,
        )
    })
}

/// Incremental JSONL file reader that yields complete lines appended since startup.
pub struct EventTailer {
    path: PathBuf,
    offset: u64,
    partial: String,
}

impl EventTailer {
    pub fn new(path: PathBuf, replay_existing: bool) -> Self {
        let offset = if replay_existing {
            0
        } else {
            fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        };
        Self {
            path,
            offset,
            partial: String::new(),
        }
    }

    pub fn poll(&mut self) -> Vec<Result<StudioEvent, ConfigError>> {
        let Some(chunk) = self.read_new() else {
            return Vec::new();
        };
        self.offset += chunk.len() as u64;
        self.partial.push_str(&chunk);

        let mut out = Vec::new();
        while let Some(nl) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=nl).collect();
            out.extend(parse_jsonl_line(&line).transpose());
        }
        out
    }

    /// What was added to the file since the last call, if anything.
    fn read_new(&mut self) -> Option<String> {
        let len = fs::metadata(&self.path).ok()?.len();
        if len < self.offset {
            // File was truncated or recreated by an external script
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return None;
        }
        read_from(&self.path, self.offset).ok()
    }
}

fn read_from(path: &Path, offset: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[derive(Debug, PartialEq, Eq)]
pub enum CliCommand {
    RunTui {
        config_path: Option<PathBuf>,
        events_path: Option<PathBuf>,
        replay: bool,
        /// `--demo`: the built-in team acts out a story; no files are read or written.
        demo: bool,
    },
    Setup(SetupCommand),
    Agent(AgentCommand),
    Show(ShowCommand),
}

/// Commands that only print something for you to read.
#[derive(Debug, PartialEq, Eq)]
pub enum ShowCommand {
    Help,
    /// `hakoniwa metrics`: the figures of one pipeline, or a list of them all.
    Metrics(MetricsOptions),
}

/// What `hakoniwa metrics` shows.
#[derive(Debug, PartialEq, Eq)]
pub struct MetricsOptions {
    pub which: Which,
    /// Print JSON for a script instead of text.
    pub json: bool,
    pub config_path: Option<PathBuf>,
}

/// The pipelines `hakoniwa metrics` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// The one with this id. Without an id, the last.
    One(Option<u64>),
    /// `--list`: every one that was recorded.
    All,
}

/// Commands that change what is installed for the agents.
#[derive(Debug, PartialEq, Eq)]
pub enum SetupCommand {
    /// `hakoniwa connect` / `hakoniwa disconnect`.
    Connect(crate::connect::ConnectOptions),
    /// `hakoniwa skills add|list|remove`.
    Skills(crate::skills::SkillsOptions),
}

/// Commands that agents, their hooks and scripts call.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentCommand {
    Emit {
        config_path: Option<PathBuf>,
        events_path: Option<PathBuf>,
        wire: Box<WireEvent>,
    },
    /// `hakoniwa hook`: read one coding-agent hook payload from stdin.
    Hook(crate::hook::HookOptions),
    /// `hakoniwa gate`: ask for approval in the TUI and wait for Y/N.
    Gate(crate::gate::GateOptions),
    /// `hakoniwa run`: start an agent on a prompt and wait for it.
    Run(crate::dispatch::RunOptions),
}

pub fn cli_usage() -> &'static str {
    "\
hakoniwa — isometric pixel-art virtual office TUI for AI agents

USAGE:
  hakoniwa [--config <hakoniwa.toml>] [--events <events.jsonl>] [--replay]
  hakoniwa --demo
  hakoniwa emit [OPTIONS]
  hakoniwa hook [OPTIONS] < payload.json
  hakoniwa gate --agent <id> --summary <text> [OPTIONS]
  hakoniwa run --agent <id|@role> [--resume <session|last>] [-c <config>] <prompt>
  hakoniwa connect <claude|gemini|antigravity|codex|opencode|all> [OPTIONS]
  hakoniwa disconnect <claude|gemini|antigravity|codex|opencode|all> [OPTIONS]
  hakoniwa skills add <git-url|path> | list | remove <name> [OPTIONS]
  hakoniwa metrics [<id>] [--list] [--json] [--config <path>]

TUI OPTIONS:
  --config <path>       Path to TOML config (defaults to ./hakoniwa.toml if present)
  --events <path>       Override JSONL events file path
  --replay              Replay existing events in events.jsonl on startup
  --demo                Watch the built-in team act out a story (reads no config, writes nothing)

EMIT OPTIONS (drive live agents from hooks, scripts, or Claude Code / Codex):
  --agent <id|name>     Target agent id or name (e.g. sora, mina, ren)
  --station <station>   Walk agent to Whiteboard | DevDesk | ServerRack | ApprovalGate | Lounge
  --role <role>         Update agent's displayed role label
  --log <message>       Append a message to the Activity Log
  --alert <true|false>  Toggle alert indicator on target agent
  --stage <name>        Pipeline stage name to update (requires --status)
  --status <status>     Stage status: done | active | pending | failed
  --approval <summary>  Open an approval gate request (walks --agent to ApprovalGate)
  --branch <branch>     Branch/worktree label for --approval (default: main)
  --resolve <decision>  Resolve pending approval: approve | reject
  --events <path>       Override JSONL events file (default: from hakoniwa.toml or .hakoniwa/events.jsonl)
  --config <path>       Read events_file path from specified hakoniwa.toml

HOOK OPTIONS (register as a Claude / Gemini / Antigravity / Codex / OpenCode hook command):
  --agent <id>          Agent id in hakoniwa.toml (HAKONIWA_AGENT_ID wins; default: harness name)
  --harness <name>      auto | claude | gemini | antigravity | codex | opencode (default: auto)
  --event <name>        The hook event, for payloads that don't name it (older Antigravity)
  --events <path>       Override JSONL events file
  --config <path>       Read events_file path from specified hakoniwa.toml
  --verbose             Explain skipped payloads on stderr (stdout is always valid JSON;
                        a bad flag is reported on stderr and the hook still answers)
  --gate                Wait for Y/N/A in Hakoniwa (if it's open): Claude/Codex permission
                        requests, Gemini/Antigravity/OpenCode edits and shell commands
  --gate-timeout <secs> How long --gate waits before the agent asks itself (default: 120)
  --decisions <path>    Override JSONL decisions file

GATE OPTIONS (wait for Y/N in the running TUI; exit 0 approved, 2 rejected, 3 no answer):
  --agent <id>          Agent that walks to the Approval Gate
  --summary <text>      What to approve, shown in the approval bar
  --branch <name>       Label next to the summary (default: current git branch)
  --timeout <secs>      Give up after this long (default: 120)
  --events / --decisions / --config <path>   Override files, as for emit

CONNECT / DISCONNECT OPTIONS (install or remove hooks/plugins for supported harnesses):
  --agent <id>          Agent id for the hook and hakoniwa.toml (default: harness name)
  --global              Edit user-level settings/plugins in ~ instead of the project's
  --local               Claude only: edit .claude/settings.local.json (not committed)
  --gate                Permission prompts (Claude, Codex) or edits and shell commands
                        (Gemini, Antigravity, OpenCode) wait for Y/N/A in Hakoniwa
  --dry-run             Show what would change without writing anything
  --config <path>       hakoniwa.toml to add the agent to (default: ./hakoniwa.toml)

SKILLS OPTIONS (one copy in .agents/skills/ for Gemini/Codex/OpenCode, linked into .claude/skills/):
  --skill <name>        add: install only this skill from the source (repeatable)
  --global              Use ~/.agents and ~/.claude instead of the project's
  --force               Replace or remove a skill Hakoniwa didn't install

METRICS OPTIONS (how long a pipeline took: agent time, queueing, waiting for you, review rounds):
  <id>                  The pipeline to show, by its id in metrics.jsonl (default: the last one)
  --list                Show every pipeline instead, newest first: its id, start, outcome, how
                        long it took and its input
  --json                Print the figures as JSON, with times in milliseconds; with --list, an
                        array with the figures of every pipeline
  --config <path>       Read events_file path from specified hakoniwa.toml; metrics.jsonl and
                        runs.jsonl are next to that file
"
}

type Subcommand = fn(&[String]) -> Result<CliCommand, ConfigError>;

const SUBCOMMANDS: &[(&str, Subcommand)] = &[
    ("-h", |_| Ok(CliCommand::Show(ShowCommand::Help))),
    ("--help", |_| Ok(CliCommand::Show(ShowCommand::Help))),
    ("help", |_| Ok(CliCommand::Show(ShowCommand::Help))),
    ("emit", parse_emit_args),
    ("connect", |args| {
        crate::connect::parse_args(false, args).map(|o| CliCommand::Setup(SetupCommand::Connect(o)))
    }),
    ("disconnect", |args| {
        crate::connect::parse_args(true, args).map(|o| CliCommand::Setup(SetupCommand::Connect(o)))
    }),
    ("run", |args| {
        crate::dispatch::parse_args(args).map(|o| CliCommand::Agent(AgentCommand::Run(o)))
    }),
    ("skills", |args| {
        crate::skills::parse_args(args).map(|o| CliCommand::Setup(SetupCommand::Skills(o)))
    }),
    ("gate", |args| {
        crate::gate::parse_args(args).map(|o| CliCommand::Agent(AgentCommand::Gate(o)))
    }),
    ("hook", |args| Ok(parse_hook_args(args))),
    ("metrics", parse_metrics_args),
];

pub fn parse_cli_args<I>(args: I) -> Result<CliCommand, ConfigError>
where
    I: IntoIterator<Item = String>,
{
    // The first argument is the program itself.
    let args: Vec<String> = args.into_iter().skip(1).collect();
    let name = args.first().map_or("", String::as_str);
    let Some((_, parse)) = SUBCOMMANDS.iter().find(|(n, _)| *n == name) else {
        return parse_tui_args(&args);
    };
    let args = &args[1..];
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(CliCommand::Show(ShowCommand::Help));
    }
    parse(args)
}

#[derive(Default)]
struct TuiArgs {
    config_path: Option<PathBuf>,
    events_path: Option<PathBuf>,
    replay: bool,
    demo: bool,
}

const TUI_FLAGS: Table<TuiArgs> = Table {
    kind: "argument",
    word: None,
    flags: &[
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--events", "-e"], |o, v| {
            o.events_path = Some(v.into());
            Ok(())
        }),
        Flag::on(&["--replay"], |o| o.replay = true),
        Flag::on(&["--demo"], |o| o.demo = true),
    ],
};

fn parse_tui_args(args: &[String]) -> Result<CliCommand, ConfigError> {
    let mut opts = TuiArgs::default();
    TUI_FLAGS.parse(args, &mut opts)?;
    Ok(CliCommand::RunTui {
        config_path: opts.config_path,
        events_path: opts.events_path,
        replay: opts.replay,
        demo: opts.demo,
    })
}

#[derive(Default)]
struct EmitArgs {
    config_path: Option<PathBuf>,
    events_path: Option<PathBuf>,
    wire: WireEvent,
}

const EMIT_FLAGS: Table<EmitArgs> = Table {
    kind: "emit flag",
    word: None,
    flags: &[
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--events", "-e"], |o, v| {
            o.events_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--agent", "-a"], |o, v| {
            o.wire.agent = Some(v);
            Ok(())
        }),
        Flag::value(&["--station", "-s"], |o, v| {
            o.wire.station = Some(v);
            Ok(())
        }),
        Flag::value(&["--role"], |o, v| {
            o.wire.role = Some(v);
            Ok(())
        }),
        Flag::value(&["--log", "-m"], |o, v| {
            o.wire.log = Some(v);
            Ok(())
        }),
        Flag::value(&["--alert"], |o, v| {
            o.wire.alert = Some(parse_bool_flag("--alert", &v)?);
            Ok(())
        }),
        Flag::value(&["--stage"], |o, v| {
            o.wire.stage = Some(v);
            Ok(())
        }),
        Flag::value(&["--status"], |o, v| {
            o.wire.status = Some(v);
            Ok(())
        }),
        Flag::value(&["--approval"], |o, v| {
            o.wire.approval = Some(v);
            Ok(())
        }),
        Flag::value(&["--branch"], |o, v| {
            o.wire.branch = Some(v);
            Ok(())
        }),
        Flag::value(&["--resolve"], |o, v| {
            o.wire.resolve = Some(parse_resolve(&v)?);
            Ok(())
        }),
    ],
};

fn parse_emit_args(args: &[String]) -> Result<CliCommand, ConfigError> {
    let mut opts = EmitArgs::default();
    EMIT_FLAGS.parse(args, &mut opts)?;
    Ok(CliCommand::Agent(AgentCommand::Emit {
        config_path: opts.config_path,
        events_path: opts.events_path,
        wire: Box::new(opts.wire),
    }))
}

const HOOK_FLAGS: Table<crate::hook::HookOptions> = Table {
    kind: "hook flag",
    word: None,
    flags: &[
        Flag::value(&["--agent", "-a"], |o, v| {
            o.agent = Some(v);
            Ok(())
        }),
        Flag::value(&["--harness"], |o, v| {
            o.harness = crate::hook::Harness::parse(&v)?;
            Ok(())
        }),
        Flag::value(&["--event"], |o, v| {
            o.event = not_blank(Some(v));
            Ok(())
        }),
        Flag::value(&["--events", "-e"], |o, v| {
            o.events_path = Some(v.into());
            Ok(())
        }),
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
        Flag::on(&["--verbose", "-v"], |o| o.verbose = true),
        Flag::on(&["--gate"], |o| {
            o.gate = o.gate.or(Some(crate::hook::DEFAULT_GATE_TIMEOUT));
        }),
        Flag::value(&["--gate-timeout"], |o, v| {
            o.gate = Some(crate::gate::parse_seconds("--gate-timeout", &v)?);
            Ok(())
        }),
        Flag::value(&["--decisions"], |o, v| {
            o.decisions_path = Some(v.into());
            Ok(())
        }),
        Flag::on(&["--run"], |o| o.from_run = true),
    ],
};

/// Hook flags never stop the hook: a bad one is noted in `problems` and the hook still
/// reads the payload and answers, because some harnesses deny the tool call when a hook
/// fails (Antigravity before agy 1.5.25).
fn parse_hook_args(args: &[String]) -> CliCommand {
    let mut opts = crate::hook::HookOptions {
        agent: None,
        env_agent: None,
        harness: crate::hook::Harness::Auto,
        event: None,
        problems: Vec::new(),
        events_path: None,
        config_path: None,
        verbose: false,
        gate: None,
        decisions_path: None,
        from_run: false,
        env_run: false,
        state_dir: None,
    };
    let problems = HOOK_FLAGS.parse_all(args, &mut opts);
    opts.problems = problems.iter().map(ConfigError::to_string).collect();
    CliCommand::Agent(AgentCommand::Hook(opts))
}

#[derive(Default)]
struct MetricsArgs {
    id: Option<u64>,
    list: bool,
    json: bool,
    config_path: Option<PathBuf>,
}

const METRICS_FLAGS: Table<MetricsArgs> = Table {
    kind: "metrics flag",
    word: Some(set_pipeline_id),
    flags: &[
        Flag::on(&["--list"], |o| o.list = true),
        Flag::on(&["--json"], |o| o.json = true),
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
    ],
};

fn set_pipeline_id(opts: &mut MetricsArgs, raw: String) -> Result<(), ConfigError> {
    if opts.id.is_some() {
        return Err(ConfigError::new(format!(
            "hakoniwa metrics shows one pipeline at a time: '{raw}' is a second id"
        )));
    }
    let id = raw.parse().map_err(|e| {
        ConfigError::with_cause(
            format!("invalid pipeline id '{raw}' (expected a number, as in metrics.jsonl)"),
            e,
        )
    })?;
    opts.id = Some(id);
    Ok(())
}

fn parse_metrics_args(args: &[String]) -> Result<CliCommand, ConfigError> {
    let mut opts = MetricsArgs::default();
    METRICS_FLAGS.parse(args, &mut opts)?;
    let which = match (opts.list, opts.id) {
        (false, id) => Which::One(id),
        (true, None) => Which::All,
        (true, Some(id)) => {
            return Err(ConfigError::new(format!(
                "--list shows every pipeline, so it can't go with the id '{id}'"
            )));
        }
    };
    Ok(CliCommand::Show(ShowCommand::Metrics(MetricsOptions {
        which,
        json: opts.json,
        config_path: opts.config_path,
    })))
}

/// The first value whose words hold `raw`, whatever its case.
fn word_value(raw: &str, words: [(&[&str], bool); 2]) -> Option<bool> {
    let raw = raw.trim().to_ascii_lowercase();
    words
        .iter()
        .find(|(names, _)| names.contains(&raw.as_str()))
        .map(|(_, value)| *value)
}

fn parse_resolve(raw: &str) -> Result<bool, ConfigError> {
    let words: [(&[&str], bool); 2] = [
        (&["approve", "approved", "yes", "y", "true"], true),
        (&["reject", "rejected", "no", "n", "false"], false),
    ];
    word_value(raw, words).ok_or_else(|| {
        ConfigError::new(format!(
            "invalid --resolve value '{raw}' (expected approve or reject)"
        ))
    })
}

fn parse_bool_flag(flag: &str, raw: &str) -> Result<bool, ConfigError> {
    let words: [(&[&str], bool); 2] = [
        (&["true", "1", "yes", "on"], true),
        (&["false", "0", "no", "off"], false),
    ];
    word_value(raw, words).ok_or_else(|| {
        ConfigError::new(format!(
            "invalid boolean '{raw}' for {flag} (expected true or false)"
        ))
    })
}

/// The decisions file: `explicit` if given, else `decisions_file` from the config.
pub fn resolve_decisions_path(
    explicit: Option<PathBuf>,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    Ok(StudioConfig::load_or_default(config_path)?.decisions_file)
}

pub fn resolve_events_path(
    explicit_events: Option<PathBuf>,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if let Some(p) = explicit_events {
        return Ok(p);
    }
    let cfg = StudioConfig::load_or_default(config_path)?;
    Ok(cfg.events_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_event_says_what_is_wrong() {
        let cases = [
            (r#"{"v":2,"log":"hi"}"#, "schema version v=2"),
            (r#"{"v":1,"agent":"mina"}"#, "contains no action"),
            (
                r#"{"v":1,"withdraw":true,"request_id":" "}"#,
                "needs the 'request_id'",
            ),
            (
                r#"{"v":1,"stage":"/tdd"}"#,
                "stage '/tdd' requires a 'status'",
            ),
            (
                r#"{"v":1,"status":"done"}"#,
                "status 'done' requires a 'stage'",
            ),
            (
                r#"{"v":1,"stage":" ","status":"done"}"#,
                "'stage' cannot be empty",
            ),
            (r#"{"v":1,"approval":" "}"#, "summary cannot be empty"),
        ];
        for (line, want) in cases {
            let err = parse_jsonl_line(line).unwrap_err().to_string();
            assert!(err.contains(want), "{line}: {err}");
        }
    }

    #[test]
    fn a_request_says_when_its_asker_gives_up() {
        let left = |expires_at: u64| {
            let wire = WireEvent {
                approval: Some("Push".into()),
                expires_at: Some(expires_at),
                ..WireEvent::default()
            };
            let expires = StudioEvent::from_wire(wire).unwrap().expires;
            expires.map(|e| e.saturating_duration_since(Instant::now()).as_secs())
        };
        let soon = left(crate::gate::unix_secs() + 90).unwrap();
        assert!((88..=90).contains(&soon), "{soon}");
        assert_eq!(left(5), Some(0), "long ago");
        // Anyone can write the file: a time no clock reaches is no reason to crash.
        assert_eq!(left(u64::MAX), None);
    }

    #[test]
    fn every_wire_field_survives_a_round_trip() {
        let full = WireEvent {
            v: WIRE_VERSION,
            agent: Some("mina".into()),
            station: Some("DevDesk".into()),
            role: Some("dev".into()),
            log: Some("Running cargo test".into()),
            alert: Some(true),
            stage: Some("/tdd".into()),
            status: Some("failed".into()),
            approval: Some("Push to main".into()),
            branch: Some("feat/login".into()),
            resolve: Some(false),
            request_id: Some("req-42".into()),
            withdraw: Some(true),
            run_id: Some("dev-1f-3".into()),
            tool: Some("Bash".into()),
            command: Some("git push origin main".into()),
            protected_or_outside: Some(true),
            expires_at: Some(1_800_000_000),
        };
        let line = serde_json::to_string(&full).unwrap();
        assert_eq!(serde_json::from_str::<WireEvent>(&line).unwrap(), full);

        // Unset fields are left out, not written as null, and read back as unset.
        let minimal = WireEvent {
            agent: Some("mina".into()),
            log: Some("hi".into()),
            ..WireEvent::default()
        };
        let line = serde_json::to_string(&minimal).unwrap();
        assert_eq!(line, r#"{"v":1,"agent":"mina","log":"hi"}"#);
        assert_eq!(serde_json::from_str::<WireEvent>(&line).unwrap(), minimal);

        let decision = WireDecision {
            v: WIRE_VERSION,
            accepted: true,
            summary: "Push to main".into(),
            branch: "feat/login".into(),
            request_id: Some("req-42".into()),
            always: None,
            rule: None,
        };
        let line = serde_json::to_string(&decision).unwrap();
        assert_eq!(
            serde_json::from_str::<WireDecision>(&line).unwrap(),
            decision
        );
        let old = r#"{"v":1,"accepted":false,"summary":"s","branch":"main"}"#;
        assert_eq!(
            serde_json::from_str::<WireDecision>(old)
                .unwrap()
                .request_id,
            None
        );
    }

    #[test]
    fn readers_ignore_fields_they_do_not_know_and_default_the_version() {
        // A newer writer adding an optional field still works here (see docs/events.md).
        let ev = parse_jsonl_line(r#"{"agent":"mina","log":"hi","mood":"happy"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(ev.log.as_deref(), Some("hi"));
        assert!(parse_jsonl_line("# a comment").unwrap().is_none());
        assert!(parse_jsonl_line("   ").unwrap().is_none());
        let none = parse_jsonl_line(r#"{"agent":"mina"}"#)
            .unwrap_err()
            .to_string();
        assert!(none.contains("no action"), "{none}");
    }

    #[test]
    fn wire_event_v1_and_handwritten_json_both_parse() {
        let handwritten = r#"{"agent":"mina","station":"DevDesk","log":"Running cargo test"}"#;
        let ev = parse_jsonl_line(handwritten).unwrap().unwrap();
        assert_eq!(ev.agent.as_deref(), Some("mina"));
        assert_eq!(ev.station, Some(Station::DevDesk));
        assert_eq!(ev.log.as_deref(), Some("Running cargo test"));

        // Future incompatible version must fail explicitly
        let v2 = r#"{"v":2,"agent":"mina","log":"hi"}"#;
        assert!(
            parse_jsonl_line(v2)
                .unwrap_err()
                .to_string()
                .contains("unsupported event schema version")
        );
    }

    #[test]
    fn tailer_buffers_partial_lines_and_handles_truncation() {
        let dir = std::env::temp_dir().join(format!("hakoniwa_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");

        let mut tailer = EventTailer::new(path.clone(), false);
        assert!(tailer.poll().is_empty());

        // Write partial line without newline — tailer must wait for '\n'
        fs::write(&path, r#"{"agent":"sora","station":"Whiteboard""#).unwrap();
        assert!(tailer.poll().is_empty());

        // Complete the first line and add a second
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, r#","log":"Spec ready"}}"#).unwrap();
        writeln!(f, r#"{{"stage":"/tdd","status":"active"}}"#).unwrap();

        let batch = tailer.poll();
        assert_eq!(batch.len(), 2);
        assert_eq!(
            batch[0].as_ref().unwrap().station,
            Some(Station::Whiteboard)
        );
        assert_eq!(
            batch[1].as_ref().unwrap().stage_update,
            Some(("/tdd".to_string(), StageStatus::Active))
        );

        // Truncate and overwrite file — tailer must reset offset to 0
        fs::write(&path, "{\"agent\":\"ren\",\"station\":\"Lounge\"}\n").unwrap();
        let after_trunc = tailer.poll();
        assert_eq!(after_trunc.len(), 1);
        assert_eq!(
            after_trunc[0].as_ref().unwrap().station,
            Some(Station::Lounge)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_connect_and_disconnect_parse() {
        use crate::connect::{ConnectOptions, Target};
        let parse = |v: &[&str]| parse_cli_args(v.iter().map(|s| s.to_string()));

        assert_eq!(
            parse(&[
                "hakoniwa",
                "connect",
                "claude",
                "--agent",
                "mina",
                "--dry-run"
            ])
            .unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions {
                remove: false,
                targets: vec![Target::Claude],
                agent: Some("mina".to_string()),
                global: false,
                local: false,
                gate: false,
                dry_run: true,
                config_path: None,
            }))
        );
        assert_eq!(
            parse(&["hakoniwa", "disconnect", "all", "--global"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions {
                remove: true,
                targets: vec![
                    Target::Claude,
                    Target::Gemini,
                    Target::Antigravity,
                    Target::Codex,
                    Target::OpenCode,
                ],
                agent: None,
                global: true,
                local: false,
                gate: false,
                dry_run: false,
                config_path: None,
            }))
        );
        assert_eq!(
            parse(&["hakoniwa", "connect", "claude", "--local"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions {
                remove: false,
                targets: vec![Target::Claude],
                agent: None,
                global: false,
                local: true,
                gate: false,
                dry_run: false,
                config_path: None,
            }))
        );

        let err = |v: &[&str]| parse(v).unwrap_err().to_string();
        assert!(err(&["hakoniwa", "connect"]).contains("opencode, or all"));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "antigravity", "--local"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions { local: true, ref targets, .. }))
                if targets == &[Target::Antigravity]
        ));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "antigravity", "--gate"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions { gate: true, .. }))
        ));
        assert!(matches!(
            parse(&["hakoniwa", "skills", "list"]).unwrap(),
            CliCommand::Setup(SetupCommand::Skills(_))
        ));
        assert!(matches!(
            parse(&["hakoniwa", "skills", "--help"]).unwrap(),
            CliCommand::Show(ShowCommand::Help)
        ));
        assert!(err(&["hakoniwa", "skills"]).contains("usage: hakoniwa skills"));
        assert!(err(&["hakoniwa", "connect", "all", "--agent", "x"]).contains("one target"));
        assert!(err(&["hakoniwa", "connect", "gemini", "--bogus"]).contains("--bogus"));
        assert!(err(&["hakoniwa", "connect", "gemini", "--local"]).contains("only for claude"));
        assert!(err(&["hakoniwa", "connect", "all", "-l"]).contains("only for claude"));
        assert!(err(&["hakoniwa", "connect", "claude", "-l", "-g"]).contains("--global"));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "claude", "--gate"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions { gate: true, .. }))
        ));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "all", "--gate"]).unwrap(),
            CliCommand::Setup(SetupCommand::Connect(ConnectOptions { gate: true, ref targets, .. })) if targets.len() == 5
        ));
        assert!(
            err(&["hakoniwa", "disconnect", "claude", "--gate"]).contains("--gate is for connect")
        );
    }

    #[test]
    fn cli_hook_flags_parse() {
        use crate::hook::{Harness, HookOptions};
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let cmd = parse_cli_args(args(&[
            "hakoniwa",
            "hook",
            "--agent",
            "sora",
            "--harness",
            "gemini",
            "--events",
            "ev.jsonl",
            "--config",
            "h.toml",
            "--verbose",
        ]))
        .unwrap();
        assert_eq!(
            cmd,
            CliCommand::Agent(AgentCommand::Hook(HookOptions {
                agent: Some("sora".to_string()),
                env_agent: None,
                harness: Harness::Gemini,
                event: None,
                problems: Vec::new(),
                events_path: Some(PathBuf::from("ev.jsonl")),
                config_path: Some(PathBuf::from("h.toml")),
                verbose: true,
                gate: None,
                decisions_path: None,
                from_run: false,
                env_run: false,
                state_dir: None,
            }))
        );
        match parse_cli_args(args(&["hakoniwa", "hook", "--run"])).unwrap() {
            CliCommand::Agent(AgentCommand::Hook(o)) => assert!(o.from_run),
            other => panic!("unexpected {other:?}"),
        }

        // Bare `hakoniwa hook` is valid: the agent comes from the env or the harness name.
        match parse_cli_args(args(&["hakoniwa", "hook"])).unwrap() {
            CliCommand::Agent(AgentCommand::Hook(o)) => {
                assert_eq!(o.harness, Harness::Auto);
                assert_eq!(o.agent, None);
            }
            other => panic!("expected Hook, got {other:?}"),
        }

        match parse_cli_args(args(&["hakoniwa", "gate", "-a", "mina", "-s", "Deploy"])).unwrap() {
            CliCommand::Agent(AgentCommand::Gate(o)) => assert_eq!(o.summary, "Deploy"),
            other => panic!("expected Gate, got {other:?}"),
        }
        match parse_cli_args(args(&["hakoniwa", "hook", "--gate"])).unwrap() {
            CliCommand::Agent(AgentCommand::Hook(o)) => {
                assert_eq!(o.gate, Some(std::time::Duration::from_secs(120)))
            }
            other => panic!("expected Hook, got {other:?}"),
        }
        match parse_cli_args(args(&["hakoniwa", "hook", "--gate-timeout", "45"])).unwrap() {
            CliCommand::Agent(AgentCommand::Hook(o)) => {
                assert_eq!(o.gate, Some(std::time::Duration::from_secs(45)))
            }
            other => panic!("expected Hook, got {other:?}"),
        }

        // A bad flag never stops the hook: it is noted, and the rest still counts.
        let hook = |v: &[&str]| match parse_cli_args(args(v)).unwrap() {
            CliCommand::Agent(AgentCommand::Hook(o)) => o,
            other => panic!("expected Hook, got {other:?}"),
        };
        let o = hook(&[
            "hakoniwa",
            "hook",
            "--harness",
            "antigravity",
            "--event",
            "PreToolUse",
            "--bogus",
            "--gate-timeout",
            "soon",
        ]);
        assert_eq!(o.harness, Harness::Antigravity);
        assert_eq!(o.event.as_deref(), Some("PreToolUse"));
        assert_eq!(o.problems.len(), 2, "{:?}", o.problems);
        let o = hook(&["hakoniwa", "hook", "--harness", "codex"]);
        assert_eq!(o.harness, Harness::Codex);
        let o = hook(&["hakoniwa", "hook", "--harness", "opencode"]);
        assert_eq!(o.harness, Harness::OpenCode);
        let o = hook(&["hakoniwa", "hook", "--harness", "unknown-cli", "--agent"]);
        assert_eq!(o.harness, Harness::Auto);
        assert_eq!(o.problems.len(), 2, "{:?}", o.problems);
    }

    #[test]
    fn cli_metrics_takes_an_id_or_list_and_a_config() {
        let parse = |line: &str| {
            let args = ["hakoniwa", "metrics"].into_iter();
            parse_cli_args(args.chain(line.split_whitespace()).map(String::from))
        };
        let metrics = |which, config_path: Option<&str>| {
            let config_path = config_path.map(PathBuf::from);
            CliCommand::Show(ShowCommand::Metrics(MetricsOptions {
                which,
                json: false,
                config_path,
            }))
        };
        assert_eq!(parse("").unwrap(), metrics(Which::One(None), None));
        assert_eq!(parse("42").unwrap(), metrics(Which::One(Some(42)), None));
        assert_eq!(parse("--list").unwrap(), metrics(Which::All, None));
        let both = metrics(Which::One(Some(42)), Some("a.toml"));
        assert_eq!(parse("--config a.toml 42").unwrap(), both);
        assert_eq!(parse("42 -c a.toml").unwrap(), both);
        for (line, which) in [
            ("--json", Which::One(None)),
            ("42 --json", Which::One(Some(42))),
            ("--json --list", Which::All),
        ] {
            let opts = MetricsOptions {
                which,
                json: true,
                config_path: None,
            };
            let expected = CliCommand::Show(ShowCommand::Metrics(opts));
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
        assert_eq!(
            parse("--help").unwrap(),
            CliCommand::Show(ShowCommand::Help)
        );
        for (line, problem) in [
            ("#42", "invalid pipeline id '#42'"),
            ("1 2", "one pipeline at a time: '2' is a second id"),
            ("42 --list", "it can't go with the id '42'"),
            ("--list 42", "it can't go with the id '42'"),
            ("--nope", "unknown metrics flag '--nope'"),
        ] {
            let error = parse(line).unwrap_err().to_string();
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn cli_emit_and_tui_flags_parse() {
        let cmd = parse_cli_args(
            [
                "hakoniwa",
                "emit",
                "--agent",
                "mina",
                "--approval",
                "Ship v1",
                "--branch",
                "feat/x",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();

        match cmd {
            CliCommand::Agent(AgentCommand::Emit { wire, .. }) => {
                assert_eq!(wire.v, 1);
                assert_eq!(wire.agent.as_deref(), Some("mina"));
                assert_eq!(wire.approval.as_deref(), Some("Ship v1"));
                assert_eq!(wire.branch.as_deref(), Some("feat/x"));
            }
            other => panic!("expected Emit, got {other:?}"),
        }

        let tui = |v: &[&str]| parse_cli_args(v.iter().map(|s| s.to_string())).unwrap();
        assert!(matches!(
            tui(&["hakoniwa", "--demo"]),
            CliCommand::RunTui {
                demo: true,
                replay: false,
                ..
            }
        ));
        assert!(matches!(
            tui(&["hakoniwa", "--replay"]),
            CliCommand::RunTui {
                demo: false,
                replay: true,
                ..
            }
        ));
    }
}
