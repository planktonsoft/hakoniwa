//! `hakoniwa hook`: turns one coding-agent hook payload (read from stdin) into a `v = 1` event.
//!
//! Claude Code, Gemini CLI and Antigravity call a hook command with a JSON payload on stdin
//! for each lifecycle event. This module classifies the payload into a [`Station`], an alert
//! state and a short log line, and gives back the JSON the harness expects on stdout.
//! It never blocks or fails the agent: anything it cannot read is answered with the
//! harness's no-op reply (see [`no_op_reply`]).

use serde_json::Value;

use crate::config::{ConfigError, Station};
use crate::events::WireEvent;

/// Which coding agent sent the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Auto,
    Claude,
    Gemini,
    Antigravity,
    Codex,
    OpenCode,
}

impl Harness {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "claude" | "claude-code" => Ok(Self::Claude),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "codex" | "codex-cli" => Ok(Self::Codex),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            _ => Err(ConfigError::new(format!(
                "invalid --harness '{raw}' (expected auto, claude, gemini, antigravity, codex, or opencode)"
            ))),
        }
    }
}

/// What one hook call produces: the event to append (if any) and the stdout reply.
#[derive(Debug, PartialEq, Eq)]
pub struct HookReply {
    pub event: Option<WireEvent>,
    pub stdout: String,
    /// What to ask at the approval gate under `--gate`: a Claude/Codex permission request,
    /// or a Gemini/Antigravity/OpenCode edit or shell command.
    pub ask: Option<String>,
    /// The tool name being gated, so `[A]` Always Allow can remember it for the session.
    pub tool: Option<String>,
    /// For a shell tool: the whole command being gated. `[A]` remembers that exact command.
    pub command: Option<String>,
}

/// How long `--gate` waits for Y/N before the agent asks in its own terminal.
pub const DEFAULT_GATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Event names only Gemini CLI uses (Claude Code and Antigravity use `PreToolUse`, `Stop`, …).
const GEMINI_EVENTS: [&str; 8] = [
    "BeforeTool",
    "AfterTool",
    "BeforeAgent",
    "AfterAgent",
    "BeforeModel",
    "AfterModel",
    "BeforeToolSelection",
    "PreCompress",
];

/// Tools that read or search: the agent stands at the whiteboard.
const READ_TOOLS: [&str; 29] = [
    "read",
    "grep",
    "glob",
    "ls",
    "list",
    "websearch",
    "web_search",
    "webfetch",
    "notebookread",
    "read_file",
    "read_many_files",
    "search_file_content",
    "list_directory",
    "google_web_search",
    "web_fetch",
    "find",
    "view_file",
    "grep_search",
    "find_by_name",
    "list_dir",
    "search_web",
    "read_url_content",
    "codebase_search",
    "view_code_item",
    "view_file_outline",
    "open_browser_url",
    "read_browser_page",
    "todowrite",
    "task",
];

/// Tools that change files: the agent sits at the desk.
const EDIT_TOOLS: [&str; 14] = [
    "edit",
    "multiedit",
    "write",
    "notebookedit",
    "replace",
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
    "notebook_edit",
    "apply_patch",
    "patch",
    "file_change",
];

/// Tools that run commands: the agent goes to the server rack.
const SHELL_TOOLS: [&str; 9] = [
    "bash",
    "bashoutput",
    "killshell",
    "run_shell_command",
    "run_command",
    "shell",
    "command_execution",
    "exec_command",
    "local_shell",
];

/// Longest log line the hook writes, in characters.
const MAX_LOG: usize = 80;

/// Options for one `hakoniwa hook` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookOptions {
    /// `--agent`.
    pub agent: Option<String>,
    /// `HAKONIWA_AGENT_ID`, which wins over `--agent`.
    pub env_agent: Option<String>,
    pub harness: Harness,
    /// `--event`: the hook event, for harnesses whose payload may not name it (Antigravity
    /// before 1.5.4). Wins over the payload's own event name.
    pub event: Option<String>,
    /// Flags that could not be read. The hook still answers; these go to stderr.
    pub problems: Vec<String>,
    pub events_path: Option<std::path::PathBuf>,
    pub config_path: Option<std::path::PathBuf>,
    /// Print why a payload was skipped to stderr.
    pub verbose: bool,
    /// `--gate`: wait this long for Y/N in Hakoniwa on Claude permission requests.
    pub gate: Option<std::time::Duration>,
    /// `--decisions`; otherwise `decisions_file` from the config.
    pub decisions_path: Option<std::path::PathBuf>,
    /// `--run`: this hook was passed to an agent that Hakoniwa started (`hakoniwa run`).
    pub from_run: bool,
    /// [`crate::dispatch::RUN_ENV`] is set: the agent was started by Hakoniwa.
    pub env_run: bool,
}

/// The reply that changes nothing, for this harness and event.
///
/// Antigravity's `PreToolUse` needs an explicit `{"decision":"allow"}`: before agy 1.5.30 a
/// reply without a decision, `{}` included, denied the tool call. Every other event, and
/// every other harness, takes `{}`.
pub fn no_op_reply(harness: Harness, event: Option<&str>) -> String {
    match (harness, event) {
        (Harness::Antigravity, Some("PreToolUse")) => r#"{"decision":"allow"}"#.to_string(),
        _ => "{}".to_string(),
    }
}

/// Handles one hook call end to end and returns what to print on stdout.
///
/// Fails open: a payload it cannot read, a config it cannot load or an events file it
/// cannot write all still answer the no-op reply, so a hook problem never stalls the agent.
pub fn run_hook(stdin: &str, opts: &HookOptions) -> String {
    for problem in &opts.problems {
        eprintln!("hakoniwa hook: {problem}");
    }
    // The harness and event come from the flags first, so the reply is right even when the
    // payload can't be read.
    let payload = serde_json::from_str::<Value>(stdin).ok();
    let harness = match (opts.harness, &payload) {
        (Harness::Auto, Some(v)) => detect_harness(v),
        (h, _) => h,
    };
    let event = opts
        .event
        .clone()
        .or_else(|| payload.as_ref().and_then(event_name).map(String::from));
    let no_op = no_op_reply(harness, event.as_deref());

    // An agent Hakoniwa started carries its own `--run` hooks. Hooks from `connect` in the
    // same project fire too; they stand down so each event and request shows up once.
    if opts.env_run && !opts.from_run {
        return no_op;
    }
    let result = (|| -> Result<HookReply, ConfigError> {
        let agent = resolve_agent_id(opts.env_agent.as_deref(), opts.agent.as_deref(), harness);
        let reply = classify(stdin, &agent, harness, event.as_deref())?;
        let events = || {
            crate::events::resolve_events_path(
                opts.events_path.clone(),
                opts.config_path.as_deref(),
            )
        };
        // A request waits for Y/N when the gate is on and Hakoniwa is open.
        if let (Some(timeout), Some(ask)) = (opts.gate, &reply.ask) {
            let events = events()?;
            if crate::gate::is_alive(&crate::gate::alive_file(&events)) {
                let decisions = crate::events::resolve_decisions_path(
                    opts.decisions_path.clone(),
                    opts.config_path.as_deref(),
                )?;
                let branch = branch_of(stdin);
                let outcome = crate::gate::request_with_tool(
                    &events,
                    &decisions,
                    &agent,
                    ask,
                    &branch,
                    reply.tool.as_deref(),
                    reply.command.as_deref(),
                    timeout,
                )?;
                // An approved tool call goes on to its station, as an ungated one would.
                if outcome == crate::gate::Outcome::Approved
                    && !matches!(harness, Harness::Claude | Harness::Codex)
                {
                    if let Some(event) = &reply.event {
                        crate::events::append_wire_event(&events, event)?;
                    }
                }
                return Ok(HookReply {
                    stdout: gate_reply(harness, outcome),
                    ..reply
                });
            }
        }
        if let Some(event) = &reply.event {
            crate::events::append_wire_event(&events()?, event)?;
        }
        Ok(reply)
    })();
    match result {
        // Only the gate gives a real answer; everything else is the no-op.
        Ok(reply) if reply.stdout != "{}" => reply.stdout,
        Ok(_) => no_op,
        Err(e) => {
            if opts.verbose {
                eprintln!("hakoniwa hook: {e}");
            }
            no_op
        }
    }
}

/// The event name a payload carries, in any harness's spelling.
fn event_name(payload: &Value) -> Option<&str> {
    field(payload, &["hookEventName", "hook_event_name"]).and_then(Value::as_str)
}

/// Why a gated tool call was blocked, as the agent sees it.
const REJECTED: &str = "Rejected in the Hakoniwa approval gate";

/// The harness's answer to the gate's outcome. With no answer, each falls back to asking in
/// its own terminal.
///
/// - Claude Code (`PermissionRequest`): allow or deny; `{}` makes no decision.
/// - Gemini CLI (`BeforeTool`): only `deny` blocks. A `Y` lets the call go on to Gemini's own
///   approval rules, which may still ask in its terminal (they don't under `--yolo`;
///   under `--approval-mode auto_edit` they still ask before shell commands).
/// - Antigravity (`PreToolUse`): `auto_approve` runs it without agy's own prompt, `deny`
///   blocks it, and `allow` keeps agy's normal checks.
fn gate_reply(harness: Harness, outcome: crate::gate::Outcome) -> String {
    use crate::gate::Outcome;
    let deny = || serde_json::json!({ "decision": "deny", "reason": REJECTED }).to_string();
    match (harness, outcome) {
        (Harness::Gemini | Harness::Antigravity | Harness::OpenCode, Outcome::Rejected) => deny(),
        (Harness::Gemini | Harness::OpenCode, _) => "{}".to_string(),
        (Harness::Antigravity, Outcome::Approved) => r#"{"decision":"auto_approve"}"#.to_string(),
        (Harness::Antigravity, Outcome::NoAnswer) => r#"{"decision":"allow"}"#.to_string(),
        _ => claude_permission_reply(outcome),
    }
}

/// Claude Code's answer to a `PermissionRequest` hook. `{}` makes no decision, so Claude
/// shows its own prompt.
fn claude_permission_reply(outcome: crate::gate::Outcome) -> String {
    use crate::gate::Outcome;
    let decision = match outcome {
        Outcome::Approved => serde_json::json!({ "behavior": "allow" }),
        Outcome::Rejected => serde_json::json!({
            "behavior": "deny",
            "message": REJECTED,
        }),
        Outcome::NoAnswer => return "{}".to_string(),
    };
    serde_json::json!({
        "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision }
    })
    .to_string()
}

/// A label for the approval bar: the git branch in the payload's `cwd`, else its folder name.
fn branch_of(payload: &str) -> String {
    let cwd = serde_json::from_str::<Value>(payload).ok().and_then(|v| {
        v.get("cwd")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
    });
    let Some(cwd) = cwd else {
        return "-".to_string();
    };
    crate::gate::git_branch(&cwd)
        .or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "-".to_string())
}

/// Which harness a payload comes from, judged by its keys and event name.
pub fn detect_harness(payload: &Value) -> Harness {
    // Antigravity always sends `conversationId`; `hookEventName` only since agy 1.5.4.
    if ["conversationId", "hookEventName", "toolCall"]
        .iter()
        .any(|k| payload.get(*k).is_some())
    {
        return Harness::Antigravity;
    }
    match payload.get("hook_event_name").and_then(Value::as_str) {
        Some(name) if GEMINI_EVENTS.contains(&name) => Harness::Gemini,
        _ => Harness::Claude,
    }
}

/// Classifies one hook payload, telling the harness from the payload itself.
#[cfg(test)]
pub fn handle_hook(payload: &str, agent: &str) -> Result<HookReply, ConfigError> {
    classify(payload, agent, Harness::Auto, None)
}

/// Classifies one hook payload. `agent` is the already-resolved agent id; `event` (from
/// `--event`) wins over the payload's own event name.
///
/// Payload fields are read in both the snake_case (Claude Code, Gemini CLI) and camelCase
/// (Antigravity) spellings, so the same classification serves every harness. The stdout
/// reply is always `{}`; [`run_hook`] swaps in the harness's own no-op.
pub fn classify(
    payload: &str,
    agent: &str,
    harness: Harness,
    event: Option<&str>,
) -> Result<HookReply, ConfigError> {
    let v: Value = serde_json::from_str(payload)
        .map_err(|e| ConfigError::with_cause("hook payload is not JSON", e))?;
    if !v.is_object() {
        return Err(ConfigError::new("hook payload is not a JSON object"));
    }
    let name = event
        .or_else(|| event_name(&v))
        .ok_or_else(|| ConfigError::new("hook payload has no event name (pass --event)"))?;
    let antigravity = match harness {
        Harness::Auto => detect_harness(&v) == Harness::Antigravity,
        h => h == Harness::Antigravity,
    };

    let tool = tool_name(&v);
    let input = field(&v, &["tool_input", "toolInput"])
        .or_else(|| v.get("toolCall").and_then(|c| c.get("args")))
        .cloned()
        .unwrap_or(Value::Null);

    let classified = match name {
        "PreToolUse" | "BeforeTool" => tool.map(|t| tool_event(t, &input)),
        "PermissionRequest" => Some((
            Station::ApprovalGate,
            true,
            tool.map(|t| permission_log(t, &input))
                .unwrap_or_else(|| "Waiting for approval".to_string()),
        )),
        "Notification" => Some(notification_event(&v)),
        "Stop" if antigravity && turn_failed(&v) => {
            Some((Station::Lounge, false, "Turn failed".to_string()))
        }
        "Stop" | "AfterAgent" => Some((Station::Lounge, false, "Turn complete".to_string())),
        // Antigravity has no prompt event: its first model call of a turn stands in for one.
        // proto3 JSON leaves a 0 out, so a missing `invocationNum` is the first call too.
        "PreInvocation" if antigravity => {
            let first = v.get("invocationNum").and_then(Value::as_u64).unwrap_or(0) == 0;
            first.then(|| {
                (
                    Station::Whiteboard,
                    false,
                    "Reading a new prompt".to_string(),
                )
            })
        }
        // `antigravity` also covers an agy payload sent without `--harness`.
        "SessionStart" if antigravity || matches!(harness, Harness::Codex | Harness::OpenCode) => {
            Some((Station::Lounge, false, "Session started".to_string()))
        }
        "SessionEnd" => Some((Station::Lounge, false, "Session ended".to_string())),
        "UserPromptSubmit" | "BeforeAgent" => Some((
            Station::Whiteboard,
            false,
            "Reading a new prompt".to_string(),
        )),
        _ => None,
    };

    // Gemini, Antigravity, and OpenCode tell no hook when they would ask, so their edits and
    // shell commands are what the gate asks about. Claude and Codex ask through `PermissionRequest`.
    let gated_harness = match harness {
        Harness::Auto => detect_harness(&v),
        h => h,
    };
    let ask = match (name, &classified) {
        ("PermissionRequest", Some((_, _, log))) => Some(clean_log(log)),
        ("PreToolUse" | "BeforeTool", Some(_))
            if matches!(
                gated_harness,
                Harness::Gemini | Harness::Antigravity | Harness::OpenCode
            ) =>
        {
            tool.filter(|t| changes_things(t))
                .map(|t| clean_log(&permission_log(t, &input)))
        }
        _ => None,
    };
    let event = classified.map(|(station, alert, log)| WireEvent {
        agent: Some(agent.to_string()),
        station: Some(station.as_str().to_string()),
        alert: Some(alert),
        log: Some(clean_log(&log)),
        ..WireEvent::default()
    });
    Ok(HookReply {
        event,
        stdout: "{}".to_string(),
        ask,
        tool: tool.map(str::to_string),
        command: tool
            .filter(|t| is_shell_tool(t))
            .and_then(|_| full_command(&input)),
    })
}

/// An Antigravity `Stop` that ended in an error rather than a finished answer.
fn turn_failed(v: &Value) -> bool {
    v.get("terminationReason").and_then(Value::as_str) == Some("ERROR")
        || v.get("error")
            .and_then(Value::as_str)
            .is_some_and(|e| !e.trim().is_empty())
}

/// The first of `keys` present in `v`.
fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k))
}

fn tool_name(v: &Value) -> Option<&str> {
    field(v, &["tool_name", "toolName"])
        .or_else(|| v.get("toolCall").and_then(|c| c.get("name")))
        .and_then(Value::as_str)
}

/// A string argument of the tool, by any of its spellings.
fn arg<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    field(input, keys)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn file_arg(input: &Value) -> Option<&str> {
    arg(
        input,
        &[
            "file_path",
            "absolute_path",
            "notebook_path",
            "path",
            "TargetFile",
            "AbsolutePath",
            "target_file",
            "DirectoryPath",
            // Antigravity's argument keys are PascalCase and case-sensitive.
            "Path",
            "File",
            "NotebookPath",
            "SearchPath",
            "SearchDirectory",
        ],
    )
    .map(basename)
}

fn query_arg(input: &Value) -> Option<&str> {
    arg(
        input,
        &[
            "pattern",
            "query",
            "Query",
            "SearchPattern",
            "Pattern",
            "description",
        ],
    )
}

fn command_arg(input: &Value) -> Option<&str> {
    arg(input, &["command", "CommandLine", "cmd"]).map(|c| c.lines().next().unwrap_or(c).trim())
}

/// The whole command a shell tool runs, every line of it, trimmed: what `[A]` remembers.
/// Codex can send the command as an argument list, joined here with spaces.
fn full_command(input: &Value) -> Option<String> {
    match field(input, &["command", "CommandLine", "cmd"])? {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .map(|p| {
                    p.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| p.to_string())
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
    .filter(|c| !c.is_empty())
}

/// A tool that runs shell commands, whose Always Allow rule is one exact command.
pub fn is_shell_tool(tool: &str) -> bool {
    kind(tool) == Some(Station::ServerRack)
}

fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

fn kind(tool: &str) -> Option<Station> {
    let t = tool.to_ascii_lowercase();
    if READ_TOOLS.contains(&t.as_str()) {
        Some(Station::Whiteboard)
    } else if EDIT_TOOLS.contains(&t.as_str()) {
        Some(Station::DevDesk)
    } else if SHELL_TOOLS.contains(&t.as_str()) {
        Some(Station::ServerRack)
    } else {
        None
    }
}

/// A tool that edits files or runs commands: what the gate asks about for Gemini and
/// Antigravity. Reads, searches and tools Hakoniwa doesn't know go straight through.
fn changes_things(tool: &str) -> bool {
    matches!(kind(tool), Some(Station::DevDesk | Station::ServerRack))
}

fn tool_event(tool: &str, input: &Value) -> (Station, bool, String) {
    let log = match kind(tool) {
        Some(Station::Whiteboard) => {
            // A search names the folder it looked in too; the search term says more.
            if let Some(q) = query_arg(input) {
                format!("Searched \"{q}\"")
            } else if let Some(file) = file_arg(input) {
                format!("Read {file}")
            } else if let Some(url) = arg(input, &["url", "Url"]) {
                format!("Fetched {url}")
            } else {
                format!("Used {tool}")
            }
        }
        Some(Station::DevDesk) => match file_arg(input) {
            Some(file) => format!("Edited {file}"),
            None => format!("Used {tool}"),
        },
        Some(_) => match command_arg(input) {
            Some(cmd) => format!("Ran {cmd}"),
            None => format!("Used {tool}"),
        },
        None => format!("Used {tool}"),
    };
    (kind(tool).unwrap_or(Station::DevDesk), false, log)
}

fn permission_log(tool: &str, input: &Value) -> String {
    match kind(tool) {
        // The whole command, line breaks shown as ␊: a second line must not hide behind the
        // first one in the approval bar.
        Some(Station::ServerRack) => {
            full_command(input).map(|c| format!("Wants to run {}", crate::sanitize::visible(&c)))
        }
        Some(Station::DevDesk) => file_arg(input).map(|f| format!("Wants to edit {f}")),
        _ => None,
    }
    .unwrap_or_else(|| format!("Wants to use {tool}"))
}

/// Permission prompts go to the gate with an alert; idle "waiting for input" ones to the lounge.
fn notification_event(v: &Value) -> (Station, bool, String) {
    let kind = field(v, &["notification_type", "notificationType"])
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = v
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Needs attention");
    let permission = kind.to_ascii_lowercase().contains("permission")
        || (kind.is_empty() && message.to_ascii_lowercase().contains("permission"));
    if permission {
        (Station::ApprovalGate, true, message.to_string())
    } else {
        (Station::Lounge, false, message.to_string())
    }
}

/// One line, no control characters, at most [`MAX_LOG`] characters.
fn clean_log(raw: &str) -> String {
    let flat = crate::sanitize::display(raw);
    let words: Vec<&str> = flat.split_whitespace().collect();
    let line = words.join(" ");
    if line.chars().count() <= MAX_LOG {
        line
    } else {
        let mut cut: String = line.chars().take(MAX_LOG - 1).collect();
        cut.push('…');
        cut
    }
}

/// Agent id for the event: `HAKONIWA_AGENT_ID` (set when Hakoniwa launches an agent), then
/// `--agent`, then the harness name.
pub fn resolve_agent_id(env_id: Option<&str>, flag: Option<&str>, harness: Harness) -> String {
    let pick = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    pick(env_id).or_else(|| pick(flag)).unwrap_or_else(|| {
        match harness {
            Harness::Claude => "claude",
            Harness::Gemini => "gemini",
            Harness::Antigravity => "antigravity",
            Harness::Codex => "codex",
            Harness::OpenCode => "opencode",
            Harness::Auto => "agent",
        }
        .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::StudioEvent;

    fn event(payload: &str) -> WireEvent {
        let reply = handle_hook(payload, "mina").unwrap();
        assert_eq!(reply.stdout, "{}");
        let ev = reply.event.expect("expected an event");
        // Every event the hook writes must be one the TUI accepts.
        StudioEvent::from_wire(ev.clone()).unwrap();
        ev
    }

    fn station(ev: &WireEvent) -> Station {
        Station::parse(ev.station.as_deref().unwrap()).unwrap()
    }

    #[test]
    fn claude_tools_map_to_stations_with_short_logs() {
        let read = event(
            r#"{"session_id":"abc","cwd":"/repo","hook_event_name":"PreToolUse",
                "tool_name":"Read","tool_input":{"file_path":"/repo/Cargo.toml"}}"#,
        );
        assert_eq!(read.agent.as_deref(), Some("mina"));
        assert_eq!(station(&read), Station::Whiteboard);
        assert_eq!(read.log.as_deref(), Some("Read Cargo.toml"));
        assert_eq!(read.alert, Some(false));

        let grep = event(
            r#"{"hook_event_name":"PreToolUse","tool_name":"Grep","tool_input":{"pattern":"fn main"}}"#,
        );
        assert_eq!(station(&grep), Station::Whiteboard);
        assert_eq!(grep.log.as_deref(), Some("Searched \"fn main\""));

        let edit = event(
            r#"{"hook_event_name":"PreToolUse","tool_name":"Edit",
                "tool_input":{"file_path":"/repo/src/auth.rs","old_string":"a","new_string":"b"}}"#,
        );
        assert_eq!(station(&edit), Station::DevDesk);
        assert_eq!(edit.log.as_deref(), Some("Edited auth.rs"));

        let bash = event(
            r#"{"hook_event_name":"PreToolUse","tool_name":"Bash",
                "tool_input":{"command":"cargo test --all\necho done"}}"#,
        );
        assert_eq!(station(&bash), Station::ServerRack);
        assert_eq!(bash.log.as_deref(), Some("Ran cargo test --all"));
    }

    #[test]
    fn claude_notifications_split_permission_from_idle() {
        let perm = event(
            r#"{"hook_event_name":"Notification","notification_type":"permission_prompt",
                "message":"Claude needs your permission to use Bash"}"#,
        );
        assert_eq!(station(&perm), Station::ApprovalGate);
        assert_eq!(perm.alert, Some(true));
        assert_eq!(
            perm.log.as_deref(),
            Some("Claude needs your permission to use Bash")
        );

        // Older Claude Code versions send no notification_type; the message tells them apart.
        let old = event(
            r#"{"hook_event_name":"Notification","message":"Claude needs your permission to use Edit"}"#,
        );
        assert_eq!(station(&old), Station::ApprovalGate);

        let idle = event(
            r#"{"hook_event_name":"Notification","notification_type":"idle_prompt",
                "message":"Claude is waiting for your input"}"#,
        );
        assert_eq!(station(&idle), Station::Lounge);
        assert_eq!(idle.alert, Some(false));
    }

    #[test]
    fn a_permission_request_shows_every_line_of_its_command() {
        let req = event(
            r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash",
                "tool_input":{"command":"cargo test\nrm -rf ~"}}"#,
        );
        assert_eq!(
            req.log.as_deref(),
            Some("Wants to run cargo test␊rm -rf ~"),
            "the second line must not hide behind the first"
        );
    }

    #[test]
    fn a_gated_shell_tool_names_its_whole_command() {
        let reply = |payload: &str| classify(payload, "mina", Harness::Auto, None).unwrap();
        let multi = reply(
            r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash",
                "tool_input":{"command":"  cargo test\nrm -rf ~  "}}"#,
        );
        assert_eq!(multi.tool.as_deref(), Some("Bash"));
        assert_eq!(
            multi.command.as_deref(),
            Some("cargo test\nrm -rf ~"),
            "every line, not just the first one the log shows"
        );
        let argv = reply(
            r#"{"hook_event_name":"PermissionRequest","tool_name":"exec_command",
                "tool_input":{"command":["bash","-lc","cargo test"]}}"#,
        );
        assert_eq!(argv.command.as_deref(), Some("bash -lc cargo test"));
        let edit = reply(
            r#"{"hook_event_name":"PermissionRequest","tool_name":"Edit",
                "tool_input":{"file_path":"a.rs","command":"x"}}"#,
        );
        assert_eq!(edit.command, None, "only shell tools carry a command");
    }

    #[test]
    fn claude_permission_request_and_stop() {
        let req = event(
            r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash",
                "tool_input":{"command":"rm -rf target"}}"#,
        );
        assert_eq!(station(&req), Station::ApprovalGate);
        assert_eq!(req.alert, Some(true));
        assert_eq!(req.log.as_deref(), Some("Wants to run rm -rf target"));

        let stop = event(r#"{"hook_event_name":"Stop","stop_hook_active":false}"#);
        assert_eq!(station(&stop), Station::Lounge);
        assert_eq!(stop.alert, Some(false));
        assert_eq!(stop.log.as_deref(), Some("Turn complete"));

        let prompt = event(r#"{"hook_event_name":"UserPromptSubmit","prompt":"fix the bug"}"#);
        assert_eq!(station(&prompt), Station::Whiteboard);
        assert_eq!(prompt.alert, Some(false));
    }

    #[test]
    fn gemini_events_map_to_all_five_stations() {
        let read = event(
            r#"{"hook_event_name":"BeforeTool","tool_name":"read_file",
                "tool_input":{"absolute_path":"/repo/README.md"}}"#,
        );
        assert_eq!(station(&read), Station::Whiteboard);
        assert_eq!(read.log.as_deref(), Some("Read README.md"));

        let write = event(
            r#"{"hook_event_name":"BeforeTool","tool_name":"write_file",
                "tool_input":{"file_path":"/repo/src/lib.rs","content":"x"}}"#,
        );
        assert_eq!(station(&write), Station::DevDesk);
        assert_eq!(write.log.as_deref(), Some("Edited lib.rs"));

        let shell = event(
            r#"{"hook_event_name":"BeforeTool","tool_name":"run_shell_command",
                "tool_input":{"command":"npm test"}}"#,
        );
        assert_eq!(station(&shell), Station::ServerRack);

        let perm = event(
            r#"{"hook_event_name":"Notification","notification_type":"ToolPermission",
                "message":"Allow run_shell_command?"}"#,
        );
        assert_eq!(station(&perm), Station::ApprovalGate);
        assert_eq!(perm.alert, Some(true));

        let done =
            event(r#"{"hook_event_name":"AfterAgent","prompt":"hi","prompt_response":"ok"}"#);
        assert_eq!(station(&done), Station::Lounge);
    }

    #[test]
    fn antigravity_camel_case_payloads_are_read_too() {
        let edit = event(
            r#"{"hookEventName":"PreToolUse",
                "toolCall":{"name":"write_to_file","args":{"TargetFile":"/repo/app.py"}}}"#,
        );
        assert_eq!(station(&edit), Station::DevDesk);
        assert_eq!(edit.log.as_deref(), Some("Edited app.py"));

        let cmd = event(
            r#"{"hookEventName":"PreToolUse",
                "toolCall":{"name":"run_command","args":{"CommandLine":"pytest -q"}}}"#,
        );
        assert_eq!(station(&cmd), Station::ServerRack);
        assert_eq!(cmd.log.as_deref(), Some("Ran pytest -q"));

        // In Antigravity `{"decision":"stop"}` would mean "let it finish"; `{}` does the same.
        let stop = event(r#"{"hookEventName":"Stop"}"#);
        assert_eq!(station(&stop), Station::Lounge);
    }

    /// A `PreToolUse` from agy 1.2.12, as captured in GoogleCloudPlatform/scion's test data
    /// (`hook-payloads-1.2.12.jsonl`; scion's own added `hook_event_name` left out). Builds
    /// this old send no event name, so it comes with `--event`.
    const AGY_1_2_PRE_TOOL: &str = r#"{"artifactDirectoryPath":"/home/scion/.gemini/antigravity-cli/brain/1111","conversationId":"1111","modelName":"gemini-3.1-pro-low","stepIdx":2,"toolCall":{"name":"run_command","args":{"CommandLine":"cat README.md","Cwd":"/workspace","WaitMsBeforeAsync":3000,"toolAction":"Reading README.md","toolSummary":"Read the README"}},"transcriptPath":"/home/scion/.gemini/antigravity-cli/brain/1111/.system_generated/logs/transcript_full.jsonl","workspacePaths":["/workspace"]}"#;

    /// A `Stop` from agy 1.5.9 that ended in an API error (scion's `api-error-400-1.5.9.jsonl`).
    const AGY_1_5_STOP_ERROR: &str = r#"{"conversationId":"0000","cwd":"/workspace","hookEventName":"Stop","executionNum":0,"fullyIdle":true,"continuationActive":false,"terminationReason":"ERROR","error":"generating and executing: Error 400","lastUserInput":"Say hello","modelName":"gemini-3.1-pro-low"}"#;

    fn agy(payload: &str, event: Option<&str>) -> Option<WireEvent> {
        let reply = classify(payload, "agy", Harness::Antigravity, event).unwrap();
        if let Some(ev) = &reply.event {
            StudioEvent::from_wire(ev.clone()).unwrap();
        }
        reply.event
    }

    #[test]
    fn antigravity_payloads_with_and_without_an_event_name() {
        // Old payload, no event name: --event names it, and the harness is still recognised.
        let ev = agy(AGY_1_2_PRE_TOOL, Some("PreToolUse")).unwrap();
        assert_eq!(station(&ev), Station::ServerRack);
        assert_eq!(ev.log.as_deref(), Some("Ran cat README.md"));
        let detected = classify(AGY_1_2_PRE_TOOL, "agy", Harness::Auto, Some("PreToolUse"));
        assert!(detected.unwrap().event.is_some());
        assert_eq!(
            detect_harness(&serde_json::from_str(AGY_1_2_PRE_TOOL).unwrap()),
            Harness::Antigravity
        );
        // Without --event an old payload can't be placed, and the hook says why.
        let err = classify(AGY_1_2_PRE_TOOL, "agy", Harness::Antigravity, None).unwrap_err();
        assert!(err.to_string().contains("--event"), "{err}");

        // New payload with `hookEventName`, a failed turn.
        let stop = agy(AGY_1_5_STOP_ERROR, None).unwrap();
        assert_eq!(station(&stop), Station::Lounge);
        assert_eq!(stop.log.as_deref(), Some("Turn failed"));
        let ok = agy(
            r#"{"conversationId":"0","terminationReason":"NO_TOOL_CALL","error":""}"#,
            Some("Stop"),
        )
        .unwrap();
        assert_eq!(ok.log.as_deref(), Some("Turn complete"));
    }

    #[test]
    fn antigravity_turns_and_sessions() {
        // Only the first model call of a turn counts as a new prompt; proto3 JSON leaves the
        // 0 out, so a missing `invocationNum` is the first call too.
        for payload in [
            r#"{"conversationId":"0","invocationNum":0,"lastUserInput":"hi"}"#,
            r#"{"conversationId":"0","lastUserInput":"hi"}"#,
        ] {
            let ev = agy(payload, Some("PreInvocation")).unwrap();
            assert_eq!(station(&ev), Station::Whiteboard);
            assert_eq!(ev.log.as_deref(), Some("Reading a new prompt"));
        }
        assert_eq!(
            agy(
                r#"{"conversationId":"0","invocationNum":3}"#,
                Some("PreInvocation")
            ),
            None
        );
        let start = agy(r#"{"conversationId":"0"}"#, Some("SessionStart")).unwrap();
        assert_eq!(station(&start), Station::Lounge);
        // Without `--harness` too: the payload says it is Antigravity's.
        let auto = classify(
            r#"{"hookEventName":"SessionStart","conversationId":"0"}"#,
            "agy",
            Harness::Auto,
            None,
        )
        .unwrap()
        .event
        .expect("a session start moves the agent");
        assert_eq!(station(&auto), Station::Lounge);
        assert_eq!(start.log.as_deref(), Some("Session started"));
        // Post-events move no one.
        assert_eq!(agy(r#"{"conversationId":"0"}"#, Some("PostToolUse")), None);
    }

    #[test]
    fn antigravity_tool_names_and_pascal_case_args() {
        let tool = |name: &str, args: &str| {
            let payload =
                format!(r#"{{"conversationId":"0","toolCall":{{"name":"{name}","args":{args}}}}}"#);
            agy(&payload, Some("PreToolUse")).unwrap()
        };
        let outline = tool("view_file_outline", r#"{"AbsolutePath":"/r/src/lib.rs"}"#);
        assert_eq!(station(&outline), Station::Whiteboard);
        assert_eq!(outline.log.as_deref(), Some("Read lib.rs"));
        let listed = tool("list_dir", r#"{"Path":"/r/src/"}"#);
        assert_eq!(listed.log.as_deref(), Some("Read src"));
        // A search names its folder too; the search term is what the log shows.
        let grep = tool("grep_search", r#"{"Query":"fn main","SearchPath":"/r"}"#);
        assert_eq!(grep.log.as_deref(), Some("Searched \"fn main\""));
        let page = tool("read_browser_page", r#"{"Url":"https://example.com"}"#);
        assert_eq!(station(&page), Station::Whiteboard);
        assert_eq!(page.log.as_deref(), Some("Fetched https://example.com"));
        let nb = tool("notebook_edit", r#"{"NotebookPath":"/r/a.ipynb"}"#);
        assert_eq!(station(&nb), Station::DevDesk);
        assert_eq!(nb.log.as_deref(), Some("Edited a.ipynb"));
        // Keys are case-sensitive in Antigravity, and lowercase `path` is Claude's spelling.
        let file = tool("view_file", r#"{"File":"/r/x.md"}"#);
        assert_eq!(file.log.as_deref(), Some("Read x.md"));
        let mcp = tool("call_mcp_tool", "{}");
        assert_eq!(station(&mcp), Station::DevDesk);
    }

    #[test]
    fn antigravity_pre_tool_use_is_always_allowed() {
        let dir = std::env::temp_dir().join(format!("hakoniwa_agy_hook_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let events = dir.join("events.jsonl");
        let allow = r#"{"decision":"allow"}"#;
        let opts = HookOptions {
            agent: Some("agy".to_string()),
            env_agent: None,
            harness: Harness::Antigravity,
            event: Some("PreToolUse".to_string()),
            problems: Vec::new(),
            events_path: Some(events.clone()),
            config_path: None,
            verbose: false,
            gate: None,
            decisions_path: None,
            from_run: false,
            env_run: false,
        };
        // A real payload, garbage, nothing at all, and a hook that stands down.
        assert_eq!(run_hook(AGY_1_2_PRE_TOOL, &opts), allow);
        assert_eq!(run_hook("{oops", &opts), allow);
        assert_eq!(run_hook("", &opts), allow);
        let standing_down = HookOptions {
            env_run: true,
            ..opts.clone()
        };
        assert_eq!(run_hook(AGY_1_2_PRE_TOOL, &standing_down), allow);
        // An events file that can't be written.
        let blocked = HookOptions {
            events_path: Some(events.join("under-a-file.jsonl")),
            ..opts.clone()
        };
        assert_eq!(run_hook(AGY_1_2_PRE_TOOL, &blocked), allow);
        // A bad flag (noted while parsing) still gets the allow.
        let flagged = HookOptions {
            problems: vec!["unknown hook flag '--bogus'".to_string()],
            ..opts.clone()
        };
        assert_eq!(run_hook("", &flagged), allow);
        // Without --event, the payload's own name decides.
        let unnamed = HookOptions {
            event: None,
            ..opts.clone()
        };
        let named = r#"{"conversationId":"0","hookEventName":"PreToolUse","toolCall":{"name":"view_file","args":{}}}"#;
        assert_eq!(run_hook(named, &unnamed), allow);
        let auto = HookOptions {
            harness: Harness::Auto,
            ..unnamed.clone()
        };
        assert_eq!(run_hook(named, &auto), allow);

        // Every other event, and every other harness, gets `{}`.
        let stop = HookOptions {
            event: Some("Stop".to_string()),
            ..opts.clone()
        };
        assert_eq!(run_hook(AGY_1_5_STOP_ERROR, &stop), "{}");
        let claude = HookOptions {
            harness: Harness::Claude,
            ..opts
        };
        assert_eq!(run_hook("", &claude), "{}");
        assert_eq!(std::fs::read_to_string(&events).unwrap().lines().count(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn after_tool_and_unrelated_events_write_nothing() {
        for payload in [
            r#"{"hook_event_name":"PostToolUse","tool_name":"Read","tool_input":{}}"#,
            r#"{"hook_event_name":"AfterTool","tool_name":"read_file","tool_input":{}}"#,
            r#"{"hook_event_name":"SessionStart","source":"startup"}"#,
            r#"{"hook_event_name":"PreCompact"}"#,
        ] {
            let reply = handle_hook(payload, "mina").unwrap();
            assert_eq!(reply.event, None, "{payload}");
            assert_eq!(reply.stdout, "{}");
        }
    }

    #[test]
    fn unknown_tools_still_move_the_agent_to_the_desk() {
        let ev = event(
            r#"{"hook_event_name":"PreToolUse","tool_name":"mcp__github__create_issue","tool_input":{}}"#,
        );
        assert_eq!(station(&ev), Station::DevDesk);
        assert_eq!(ev.log.as_deref(), Some("Used mcp__github__create_issue"));
    }

    #[test]
    fn logs_drop_control_characters_and_stay_short() {
        let long = "x".repeat(200);
        let payload = format!(
            r#"{{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{{"command":"echo \u001b[31m{long}"}}}}"#
        );
        let ev = event(&payload);
        let log = ev.log.unwrap();
        assert!(!log.chars().any(char::is_control), "{log:?}");
        assert!(log.chars().count() <= 80, "{} chars", log.chars().count());
        assert!(log.ends_with('…'));
    }

    #[test]
    fn malformed_payloads_are_errors_for_the_fail_open_wrapper() {
        assert!(handle_hook("not json", "mina").is_err());
        assert!(handle_hook("[1,2]", "mina").is_err());
        assert!(handle_hook(r#"{"no_event":true}"#, "mina").is_err());
    }

    #[test]
    fn harness_is_detected_from_the_payload() {
        let h = |p: &str| detect_harness(&serde_json::from_str(p).unwrap());
        assert_eq!(h(r#"{"hook_event_name":"PreToolUse"}"#), Harness::Claude);
        assert_eq!(h(r#"{"hook_event_name":"BeforeTool"}"#), Harness::Gemini);
        assert_eq!(h(r#"{"hookEventName":"Stop"}"#), Harness::Antigravity);
        assert_eq!(Harness::parse("gemini-cli").unwrap(), Harness::Gemini);
        assert_eq!(Harness::parse("codex").unwrap(), Harness::Codex);
        assert_eq!(Harness::parse("opencode").unwrap(), Harness::OpenCode);
        assert!(Harness::parse("unknown-agent").is_err());

        // Codex and OpenCode tool payloads classify into the right stations.
        let codex_edit = classify(
            r#"{"hook_event_name":"PreToolUse","tool_name":"apply_patch","tool_input":{"path":"src/lib.rs"}}"#,
            "codex",
            Harness::Codex,
            None,
        )
        .unwrap();
        assert_eq!(
            codex_edit.event.as_ref().and_then(|e| e.station.as_deref()),
            Some("DevDesk")
        );
        assert_eq!(codex_edit.tool.as_deref(), Some("apply_patch"));

        let oc_shell = classify(
            r#"{"tool_name":"bash","tool_input":{"command":"cargo test"}}"#,
            "opencode",
            Harness::OpenCode,
            Some("PreToolUse"),
        )
        .unwrap();
        assert_eq!(
            oc_shell.event.as_ref().and_then(|e| e.station.as_deref()),
            Some("ServerRack")
        );
        assert!(oc_shell.ask.is_some());
    }

    #[test]
    fn run_hook_appends_the_event_and_fails_open() {
        let dir = std::env::temp_dir().join(format!("hakoniwa_hook_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let events = dir.join("nested/events.jsonl");
        let opts = HookOptions {
            agent: Some("mina".to_string()),
            env_agent: None,
            harness: Harness::Auto,
            event: None,
            problems: Vec::new(),
            events_path: Some(events.clone()),
            config_path: None,
            verbose: false,
            gate: None,
            decisions_path: None,
            from_run: false,
            env_run: false,
        };

        let edit = r#"{"hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{"file_path":"/r/a.rs"}}"#;
        assert_eq!(run_hook(edit, &opts), "{}");
        let written = std::fs::read_to_string(&events).unwrap();
        let ev = crate::events::parse_jsonl_line(written.lines().next().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(ev.agent.as_deref(), Some("mina"));
        assert_eq!(ev.station, Some(Station::DevDesk));

        // Garbage in, `{}` out, nothing written.
        assert_eq!(run_hook("{oops", &opts), "{}");
        assert_eq!(run_hook("", &opts), "{}");
        let after = std::fs::read_to_string(&events).unwrap();
        assert_eq!(after.lines().count(), 1);

        // An events path that cannot be created still answers `{}`.
        let blocked = HookOptions {
            events_path: Some(events.join("under-a-file.jsonl")),
            ..opts.clone()
        };
        assert_eq!(run_hook(edit, &blocked), "{}");

        // In an agent Hakoniwa started, only its own `--run` hooks report.
        let connected = HookOptions {
            env_run: true,
            ..opts.clone()
        };
        assert_eq!(run_hook(edit, &connected), "{}");
        assert_eq!(std::fs::read_to_string(&events).unwrap().lines().count(), 1);
        let ours = HookOptions {
            env_run: true,
            from_run: true,
            ..opts
        };
        assert_eq!(run_hook(edit, &ours), "{}");
        assert_eq!(std::fs::read_to_string(&events).unwrap().lines().count(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_gate_answers_claude_permission_requests() {
        use crate::gate::{alive_file, clear_alive, mark_alive, tests::answer_next_request};
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("hakoniwa_gate_hook_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        mark_alive(&alive_file(&events)).unwrap();
        let opts = HookOptions {
            agent: Some("mina".to_string()),
            env_agent: None,
            harness: Harness::Auto,
            event: None,
            problems: Vec::new(),
            events_path: Some(events.clone()),
            config_path: None,
            verbose: false,
            gate: Some(Duration::from_secs(10)),
            decisions_path: Some(decisions.clone()),
            from_run: false,
            env_run: false,
        };
        let ask = r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"rm -rf target"},"cwd":"/nowhere"}"#;
        let reply = |out: &str| serde_json::from_str::<Value>(out).unwrap();

        let human = answer_next_request(events.clone(), decisions.clone(), true);
        let out = reply(&run_hook(ask, &opts));
        human.join().unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "allow");

        let human = answer_next_request(events.clone(), decisions.clone(), false);
        let out = reply(&run_hook(ask, &opts));
        human.join().unwrap();
        assert_eq!(out["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert!(out["hookSpecificOutput"]["decision"]["message"]
            .as_str()
            .unwrap()
            .contains("Hakoniwa"));
        let posted = std::fs::read_to_string(&events).unwrap();
        assert!(posted.contains("Wants to run rm -rf target"), "{posted}");
        let asked = crate::events::parse_jsonl_line(posted.lines().next().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(asked.tool.as_deref(), Some("Bash"));
        assert_eq!(asked.command.as_deref(), Some("rm -rf target"));

        // Only permission requests wait; other events answer at once.
        let read =
            r#"{"hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{"file_path":"a"}}"#;
        assert_eq!(run_hook(read, &opts), "{}");

        // Without --gate, a permission request only animates.
        let plain = HookOptions {
            gate: None,
            ..opts.clone()
        };
        assert_eq!(run_hook(ask, &plain), "{}");

        // With Hakoniwa closed, Claude asks in its own terminal: `{}` at once.
        clear_alive(&alive_file(&events));
        let start = std::time::Instant::now();
        assert_eq!(run_hook(ask, &opts), "{}");
        assert!(start.elapsed() < Duration::from_secs(2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_gate_asks_about_gemini_and_antigravity_edits_and_commands() {
        use crate::gate::{alive_file, clear_alive, mark_alive, tests::answer_next_request};
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("hakoniwa_gate_tools_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        mark_alive(&alive_file(&events)).unwrap();
        let gemini = HookOptions {
            agent: Some("ren".to_string()),
            env_agent: None,
            harness: Harness::Auto,
            event: None,
            problems: Vec::new(),
            events_path: Some(events.clone()),
            config_path: None,
            verbose: false,
            gate: Some(Duration::from_secs(10)),
            decisions_path: Some(decisions.clone()),
            from_run: false,
            env_run: false,
        };
        // As `connect antigravity --gate` writes it: harness and event on the command line.
        let agy = HookOptions {
            harness: Harness::Antigravity,
            event: Some("PreToolUse".to_string()),
            ..gemini.clone()
        };
        let reply = |out: String| serde_json::from_str::<Value>(&out).unwrap();
        let shell = r#"{"hook_event_name":"BeforeTool","tool_name":"run_shell_command","tool_input":{"command":"git push"},"cwd":"/nowhere"}"#;
        let write = r#"{"conversationId":"c1","toolCall":{"name":"write_to_file","args":{"TargetFile":"/w/src/main.rs"}}}"#;

        // Gemini: Y lets the call go on (`{}`), N blocks it with a reason.
        let human = answer_next_request(events.clone(), decisions.clone(), true);
        assert_eq!(run_hook(shell, &gemini), "{}");
        human.join().unwrap();
        let human = answer_next_request(events.clone(), decisions.clone(), false);
        let out = reply(run_hook(shell, &gemini));
        human.join().unwrap();
        assert_eq!(out["decision"], "deny");
        assert_eq!(out["reason"], REJECTED);

        // Antigravity: Y runs it without agy's own prompt, N blocks it.
        let human = answer_next_request(events.clone(), decisions.clone(), true);
        assert_eq!(reply(run_hook(write, &agy))["decision"], "auto_approve");
        human.join().unwrap();
        let human = answer_next_request(events.clone(), decisions.clone(), false);
        assert_eq!(reply(run_hook(write, &agy))["decision"], "deny");
        human.join().unwrap();

        // The gate showed what each wanted; an approved call then went to its station.
        let posted = std::fs::read_to_string(&events).unwrap();
        assert!(posted.contains("Wants to run git push"), "{posted}");
        assert!(posted.contains("Wants to edit main.rs"), "{posted}");
        assert_eq!(posted.matches("Ran git push").count(), 1, "{posted}");
        assert_eq!(posted.matches("Edited main.rs").count(), 1, "{posted}");

        // Reads go straight through, with no request.
        let read = r#"{"hook_event_name":"BeforeTool","tool_name":"read_file","tool_input":{"absolute_path":"/w/a.rs"}}"#;
        assert_eq!(run_hook(read, &gemini), "{}");
        let agy_read = r#"{"conversationId":"c1","toolCall":{"name":"view_file","args":{"AbsolutePath":"/w/a.rs"}}}"#;
        assert_eq!(run_hook(agy_read, &agy), r#"{"decision":"allow"}"#);
        assert_eq!(
            std::fs::read_to_string(&decisions).unwrap().lines().count(),
            4
        );

        // With Hakoniwa closed, each asks in its own terminal at once.
        clear_alive(&alive_file(&events));
        let start = std::time::Instant::now();
        assert_eq!(run_hook(shell, &gemini), "{}");
        assert_eq!(run_hook(write, &agy), r#"{"decision":"allow"}"#);
        assert!(start.elapsed() < Duration::from_secs(2));

        // Without --gate nothing waits, and a Claude tool call is never asked about here:
        // Claude asks through PermissionRequest.
        mark_alive(&alive_file(&events)).unwrap();
        let plain = HookOptions {
            gate: None,
            ..gemini.clone()
        };
        assert_eq!(run_hook(shell, &plain), "{}");
        let claude = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git push"}}"#;
        assert_eq!(run_hook(claude, &gemini), "{}");
        clear_alive(&alive_file(&events));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hook_events_move_agents_in_the_studio() {
        use crate::{app::App, config::StudioConfig, events::parse_jsonl_line};
        let mut app = App::from_config(&StudioConfig::default());
        let feed = |app: &mut App, payload: &str| {
            let ev = handle_hook(payload, "mina").unwrap().event.unwrap();
            let line = serde_json::to_string(&ev).unwrap();
            app.apply_event(parse_jsonl_line(&line).unwrap().unwrap());
        };

        feed(
            &mut app,
            r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#,
        );
        feed(
            &mut app,
            r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Needs permission to use Bash"}"#,
        );
        assert_eq!(app.agents[1].station, Station::ApprovalGate);
        assert!(app.agents[1].is_alert);
        assert!(app
            .last_log()
            .contains("[Mina] Needs permission to use Bash"));

        feed(&mut app, r#"{"hook_event_name":"Stop"}"#);
        assert_eq!(app.agents[1].station, Station::Lounge);
        assert!(!app.agents[1].is_alert);
    }

    #[test]
    fn agent_id_prefers_env_then_flag_then_harness() {
        assert_eq!(
            resolve_agent_id(Some("qa-claude"), Some("sora"), Harness::Claude),
            "qa-claude"
        );
        assert_eq!(
            resolve_agent_id(Some("  "), Some("sora"), Harness::Claude),
            "sora"
        );
        assert_eq!(resolve_agent_id(None, None, Harness::Gemini), "gemini");
        assert_eq!(resolve_agent_id(None, None, Harness::Auto), "agent");
    }
}
