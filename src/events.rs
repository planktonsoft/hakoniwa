//! Versioned JSONL wire protocol (`v = 1`), non-blocking file tailer, and `hakoniwa emit` CLI.
//!
//! External AI agents and shell hooks append JSON lines to `.hakoniwa/events.jsonl` (directly or
//! via `hakoniwa emit ...`), which the TUI tails and folds into studio state.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, StageStatus, Station, StudioConfig};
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
        if wire.v != WIRE_VERSION {
            return Err(ConfigError::new(format!(
                "unsupported event schema version v={} (expected v={WIRE_VERSION})",
                wire.v
            )));
        }

        let station = match wire.station {
            Some(ref s) => Some(Station::parse(s)?),
            None => None,
        };

        let stage_update = match (wire.stage, wire.status) {
            (Some(name), Some(st)) => {
                if name.trim().is_empty() {
                    return Err(ConfigError::new("event 'stage' cannot be empty"));
                }
                Some((display(&name), StageStatus::parse(&st)?))
            }
            (Some(name), None) => {
                return Err(ConfigError::new(format!(
                    "event stage '{name}' requires a 'status' (done, active, pending, or failed)"
                )));
            }
            (None, Some(st)) => {
                return Err(ConfigError::new(format!(
                    "event status '{st}' requires a 'stage' name"
                )));
            }
            (None, None) => None,
        };

        let approval = match wire.approval {
            Some(summary) => {
                if summary.trim().is_empty() {
                    return Err(ConfigError::new("event 'approval' summary cannot be empty"));
                }
                let branch = wire.branch.unwrap_or_else(|| "main".to_string());
                // What a human decides on: hide nothing (see `sanitize`).
                Some((visible(&summary), visible(&branch)))
            }
            None => None,
        };

        let request_id = wire.request_id.filter(|s| !s.trim().is_empty());
        let withdraw = wire.withdraw.unwrap_or(false);
        if withdraw && request_id.is_none() {
            return Err(ConfigError::new(
                "event 'withdraw' needs the 'request_id' to drop",
            ));
        }

        let has_action = withdraw
            || station.is_some()
            || wire.role.is_some()
            || wire.log.is_some()
            || wire.alert.is_some()
            || stage_update.is_some()
            || approval.is_some()
            || wire.resolve.is_some();

        if !has_action {
            return Err(ConfigError::new(
                "event contains no action (provide station, role, log, alert, stage+status, approval, resolve, or withdraw)",
            ));
        }

        Ok(Self {
            agent: wire
                .agent
                .filter(|s| !s.trim().is_empty())
                .map(|s| visible(&s)),
            station,
            role: wire
                .role
                .filter(|s| !s.trim().is_empty())
                .map(|s| display(&s)),
            log: wire
                .log
                .filter(|s| !s.trim().is_empty())
                .map(|s| display(&s)),
            alert: wire.alert,
            stage_update,
            approval,
            resolve: wire.resolve,
            request_id,
            withdraw,
            run_id: wire.run_id.filter(|s| !s.trim().is_empty()),
            tool: wire
                .tool
                .filter(|s| !s.trim().is_empty())
                .map(|s| visible(&s)),
            // Kept as sent: Always Allow matches the command the hook will ask about again.
            // It is never drawn as it is; the summary shows it, made visible.
            command: wire.command.filter(|s| !s.trim().is_empty()),
            protected_or_outside: wire.protected_or_outside.unwrap_or(false),
        })
    }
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

fn append_json_line<T: Serialize>(path: &Path, value: &T, label: &str) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                ConfigError::with_cause(
                    format!("failed to create directory '{}'", parent.display()),
                    e,
                )
            })?;
        }
    }
    let mut line = serde_json::to_string(value)
        .map_err(|e| ConfigError::with_cause(format!("failed to serialize {label}"), e))?;
    line.push('\n');

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| {
            ConfigError::with_cause(format!("failed to open '{}' for append", path.display()), e)
        })?;
    file.write_all(line.as_bytes()).map_err(|e| {
        ConfigError::with_cause(
            format!("failed to write {label} to '{}'", path.display()),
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
        let Ok(meta) = fs::metadata(&self.path) else {
            return Vec::new();
        };
        if meta.len() < self.offset {
            // File was truncated or recreated by an external script
            self.offset = 0;
            self.partial.clear();
        }
        if meta.len() == self.offset {
            return Vec::new();
        }

        let Ok(mut file) = File::open(&self.path) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }

        let mut chunk = String::new();
        let Ok(bytes_read) = file.read_to_string(&mut chunk) else {
            return Vec::new();
        };
        if bytes_read == 0 {
            return Vec::new();
        }

        self.offset += bytes_read as u64;
        self.partial.push_str(&chunk);

        let mut out = Vec::new();
        while let Some(nl) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=nl).collect();
            match parse_jsonl_line(&line) {
                Ok(Some(ev)) => out.push(Ok(ev)),
                Ok(None) => {}
                Err(err) => out.push(Err(err)),
            }
        }
        out
    }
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
    Emit {
        config_path: Option<PathBuf>,
        events_path: Option<PathBuf>,
        wire: WireEvent,
    },
    /// `hakoniwa hook`: read one coding-agent hook payload from stdin.
    Hook(crate::hook::HookOptions),
    /// `hakoniwa connect` / `hakoniwa disconnect`.
    Connect(crate::connect::ConnectOptions),
    /// `hakoniwa gate`: ask for approval in the TUI and wait for Y/N.
    Gate(crate::gate::GateOptions),
    /// `hakoniwa run`: start an agent on a prompt and wait for it.
    Run(crate::dispatch::RunOptions),
    /// `hakoniwa skills add|list|remove`.
    Skills(crate::skills::SkillsOptions),
    Help,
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
"
}

pub fn parse_cli_args<I>(args: I) -> Result<CliCommand, ConfigError>
where
    I: IntoIterator<Item = String>,
{
    let mut it = args.into_iter();
    let _bin = it.next();
    let rest: Vec<String> = it.collect();

    if rest
        .first()
        .is_some_and(|a| a == "-h" || a == "--help" || a == "help")
    {
        return Ok(CliCommand::Help);
    }

    if rest.first().is_some_and(|a| a == "emit") {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return parse_emit_args(&rest[1..]);
    }

    if let Some(cmd @ ("connect" | "disconnect")) = rest.first().map(String::as_str) {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return crate::connect::parse_args(cmd == "disconnect", &rest[1..])
            .map(CliCommand::Connect);
    }

    if rest.first().is_some_and(|a| a == "run") {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return crate::dispatch::parse_args(&rest[1..]).map(CliCommand::Run);
    }
    if rest.first().is_some_and(|a| a == "skills") {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return crate::skills::parse_args(&rest[1..]).map(CliCommand::Skills);
    }
    if rest.first().is_some_and(|a| a == "gate") {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return crate::gate::parse_args(&rest[1..]).map(CliCommand::Gate);
    }

    if rest.first().is_some_and(|a| a == "hook") {
        if rest[1..].iter().any(|a| a == "-h" || a == "--help") {
            return Ok(CliCommand::Help);
        }
        return parse_hook_args(&rest[1..]);
    }

    let mut config_path = None;
    let mut events_path = None;
    let mut replay = false;
    let mut demo = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                let val = rest
                    .get(i)
                    .ok_or_else(|| ConfigError::new("missing path after --config"))?;
                config_path = Some(PathBuf::from(val));
            }
            "--events" | "-e" => {
                i += 1;
                let val = rest
                    .get(i)
                    .ok_or_else(|| ConfigError::new("missing path after --events"))?;
                events_path = Some(PathBuf::from(val));
            }
            "--replay" => replay = true,
            "--demo" => demo = true,
            unknown => {
                return Err(ConfigError::new(format!(
                    "unknown argument '{unknown}' (run 'hakoniwa --help' for usage)"
                )));
            }
        }
        i += 1;
    }

    Ok(CliCommand::RunTui {
        config_path,
        events_path,
        replay,
        demo,
    })
}

fn parse_emit_args(args: &[String]) -> Result<CliCommand, ConfigError> {
    let mut config_path = None;
    let mut events_path = None;
    let mut wire = WireEvent::default();

    let need_val = |idx: usize, flag: &str| -> Result<String, ConfigError> {
        args.get(idx)
            .cloned()
            .ok_or_else(|| ConfigError::new(format!("missing value after {flag}")))
    };

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--config" | "-c" => {
                i += 1;
                config_path = Some(PathBuf::from(need_val(i, flag)?));
            }
            "--events" | "-e" => {
                i += 1;
                events_path = Some(PathBuf::from(need_val(i, flag)?));
            }
            "--agent" | "-a" => {
                i += 1;
                wire.agent = Some(need_val(i, flag)?);
            }
            "--station" | "-s" => {
                i += 1;
                wire.station = Some(need_val(i, flag)?);
            }
            "--role" => {
                i += 1;
                wire.role = Some(need_val(i, flag)?);
            }
            "--log" | "-m" => {
                i += 1;
                wire.log = Some(need_val(i, flag)?);
            }
            "--alert" => {
                i += 1;
                let v = need_val(i, flag)?;
                wire.alert = Some(parse_bool_flag("--alert", &v)?);
            }
            "--stage" => {
                i += 1;
                wire.stage = Some(need_val(i, flag)?);
            }
            "--status" => {
                i += 1;
                wire.status = Some(need_val(i, flag)?);
            }
            "--approval" => {
                i += 1;
                wire.approval = Some(need_val(i, flag)?);
            }
            "--branch" => {
                i += 1;
                wire.branch = Some(need_val(i, flag)?);
            }
            "--resolve" => {
                i += 1;
                let v = need_val(i, flag)?;
                wire.resolve = Some(match v.trim().to_ascii_lowercase().as_str() {
                    "approve" | "approved" | "yes" | "y" | "true" => true,
                    "reject" | "rejected" | "no" | "n" | "false" => false,
                    _ => {
                        return Err(ConfigError::new(format!(
                            "invalid --resolve value '{v}' (expected approve or reject)"
                        )));
                    }
                });
            }
            unknown => {
                return Err(ConfigError::new(format!(
                    "unknown emit flag '{unknown}' (run 'hakoniwa --help' for usage)"
                )));
            }
        }
        i += 1;
    }

    Ok(CliCommand::Emit {
        config_path,
        events_path,
        wire,
    })
}

/// Hook flags never stop the hook: a bad one is noted in `problems` and the hook still
/// reads the payload and answers, because some harnesses deny the tool call when a hook
/// fails (Antigravity before agy 1.5.25).
fn parse_hook_args(args: &[String]) -> Result<CliCommand, ConfigError> {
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
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let takes_value = matches!(
            flag,
            "--agent"
                | "-a"
                | "--harness"
                | "--event"
                | "--events"
                | "-e"
                | "--config"
                | "-c"
                | "--gate-timeout"
                | "--decisions"
        );
        let value = if takes_value {
            i += 1;
            match args.get(i) {
                Some(v) => v.clone(),
                None => {
                    opts.problems.push(format!("missing value after {flag}"));
                    break;
                }
            }
        } else {
            String::new()
        };
        match flag {
            "--agent" | "-a" => opts.agent = Some(value),
            "--harness" => match crate::hook::Harness::parse(&value) {
                Ok(h) => opts.harness = h,
                Err(e) => opts.problems.push(e.to_string()),
            },
            "--event" => opts.event = Some(value).filter(|v| !v.trim().is_empty()),
            "--events" | "-e" => opts.events_path = Some(PathBuf::from(value)),
            "--config" | "-c" => opts.config_path = Some(PathBuf::from(value)),
            "--verbose" | "-v" => opts.verbose = true,
            "--gate" => {
                opts.gate = opts.gate.or(Some(crate::hook::DEFAULT_GATE_TIMEOUT));
            }
            "--gate-timeout" => match value.parse::<u64>() {
                Ok(secs) => opts.gate = Some(std::time::Duration::from_secs(secs)),
                Err(_) => opts.problems.push(format!(
                    "--gate-timeout '{value}' must be a number of seconds"
                )),
            },
            "--decisions" => opts.decisions_path = Some(PathBuf::from(value)),
            "--run" => opts.from_run = true,
            unknown => opts.problems.push(format!(
                "unknown hook flag '{unknown}' (run 'hakoniwa --help' for usage)"
            )),
        }
        i += 1;
    }
    Ok(CliCommand::Hook(opts))
}

fn parse_bool_flag(flag: &str, raw: &str) -> Result<bool, ConfigError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::new(format!(
            "invalid boolean '{raw}' for {flag} (expected true or false)"
        ))),
    }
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
        assert!(parse_jsonl_line(v2)
            .unwrap_err()
            .to_string()
            .contains("unsupported event schema version"));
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
            CliCommand::Connect(ConnectOptions {
                remove: false,
                targets: vec![Target::Claude],
                agent: Some("mina".to_string()),
                global: false,
                local: false,
                gate: false,
                dry_run: true,
                config_path: None,
            })
        );
        assert_eq!(
            parse(&["hakoniwa", "disconnect", "all", "--global"]).unwrap(),
            CliCommand::Connect(ConnectOptions {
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
            })
        );
        assert_eq!(
            parse(&["hakoniwa", "connect", "claude", "--local"]).unwrap(),
            CliCommand::Connect(ConnectOptions {
                remove: false,
                targets: vec![Target::Claude],
                agent: None,
                global: false,
                local: true,
                gate: false,
                dry_run: false,
                config_path: None,
            })
        );

        let err = |v: &[&str]| parse(v).unwrap_err().to_string();
        assert!(err(&["hakoniwa", "connect"]).contains("opencode, or all"));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "antigravity", "--local"]).unwrap(),
            CliCommand::Connect(ConnectOptions { local: true, ref targets, .. })
                if targets == &[Target::Antigravity]
        ));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "antigravity", "--gate"]).unwrap(),
            CliCommand::Connect(ConnectOptions { gate: true, .. })
        ));
        assert!(matches!(
            parse(&["hakoniwa", "skills", "list"]).unwrap(),
            CliCommand::Skills(_)
        ));
        assert!(matches!(
            parse(&["hakoniwa", "skills", "--help"]).unwrap(),
            CliCommand::Help
        ));
        assert!(err(&["hakoniwa", "skills"]).contains("usage: hakoniwa skills"));
        assert!(err(&["hakoniwa", "connect", "all", "--agent", "x"]).contains("one target"));
        assert!(err(&["hakoniwa", "connect", "gemini", "--bogus"]).contains("--bogus"));
        assert!(err(&["hakoniwa", "connect", "gemini", "--local"]).contains("only for claude"));
        assert!(err(&["hakoniwa", "connect", "all", "-l"]).contains("only for claude"));
        assert!(err(&["hakoniwa", "connect", "claude", "-l", "-g"]).contains("--global"));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "claude", "--gate"]).unwrap(),
            CliCommand::Connect(ConnectOptions { gate: true, .. })
        ));
        assert!(matches!(
            parse(&["hakoniwa", "connect", "all", "--gate"]).unwrap(),
            CliCommand::Connect(ConnectOptions { gate: true, ref targets, .. }) if targets.len() == 5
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
            CliCommand::Hook(HookOptions {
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
            })
        );
        match parse_cli_args(args(&["hakoniwa", "hook", "--run"])).unwrap() {
            CliCommand::Hook(o) => assert!(o.from_run),
            other => panic!("unexpected {other:?}"),
        }

        // Bare `hakoniwa hook` is valid: the agent comes from the env or the harness name.
        match parse_cli_args(args(&["hakoniwa", "hook"])).unwrap() {
            CliCommand::Hook(o) => {
                assert_eq!(o.harness, Harness::Auto);
                assert_eq!(o.agent, None);
            }
            other => panic!("expected Hook, got {other:?}"),
        }

        match parse_cli_args(args(&["hakoniwa", "gate", "-a", "mina", "-s", "Deploy"])).unwrap() {
            CliCommand::Gate(o) => assert_eq!(o.summary, "Deploy"),
            other => panic!("expected Gate, got {other:?}"),
        }
        match parse_cli_args(args(&["hakoniwa", "hook", "--gate"])).unwrap() {
            CliCommand::Hook(o) => assert_eq!(o.gate, Some(std::time::Duration::from_secs(120))),
            other => panic!("expected Hook, got {other:?}"),
        }
        match parse_cli_args(args(&["hakoniwa", "hook", "--gate-timeout", "45"])).unwrap() {
            CliCommand::Hook(o) => assert_eq!(o.gate, Some(std::time::Duration::from_secs(45))),
            other => panic!("expected Hook, got {other:?}"),
        }

        // A bad flag never stops the hook: it is noted, and the rest still counts.
        let hook = |v: &[&str]| match parse_cli_args(args(v)).unwrap() {
            CliCommand::Hook(o) => o,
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
            CliCommand::Emit { wire, .. } => {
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
