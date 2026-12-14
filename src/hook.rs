//! `hakoniwa hook`: turns one coding-agent hook payload (read from stdin) into a `v = 1` event.
//!
//! Claude Code, Gemini CLI and Antigravity call a hook command with a JSON payload on stdin
//! for each lifecycle event. This module classifies the payload into a [`Station`], an alert
//! state and a short log line, and gives back the JSON the harness expects on stdout.
//! It never blocks or fails the agent: anything it cannot read is answered with `{}`.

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
}

impl Harness {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "claude" | "claude-code" => Ok(Self::Claude),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "antigravity" => Ok(Self::Antigravity),
            _ => Err(ConfigError::new(format!(
                "invalid --harness '{raw}' (expected auto, claude, gemini, or antigravity)"
            ))),
        }
    }
}

/// What one hook call produces: the event to append (if any) and the stdout reply.
#[derive(Debug, PartialEq, Eq)]
pub struct HookReply {
    pub event: Option<WireEvent>,
    pub stdout: String,
    /// For a permission request: what the agent asks to do, for the approval gate.
    pub ask: Option<String>,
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
const READ_TOOLS: [&str; 24] = [
    "read",
    "grep",
    "glob",
    "ls",
    "websearch",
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
    "todowrite",
    "task",
];

/// Tools that change files: the agent sits at the desk.
const EDIT_TOOLS: [&str; 10] = [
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
];

/// Tools that run commands: the agent goes to the server rack.
const SHELL_TOOLS: [&str; 6] = [
    "bash",
    "bashoutput",
    "killshell",
    "run_shell_command",
    "run_command",
    "shell",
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

/// Handles one hook call end to end and returns what to print on stdout.
///
/// Fails open: a payload it cannot read, a config it cannot load or an events file it
/// cannot write all still answer `{}`, so a hook problem never stalls the agent.
pub fn run_hook(stdin: &str, opts: &HookOptions) -> String {
    // An agent Hakoniwa started carries its own `--run` hooks. Hooks from `connect` in the
    // same project fire too; they stand down so each event and request shows up once.
    if opts.env_run && !opts.from_run {
        return "{}".to_string();
    }
    let result = (|| -> Result<HookReply, ConfigError> {
        let harness = match opts.harness {
            Harness::Auto => serde_json::from_str::<Value>(stdin)
                .map(|v| detect_harness(&v))
                .unwrap_or(Harness::Auto),
            h => h,
        };
        let agent = resolve_agent_id(opts.env_agent.as_deref(), opts.agent.as_deref(), harness);
        let reply = handle_hook(stdin, &agent)?;
        let events = || {
            crate::events::resolve_events_path(
                opts.events_path.clone(),
                opts.config_path.as_deref(),
            )
        };
        // Claude permission requests wait for Y/N when the gate is on and Hakoniwa is open.
        if let (Some(timeout), Some(ask), Harness::Claude) = (opts.gate, &reply.ask, harness) {
            let events = events()?;
            if crate::gate::is_alive(&crate::gate::alive_file(&events)) {
                let decisions = crate::events::resolve_decisions_path(
                    opts.decisions_path.clone(),
                    opts.config_path.as_deref(),
                )?;
                let branch = branch_of(stdin);
                let outcome =
                    crate::gate::request(&events, &decisions, &agent, ask, &branch, timeout)?;
                return Ok(HookReply {
                    stdout: claude_permission_reply(outcome),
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
        Ok(reply) => reply.stdout,
        Err(e) => {
            if opts.verbose {
                eprintln!("hakoniwa hook: {e}");
            }
            "{}".to_string()
        }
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
            "message": "Rejected in the Hakoniwa approval gate",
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
    if payload.get("hookEventName").is_some() || payload.get("toolCall").is_some() {
        return Harness::Antigravity;
    }
    match payload.get("hook_event_name").and_then(Value::as_str) {
        Some(name) if GEMINI_EVENTS.contains(&name) => Harness::Gemini,
        _ => Harness::Claude,
    }
}

/// Classifies one hook payload. `agent` is the already-resolved agent id.
///
/// Payload fields are read in both the snake_case (Claude Code, Gemini CLI) and camelCase
/// (Antigravity) spellings, so the same classification serves every harness.
pub fn handle_hook(payload: &str, agent: &str) -> Result<HookReply, ConfigError> {
    let v: Value = serde_json::from_str(payload)
        .map_err(|e| ConfigError::with_cause("hook payload is not JSON", e))?;
    if !v.is_object() {
        return Err(ConfigError::new("hook payload is not a JSON object"));
    }
    let name = field(&v, &["hook_event_name", "hookEventName"])
        .and_then(Value::as_str)
        .ok_or_else(|| ConfigError::new("hook payload has no hook_event_name"))?;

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
        "Stop" | "AfterAgent" => Some((Station::Lounge, false, "Turn complete".to_string())),
        "SessionEnd" => Some((Station::Lounge, false, "Session ended".to_string())),
        "UserPromptSubmit" | "BeforeAgent" => Some((
            Station::Whiteboard,
            false,
            "Reading a new prompt".to_string(),
        )),
        _ => None,
    };

    let ask = match (name, &classified) {
        ("PermissionRequest", Some((_, _, log))) => Some(clean_log(log)),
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
        // `{}` is a no-op for every harness. Antigravity's `{"decision":"stop"}` is not sent
        // on Stop: in Claude Code a blocking decision there makes the agent keep going.
        stdout: "{}".to_string(),
        ask,
    })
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

fn tool_event(tool: &str, input: &Value) -> (Station, bool, String) {
    let log = match kind(tool) {
        Some(Station::Whiteboard) => {
            if let Some(file) = file_arg(input) {
                format!("Read {file}")
            } else if let Some(q) = query_arg(input) {
                format!("Searched \"{q}\"")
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
        Some(Station::ServerRack) => command_arg(input).map(|c| format!("Wants to run {c}")),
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
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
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

        // The safe reply to Stop is `{}`: a blocking decision could keep the agent running.
        let stop = event(r#"{"hookEventName":"Stop"}"#);
        assert_eq!(station(&stop), Station::Lounge);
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
        assert!(Harness::parse("codex").is_err());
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
            .logs
            .last()
            .unwrap()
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
