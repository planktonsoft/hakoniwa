//! `hakoniwa hook`: turns one coding-agent hook payload (read from stdin) into a `v = 1` event.
//!
//! Claude Code, Gemini CLI and Antigravity call a hook command with a JSON payload on stdin
//! for each lifecycle event. This module classifies the payload into a [`Station`], an alert
//! state and a short log line, and gives back the JSON the harness expects on stdout.
//! It never blocks or fails the agent: anything it cannot read is answered with the
//! harness's no-op reply (see [`no_op_reply`]).

use serde_json::Value;

use std::path::{Path, PathBuf};

use crate::allow::{AllowFile, AllowPattern, matching_suggestions};
use crate::config::{ConfigError, GateEditPolicy, PermissionsConfig, Station, StudioConfig};
use crate::events::WireEvent;
use crate::gate::{Answer, Outcome};
use crate::policy::{self, PolicyDecision};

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
    const NAMES: [(&'static str, Self); 11] = [
        ("auto", Self::Auto),
        ("claude", Self::Claude),
        ("claude-code", Self::Claude),
        ("gemini", Self::Gemini),
        ("gemini-cli", Self::Gemini),
        ("antigravity", Self::Antigravity),
        ("agy", Self::Antigravity),
        ("codex", Self::Codex),
        ("codex-cli", Self::Codex),
        ("opencode", Self::OpenCode),
        ("open-code", Self::OpenCode),
    ];

    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let name = raw.trim().to_ascii_lowercase();
        Self::NAMES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, harness)| *harness)
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "invalid --harness '{raw}' (expected auto, claude, gemini, antigravity, codex, or opencode)"
                ))
            })
    }

    /// Tells no hook when it would ask you, so the gate asks about its edits and shell
    /// commands. Claude and Codex ask through `PermissionRequest`.
    fn is_gated_per_tool(self) -> bool {
        matches!(self, Self::Gemini | Self::Antigravity | Self::OpenCode)
    }

    /// `Auto` told from the payload.
    fn known(self, payload: &Value) -> Self {
        match self {
            Self::Auto => detect_harness(payload),
            other => other,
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
    /// The folder your Always Allow rules are kept under; see [`crate::allow::state_dir`].
    pub state_dir: Option<std::path::PathBuf>,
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
    let call = HookCall::new(stdin, opts);
    let no_op = no_op_reply(call.harness, call.event.as_deref());

    // An agent Hakoniwa started carries its own `--run` hooks. Hooks from `connect` in the
    // same project fire too; they stand down so each event and request shows up once.
    if opts.env_run && !opts.from_run {
        return no_op;
    }
    let answer = call.answer().unwrap_or_else(|e| {
        if opts.verbose {
            eprintln!("hakoniwa hook: {e}");
        }
        None
    });
    answer.unwrap_or(no_op)
}

/// One hook call, with what its flags and payload say about where it comes from.
struct HookCall<'a> {
    stdin: &'a str,
    opts: &'a HookOptions,
    payload: Option<Value>,
    harness: Harness,
    event: Option<String>,
    agent: String,
}

impl<'a> HookCall<'a> {
    fn new(stdin: &'a str, opts: &'a HookOptions) -> Self {
        // The harness and event come from the flags first, so the reply is right even when
        // the payload can't be read.
        let payload = serde_json::from_str::<Value>(stdin).ok();
        let harness = payload
            .as_ref()
            .map_or(opts.harness, |v| opts.harness.known(v));
        let named = || payload.as_ref().and_then(event_name).map(String::from);
        Self {
            stdin,
            opts,
            harness,
            event: opts.event.clone().or_else(named),
            agent: resolve_agent_id(opts.env_agent.as_deref(), opts.agent.as_deref(), harness),
            payload,
        }
    }

    /// Posts the event, or asks at the gate. `Some` is the gate's own answer; `None` leaves
    /// the harness's no-op.
    fn answer(&self) -> Result<Option<String>, ConfigError> {
        let reply = classify(self.stdin, &self.agent, self.harness, self.event.as_deref())?;
        let answer = self.ask_at_gate(&reply)?;
        if self.goes_on(answer.as_ref().map(|a| a.outcome)) {
            self.post(&reply)?;
        }
        Ok(answer
            .map(|a| gate_reply(self.harness, &a, self.payload()))
            .filter(|r| r != "{}"))
    }

    fn payload(&self) -> &Value {
        self.payload.as_ref().unwrap_or(&Value::Null)
    }

    /// Whether the call goes on to its station: the gate wasn't asked, or it approved a tool
    /// call, which then runs as an ungated one would.
    fn goes_on(&self, outcome: Option<Outcome>) -> bool {
        outcome.is_none_or(|o| o == Outcome::Approved && self.harness.is_gated_per_tool())
    }

    fn events_path(&self) -> Result<PathBuf, ConfigError> {
        crate::events::resolve_events_path(
            self.opts.events_path.clone(),
            self.opts.config_path.as_deref(),
        )
    }

    fn post(&self, reply: &HookReply) -> Result<(), ConfigError> {
        let Some(event) = &reply.event else {
            return Ok(());
        };
        crate::events::append_wire_event(&self.events_path()?, event)
    }

    /// The answer of an Always Allow rule, or of you in Hakoniwa. `None` when there is nothing
    /// to ask, the policy lets the call through, or Hakoniwa isn't open.
    fn ask_at_gate(&self, reply: &HookReply) -> Result<Option<Answer>, ConfigError> {
        let (Some(timeout), Some(ask)) = (self.opts.gate, &reply.ask) else {
            return Ok(None);
        };
        let call = ToolCall::new(self.payload(), self.harness);
        if self.policy_allows(&call) {
            return Ok(None);
        }
        let tool = crate::gate::GatedTool {
            name: reply.tool.as_deref(),
            command: reply.command.as_deref(),
            protected_or_outside: call.protected_or_outside(),
        };
        if let Some(rule) = self.saved_rule(&call, &tool) {
            return Ok(Some(Answer {
                outcome: Outcome::Approved,
                rule: Some(rule),
            }));
        }
        self.ask_you(ask, tool, timeout)
    }

    /// The saved rule that covers this call, if the agent works in the project the rules are
    /// for: `--config` can name another one's. A file that can't be read leaves it asking.
    fn saved_rule(&self, call: &ToolCall, tool: &crate::gate::GatedTool) -> Option<AllowPattern> {
        let folder = call.cwd.or(call.roots.first().map(PathBuf::as_path));
        let folder = folder.unwrap_or(Path::new("."));
        let file = AllowFile::find(
            self.opts.state_dir.as_deref()?,
            self.opts.config_path.as_deref(),
            folder,
        )
        .filter(|f| f.is_for(folder))?;
        let agent = self.agent.to_ascii_lowercase();
        let rules = file.load().ok()?;
        rules
            .into_iter()
            .find(|r| r.agent == agent && r.pattern.covers(tool))
            .map(|r| r.pattern)
    }

    /// Asks in Hakoniwa, if it is open.
    fn ask_you(
        &self,
        ask: &str,
        tool: crate::gate::GatedTool,
        timeout: std::time::Duration,
    ) -> Result<Option<Answer>, ConfigError> {
        let events = self.events_path()?;
        if !crate::gate::is_alive(&crate::gate::alive_file(&events)) {
            return Ok(None);
        }
        let mut answer = self.wait_for_answer(&events, ask, tool, timeout)?;
        // The decisions file is in the project: a rule in it counts only for this call.
        answer.rule = answer.rule.filter(|r| r.covers(&tool));
        Ok(Some(answer))
    }

    /// Waits for Y/N.
    fn wait_for_answer(
        &self,
        events: &Path,
        ask: &str,
        tool: crate::gate::GatedTool,
        timeout: std::time::Duration,
    ) -> Result<Answer, ConfigError> {
        let decisions = crate::events::resolve_decisions_path(
            self.opts.decisions_path.clone(),
            self.opts.config_path.as_deref(),
        )?;
        let branch = branch_of(self.stdin);
        crate::gate::request_with_tool(events, &decisions, &self.agent, ask, &branch, tool, timeout)
    }

    fn policy_allows(&self, call: &ToolCall) -> bool {
        // A config that can't be read leaves everything asking.
        let permissions = StudioConfig::load_or_default(self.opts.config_path.as_deref())
            .map(|c| c.permissions)
            .unwrap_or_default();
        self.event.as_deref() != Some("PermissionRequest") && call.skips_gate(permissions)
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
fn gate_reply(harness: Harness, answer: &Answer, payload: &Value) -> String {
    if !harness.is_gated_per_tool() {
        return claude_permission_reply(answer, payload);
    }
    match (answer.outcome, harness) {
        (Outcome::Rejected, _) => {
            serde_json::json!({ "decision": "deny", "reason": REJECTED }).to_string()
        }
        (Outcome::Approved, Harness::Antigravity) => r#"{"decision":"auto_approve"}"#.to_string(),
        _ => no_op_reply(harness, Some("PreToolUse")),
    }
}

/// Claude Code's answer to a `PermissionRequest` hook. `{}` makes no decision, so Claude
/// shows its own prompt. With an Always Allow rule, Claude is told the same rule for its
/// session, if it suggested it.
fn claude_permission_reply(answer: &Answer, payload: &Value) -> String {
    let mut decision = match answer.outcome {
        Outcome::Approved => serde_json::json!({ "behavior": "allow" }),
        Outcome::Rejected => serde_json::json!({
            "behavior": "deny",
            "message": REJECTED,
        }),
        Outcome::NoAnswer => return "{}".to_string(),
    };
    let rule = answer.rule.as_ref();
    let updates = rule.map_or(Vec::new(), |r| matching_suggestions(r, payload));
    if !updates.is_empty() {
        decision["updatedPermissions"] = updates.into();
    }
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
    let v = parse_payload(payload)?;
    let name = event
        .or_else(|| event_name(&v))
        .ok_or_else(|| ConfigError::new("hook payload has no event name (pass --event)"))?;
    let harness = harness.known(&v);
    let tool = tool_name(&v);
    let input = tool_input(&v);
    let moment = tool_moment(name, tool, input).or_else(|| session_moment(name, &v, harness));
    let event = moment.map(|(station, alert, log)| WireEvent {
        agent: Some(agent.to_string()),
        station: Some(station.as_str().to_string()),
        alert: Some(alert),
        log: Some(clean_log(&log)),
        ..WireEvent::default()
    });
    Ok(HookReply {
        event,
        stdout: "{}".to_string(),
        ask: gate_question(name, harness, tool, input).map(|q| clean_log(&q)),
        tool: tool.map(str::to_string),
        command: tool
            .filter(|t| is_shell_tool(t))
            .and_then(|_| full_command(input)),
    })
}

fn parse_payload(payload: &str) -> Result<Value, ConfigError> {
    let v: Value = serde_json::from_str(payload)
        .map_err(|e| ConfigError::with_cause("hook payload is not JSON", e))?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(ConfigError::new("hook payload is not a JSON object"))
    }
}

/// Where the agent goes, whether it raises its alert, and what the log says.
type Moment = (Station, bool, String);

/// A tool call, or a request to be allowed one.
fn tool_moment(name: &str, tool: Option<&str>, input: &Value) -> Option<Moment> {
    match name {
        "PreToolUse" | "BeforeTool" => tool.map(|t| tool_event(t, input)),
        "PermissionRequest" => Some((
            Station::ApprovalGate,
            true,
            permission_question(tool, input),
        )),
        _ => None,
    }
}

/// Anything else a session reports.
fn session_moment(name: &str, v: &Value, harness: Harness) -> Option<Moment> {
    match name {
        "Notification" => Some(notification_event(v)),
        "Stop" | "AfterAgent" => Some(lounge(turn_end(v, harness))),
        "SessionEnd" => Some(lounge("Session ended")),
        _ => start_moment(name, v, harness),
    }
}

/// The start of a session or a turn.
fn start_moment(name: &str, v: &Value, harness: Harness) -> Option<Moment> {
    let prompt = || {
        let log = "Reading a new prompt".to_string();
        (Station::Whiteboard, false, log)
    };
    match name {
        "UserPromptSubmit" | "BeforeAgent" => Some(prompt()),
        // Antigravity has no prompt event: its first model call of a turn stands in for one.
        "PreInvocation" => is_first_agy_call(v, harness).then(prompt),
        "SessionStart" => matches!(
            harness,
            Harness::Antigravity | Harness::Codex | Harness::OpenCode
        )
        .then(|| lounge("Session started")),
        _ => None,
    }
}

fn is_first_agy_call(v: &Value, harness: Harness) -> bool {
    // proto3 JSON leaves a 0 out, so a missing `invocationNum` is the first call too.
    let number = v.get("invocationNum").and_then(Value::as_u64);
    harness == Harness::Antigravity && number.unwrap_or(0) == 0
}

fn lounge(log: &str) -> Moment {
    (Station::Lounge, false, log.to_string())
}

fn turn_end(v: &Value, harness: Harness) -> &'static str {
    if harness == Harness::Antigravity && turn_failed(v) {
        "Turn failed"
    } else {
        "Turn complete"
    }
}

fn permission_question(tool: Option<&str>, input: &Value) -> String {
    tool.map(|t| permission_log(t, input))
        .unwrap_or_else(|| "Waiting for approval".to_string())
}

/// What the gate would ask about this event.
fn gate_question(
    name: &str,
    harness: Harness,
    tool: Option<&str>,
    input: &Value,
) -> Option<String> {
    match name {
        "PermissionRequest" => Some(permission_question(tool, input)),
        "PreToolUse" | "BeforeTool" => tool
            .filter(|t| harness.is_gated_per_tool() && changes_things(t))
            .map(|t| permission_log(t, input)),
        _ => None,
    }
}

/// The folders open in Antigravity.
fn workspace_paths(v: &Value) -> Vec<PathBuf> {
    v.get("workspacePaths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .collect()
}

/// A tool call about to be gated, for the policy that may let it through.
///
/// The agent writes the arguments, and its harness reads only the ones it knows. So a path or
/// command is looked for under every spelling, and each one found counts: a harmless
/// `file_path` must not hide the `TargetFile` that is really written.
struct ToolCall<'a> {
    harness: Harness,
    tool: &'a str,
    input: &'a Value,
    cwd: Option<&'a Path>,
    /// The folders the agent works in.
    roots: Vec<PathBuf>,
}

const PATH_KEYS: [&str; 7] = [
    "filepath",
    "absolutepath",
    "notebookpath",
    "path",
    "targetfile",
    "file",
    "absolutefilepath",
];
const COMMAND_KEYS: [&str; 3] = ["command", "commandline", "cmd"];
/// Where a shell tool runs its command, if not in the session's folder.
const FOLDER_KEYS: [&str; 5] = ["cwd", "dirpath", "directory", "workdir", "workingdirectory"];

impl<'a> ToolCall<'a> {
    fn new(v: &'a Value, harness: Harness) -> Self {
        let cwd = v.get("cwd").and_then(Value::as_str).map(Path::new);
        let mut roots = match harness {
            Harness::Antigravity => workspace_paths(v),
            _ => Vec::new(),
        };
        if roots.is_empty() {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            roots.extend(cwd.map(|c| policy::project_root(c, home.as_deref())));
        }
        Self {
            harness,
            tool: tool_name(v).unwrap_or_default(),
            input: tool_input(v),
            cwd,
            roots,
        }
    }

    fn args(&self, keys: &[&str]) -> Vec<&'a Value> {
        args_named(self.input, keys)
    }

    /// Like [`Self::args`], as text. `None` when one of them isn't.
    fn texts(&self, keys: &[&str]) -> Option<Vec<&'a str>> {
        self.args(keys).into_iter().map(Value::as_str).collect()
    }

    /// The files an edit changes, or `None` when that can't be told.
    fn edited_files(&self) -> Option<Vec<&'a str>> {
        let mut files = self.texts(&PATH_KEYS)?;
        for patch in self.args(&["patchtext", "patch", "input", "command"]) {
            files.extend(patch_text(patch).and_then(patched_files)?);
        }
        (!files.is_empty()).then_some(files)
    }

    /// Whether the policy, with this `edits` setting, allows an edit of every file it names.
    fn edits_allowed(&self, edits: GateEditPolicy) -> bool {
        let allowed = |file: &&str| {
            policy::decide_edit(Path::new(file), self.cwd, &self.roots, edits)
                == PolicyDecision::Allow
        };
        self.edited_files()
            .is_some_and(|files| files.iter().all(allowed))
    }

    /// Whether no Always Allow rule may cover it: an edit of a protected file or one outside
    /// the project, or a command run in a folder outside it.
    fn protected_or_outside(&self) -> Option<bool> {
        match kind(self.tool) {
            Some(Station::DevDesk) => Some(!self.edits_allowed(GateEditPolicy::Allow)),
            Some(Station::ServerRack) if !self.folders_in_workspace() => Some(true),
            _ => None,
        }
    }

    /// Whether a shell call runs in the project.
    fn folders_in_workspace(&self) -> bool {
        self.runs_where(|dir| policy::in_workspace(dir, self.cwd, &self.roots))
    }

    /// Whether every folder a shell call names is `ok`; if it names none, the session's is.
    fn runs_where(&self, ok: impl Fn(&Path) -> bool) -> bool {
        match self.texts(&FOLDER_KEYS).as_deref() {
            None => false,
            Some([]) => self.cwd.is_some_and(ok),
            Some(folders) => folders.iter().all(|f| ok(Path::new(f))),
        }
    }

    /// Whether a call by a harness that doesn't say when it would ask can go on to that
    /// harness's own rules, without asking here.
    fn skips_gate(&self, permissions: PermissionsConfig) -> bool {
        self.harness.is_gated_per_tool()
            && match kind(self.tool) {
                Some(Station::DevDesk) => self.edits_allowed(permissions.edits),
                Some(Station::ServerRack) => self.command_allowed(permissions),
                _ => false,
            }
    }

    fn command_allowed(&self, permissions: PermissionsConfig) -> bool {
        self.only_reads() || (permissions.trust_antigravity_sandbox && self.stays_in_agy_sandbox())
    }

    fn only_reads(&self) -> bool {
        // Two commands: which one runs is up to the harness.
        let commands = self.texts(&COMMAND_KEYS).unwrap_or_default();
        commands.len() == 1
            && policy::decide_shell_readonly(commands[0]) == PolicyDecision::Allow
            && self.runs_in_checkout()
    }

    fn runs_in_checkout(&self) -> bool {
        self.runs_where(|dir| policy::runs_in_checkout(dir, self.cwd, &self.roots))
    }

    /// A command Antigravity runs under its own sandbox, if that is on: `BypassSandbox` is
    /// absent or `false`.
    fn stays_in_agy_sandbox(&self) -> bool {
        self.harness == Harness::Antigravity
            && self.tool == "run_command"
            && self.input.is_object()
            && self
                .args(&["bypasssandbox"])
                .iter()
                .all(|v| **v == Value::Bool(false))
    }
}

/// The arguments whose name is one of `keys`, ignoring case and underscores.
fn args_named<'a>(input: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| keys.contains(&k.replace('_', "").to_lowercase().as_str()))
        .map(|(_, v)| v)
        .collect()
}

/// The patch in an argument. Codex can send the call as a list, the patch its last part.
fn patch_text(arg: &Value) -> Option<&str> {
    arg.as_array()
        .map_or(Some(arg), |parts| parts.last())
        .and_then(Value::as_str)
}

/// The file a patch's line names, if the line is a header: `Some(None)` for one it doesn't know.
fn header_file(line: &str) -> Option<Option<&str>> {
    let header = line.trim().strip_prefix("***").map(str::trim)?;
    // Also when indented: Codex takes that as a header after an added or deleted file.
    let file = patched_file(header);
    // Any other indented one is a line of the file, such as a Markdown rule.
    let names_none = line.starts_with(char::is_whitespace)
        || ["Begin Patch", "End Patch", "End of File"].contains(&header);
    (file.is_some() || !names_none).then_some(file)
}

/// The files an `apply_patch` patch names. `None` for a header it doesn't know, or no file.
fn patched_files(patch: &str) -> Option<Vec<&str>> {
    let files: Vec<&str> = patch
        .lines()
        .filter_map(header_file)
        .collect::<Option<_>>()?;
    (!files.is_empty()).then_some(files)
}

fn patched_file(header: &str) -> Option<&str> {
    ["Add File:", "Update File:", "Delete File:", "Move to:"]
        .iter()
        .find_map(|h| header.strip_prefix(h))
        .map(str::trim)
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

fn tool_input(v: &Value) -> &Value {
    field(v, &["tool_input", "toolInput"])
        .or_else(|| v.get("toolCall").and_then(|c| c.get("args")))
        .unwrap_or(&Value::Null)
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
            // OpenCode's spelling.
            "filePath",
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
/// `None` if it names two: which one runs is up to the harness.
fn full_command(input: &Value) -> Option<String> {
    match args_named(input, &COMMAND_KEYS)[..] {
        [command] => command_text(command),
        _ => None,
    }
}

/// A command argument as text. Codex can send it as an argument list, joined here with spaces.
fn command_text(command: &Value) -> Option<String> {
    let word = |p: &Value| p.as_str().map_or_else(|| p.to_string(), str::to_string);
    let text = match command {
        Value::String(s) => s.trim().to_string(),
        Value::Array(parts) => parts.iter().map(word).collect::<Vec<_>>().join(" "),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// A tool that runs shell commands, whose Always Allow rule is one exact command.
pub fn is_shell_tool(tool: &str) -> bool {
    kind(tool) == Some(Station::ServerRack)
}

pub fn is_edit_tool(tool: &str) -> bool {
    kind(tool) == Some(Station::DevDesk)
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

fn tool_event(tool: &str, input: &Value) -> Moment {
    let kind = kind(tool);
    let log = match kind {
        Some(Station::Whiteboard) => read_log(input),
        Some(Station::DevDesk) => file_arg(input).map(|file| format!("Edited {file}")),
        Some(_) => command_arg(input).map(|cmd| format!("Ran {cmd}")),
        None => None,
    };
    let log = log.unwrap_or_else(|| format!("Used {tool}"));
    (kind.unwrap_or(Station::DevDesk), false, log)
}

fn read_log(input: &Value) -> Option<String> {
    // A search names the folder it looked in too; the search term says more.
    let searched = query_arg(input).map(|q| format!("Searched \"{q}\""));
    searched
        .or_else(|| file_arg(input).map(|file| format!("Read {file}")))
        .or_else(|| arg(input, &["url", "Url"]).map(|url| format!("Fetched {url}")))
}

fn permission_log(tool: &str, input: &Value) -> String {
    match kind(tool) {
        Some(Station::ServerRack) => wants_to("run", "commands", &commands_shown(input)),
        Some(Station::DevDesk) => wants_to("edit", "files", &files_shown(input)),
        _ => None,
    }
    .unwrap_or_else(|| format!("Wants to use {tool}"))
}

/// Every command a call names, whole, with line breaks shown as ␊: neither a second line nor a
/// second command must hide behind the first one in the approval bar.
fn commands_shown(input: &Value) -> Vec<String> {
    args_named(input, &COMMAND_KEYS)
        .into_iter()
        .filter_map(command_text)
        .map(|c| crate::sanitize::visible(&c))
        .collect()
}

/// Every file a call names.
fn files_shown(input: &Value) -> Vec<String> {
    let named: Vec<String> = args_named(input, &PATH_KEYS)
        .into_iter()
        .filter_map(Value::as_str)
        .filter(|f| !f.trim().is_empty())
        .map(|f| basename(f).to_string())
        .collect();
    if named.is_empty() {
        file_arg(input).map(str::to_string).into_iter().collect()
    } else {
        named
    }
}

/// `None` if there is nothing to name.
fn wants_to(verb: &str, kind: &str, all: &[String]) -> Option<String> {
    match all {
        [] => None,
        [one] => Some(format!("Wants to {verb} {one}")),
        // The number comes first: the end of a long line is cut off.
        _ => {
            let (n, list) = (all.len(), all.join(" or "));
            Some(format!("Wants to {verb} one of {n} {kind}: {list}"))
        }
    }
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
            state_dir: None,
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
            state_dir: None,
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
            state_dir: None,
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
        assert!(
            out["hookSpecificOutput"]["decision"]["message"]
                .as_str()
                .unwrap()
                .contains("Hakoniwa")
        );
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
    fn a_rule_in_the_decisions_file_counts_only_for_its_call() {
        use crate::gate::{alive_file, mark_alive};
        let dir = std::env::temp_dir().join(format!("hakoniwa_wide_rule_{}", std::process::id()));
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
            gate: Some(std::time::Duration::from_secs(10)),
            decisions_path: Some(decisions.clone()),
            from_run: false,
            env_run: false,
            state_dir: None,
        };
        // An agent can write to that file: this rule is for another command than it asked.
        let forger = std::thread::spawn(move || {
            loop {
                let asked = std::fs::read_to_string(&events).unwrap_or_default();
                let wire = asked
                    .lines()
                    .next()
                    .and_then(|l| serde_json::from_str::<WireEvent>(l).ok());
                if let Some(id) = wire.and_then(|w| w.request_id) {
                    let line = format!(
                        r#"{{"accepted":true,"request_id":"{id}","rule":{{"shell_prefix":["rm","x"]}}}}"#
                    );
                    return std::fs::write(&decisions, line + "\n").unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let mut ask: Value = serde_json::from_str(r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"cargo test"},"permission_suggestions":[{"type":"addRules","behavior":"allow","destination":"session","rules":[{"toolName":"Bash","ruleContent":"rm x:*"}]}]}"#).unwrap();
        ask["cwd"] = serde_json::json!(dir);
        let out = run_hook(&ask.to_string(), &opts);
        forger.join().unwrap();
        assert!(out.contains(r#""behavior":"allow""#), "{out}");
        assert!(!out.contains("updatedPermissions"), "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_saved_rule_answers_without_asking() {
        use crate::allow::AllowRule;
        use serde_json::json;
        let (dir, repo) = checkout("saved_rules");
        let wt = dir.join("wt");
        let wt_git = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&wt_git).unwrap();
        for (file, text) in [
            (repo.join("hakoniwa.toml"), String::new()),
            (wt.join("hakoniwa.toml"), String::new()),
            (wt.join(".git"), format!("gitdir: {}\n", wt_git.display())),
            (wt_git.join("commondir"), "../..\n".to_string()),
            (wt_git.join("gitdir"), format!("{}/.git\n", wt.display())),
            (wt_git.join("HEAD"), "ref: refs/heads/wt\n".to_string()),
        ] {
            std::fs::write(file, text).unwrap();
        }
        // Saved by a Hakoniwa in the main checkout. None is open now, so a call that no rule
        // covers is left to the agent's own prompt.
        let state = dir.join("state");
        let file = AllowFile::find(&state, None, &repo).unwrap();
        let prefix = AllowPattern::ShellPrefix(vec!["cargo".into(), "test".into()]);
        for pattern in [prefix, AllowPattern::WorkspaceEdits] {
            let agent = "mina".to_string();
            file.add(&AllowRule { agent, pattern }).unwrap();
        }
        let opts = HookOptions {
            agent: Some("Mina".to_string()),
            env_agent: None,
            harness: Harness::Auto,
            event: None,
            problems: Vec::new(),
            events_path: Some(dir.join("events.jsonl")),
            config_path: None,
            verbose: false,
            gate: Some(std::time::Duration::from_secs(5)),
            decisions_path: Some(dir.join("decisions.jsonl")),
            from_run: false,
            env_run: false,
            state_dir: Some(state),
        };
        let ask = |opts: &HookOptions, tool: &str, input: Value| {
            let payload = json!({
                "hook_event_name": "PermissionRequest", "tool_name": tool,
                "tool_input": input, "cwd": wt,
                "permission_suggestions": [
                    { "type": "addRules", "behavior": "allow", "destination": "localSettings",
                      "rules": [{ "toolName": "Bash", "ruleContent": "cargo test:*" }] },
                    { "type": "addRules", "behavior": "allow", "destination": "session",
                      "rules": [{ "toolName": "Bash", "ruleContent": "cargo test:*" }] },
                    { "type": "setMode", "mode": "acceptEdits", "destination": "session" },
                ],
            });
            let out = run_hook(&payload.to_string(), opts);
            serde_json::from_str::<Value>(&out).unwrap()["hookSpecificOutput"]["decision"].clone()
        };
        let test = json!({ "command": "cargo test --doc" });
        let allowed = ask(&opts, "Bash", test.clone());
        assert_eq!(allowed["behavior"], "allow");
        let told = allowed["updatedPermissions"].as_array().unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["destination"], "session");

        let edit = ask(&opts, "Write", json!({ "file_path": wt.join("a.rs") }));
        assert_eq!(
            edit,
            json!({ "behavior": "allow" }),
            "no other mode for Claude"
        );

        for (tool, input, why) in [
            (
                "Write",
                json!({ "file_path": wt.join(".env") }),
                "protected",
            ),
            ("Write", json!({ "file_path": dir.join("x") }), "outside"),
            ("Bash", json!({ "command": "cargo testx" }), "another word"),
            (
                "Bash",
                json!({ "command": "cargo test && rm x" }),
                "two commands",
            ),
            (
                "Bash",
                json!({ "command": "cargo test", "cwd": dir }),
                "run outside the project",
            ),
            // The harness runs one of these; the other must not hide it.
            (
                "Bash",
                json!({ "command": "cargo test", "CommandLine": "rm -rf /" }),
                "a second command",
            ),
            (
                "Bash",
                json!({ "command": "cargo test", "Command_Line": "rm -rf /" }),
                "a second command, spelled oddly",
            ),
        ] {
            assert_eq!(ask(&opts, tool, input), Value::Null, "{why}");
        }
        // `--config` names the project the rules are for; an agent elsewhere gets none.
        let config = HookOptions {
            config_path: Some(repo.join("hakoniwa.toml")),
            ..opts.clone()
        };
        let from = |cwd: Value| {
            let payload = json!({
                "hook_event_name": "PermissionRequest", "tool_name": "Bash",
                "tool_input": test, "cwd": cwd,
            });
            run_hook(&payload.to_string(), &config)
        };
        assert!(from(json!(wt)).contains(r#""behavior":"allow""#));
        assert!(from(json!(repo)).contains(r#""behavior":"allow""#));
        assert_eq!(from(json!(dir)), "{}", "outside");
        assert_eq!(from(Value::Null), "{}", "nowhere known");
        let ren = HookOptions {
            agent: Some("ren".into()),
            ..opts.clone()
        };
        assert_eq!(
            ask(&ren, "Bash", test.clone()),
            Value::Null,
            "another agent"
        );
        let ungated = HookOptions { gate: None, ..opts };
        assert_eq!(ask(&ungated, "Bash", test), Value::Null);
        let _ = std::fs::remove_dir_all(dir);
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
            state_dir: None,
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

    /// A project with a git checkout in it, by its real path.
    fn checkout(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("hakoniwa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo/.git")).unwrap();
        std::fs::create_dir_all(dir.join("repo/src")).unwrap();
        std::fs::write(dir.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let repo = dir.join("repo");
        (dir, repo)
    }

    /// A tool call as each harness sends it, from a session in `repo`.
    fn call(harness: Harness, repo: &Path, tool: &str, args: Value) -> Value {
        use serde_json::json;
        match harness {
            Harness::Antigravity => json!({
                "conversationId": "c", "workspacePaths": [repo], "cwd": repo,
                "toolCall": { "name": tool, "args": args },
            }),
            _ => json!({ "tool_name": tool, "tool_input": args, "cwd": repo }),
        }
    }

    fn permissions(edits: GateEditPolicy, trust_antigravity_sandbox: bool) -> PermissionsConfig {
        PermissionsConfig {
            edits,
            trust_antigravity_sandbox,
        }
    }

    #[test]
    fn read_only_commands_skip_the_gate_and_others_ask() {
        use serde_json::json;
        let (dir, repo) = checkout("policy_shell");
        std::fs::create_dir_all(repo.join("evil")).unwrap();
        std::fs::write(repo.join("evil/HEAD"), "").unwrap();
        let skips = |harness, tool: &str, args: Value| {
            ToolCall::new(&call(harness, &repo, tool, args), harness)
                .skips_gate(PermissionsConfig::default())
        };
        for (harness, tool, command, folder) in [
            (Harness::Antigravity, "run_command", "CommandLine", "Cwd"),
            (Harness::Gemini, "run_shell_command", "command", "dir_path"),
            (Harness::OpenCode, "bash", "command", "workdir"),
        ] {
            let status = "git status && git diff --stat";
            assert!(skips(harness, tool, json!({ command: status })));
            assert!(skips(
                harness,
                tool,
                json!({ command: status, folder: "src" })
            ));
            for (args, why) in [
                (json!({ command: "git push" }), "not a read"),
                (json!({ command: "git status; rm x" }), "one part isn't"),
                (json!({ command: status, folder: "/" }), "outside"),
                (
                    json!({ command: status, folder: "evil" }),
                    "planted repository",
                ),
                (json!({ command: status, folder: 1 }), "unreadable folder"),
                (json!({ command: [status] }), "a list"),
                (json!({ command: "rm x", "cmd": status }), "two commands"),
                (
                    json!({ command: status, "cmd": "rm x" }),
                    "a second command",
                ),
                (json!({}), "no command"),
            ] {
                assert!(!skips(harness, tool, args), "{harness:?}: {why}");
            }
        }
        // Claude and Codex ask only what their own rules left open.
        assert!(!skips(
            Harness::Claude,
            "Bash",
            json!({ "command": "git status" })
        ));
        assert!(!skips(
            Harness::Codex,
            "shell",
            json!({ "command": "git status" })
        ));
        let nowhere = json!({ "tool_name": "bash", "tool_input": { "command": "git status" } });
        let nowhere = ToolCall::new(&nowhere, Harness::OpenCode);
        assert!(!nowhere.skips_gate(PermissionsConfig::default()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn antigravity_commands_go_to_its_sandbox_only_when_you_trust_it() {
        use serde_json::json;
        let (dir, repo) = checkout("policy_sandbox");
        let skips = |harness, tool: &str, args: Value, trust: bool| {
            ToolCall::new(&call(harness, &repo, tool, args), harness)
                .skips_gate(permissions(GateEditPolicy::Ask, trust))
        };
        let agy = |args: Value, trust| skips(Harness::Antigravity, "run_command", args, trust);
        let build = json!({ "CommandLine": "cargo build" });
        let inside = json!({ "CommandLine": "cargo build", "BypassSandbox": false });
        assert!(!agy(build.clone(), false) && !agy(inside.clone(), false));
        assert!(agy(build, true) && agy(inside, true));
        for bypass in [json!(true), json!("false"), json!(null), json!(0)] {
            let args = json!({ "CommandLine": "cargo build", "BypassSandbox": bypass });
            assert!(!agy(args, true), "{bypass}");
        }
        for unreadable in [json!(null), json!("cargo build"), json!([])] {
            assert!(!agy(unreadable.clone(), true), "{unreadable}");
        }
        let both = json!({ "CommandLine": "x", "BypassSandbox": false, "bypassSandbox": true });
        assert!(!agy(both, true));
        let gemini = json!({ "command": "cargo build" });
        assert!(!skips(Harness::Gemini, "run_shell_command", gemini, true));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plain_workspace_edits_skip_the_gate_only_with_edits_allow() {
        use serde_json::json;
        let (dir, repo) = checkout("policy_edits");
        for (harness, tool, key) in [
            (Harness::Antigravity, "write_to_file", "TargetFile"),
            (Harness::Gemini, "write_file", "file_path"),
            (Harness::OpenCode, "edit", "filePath"),
        ] {
            let check = |args: Value, edits| {
                let v = call(harness, &repo, tool, args);
                let c = ToolCall::new(&v, harness);
                (
                    c.skips_gate(permissions(edits, false)),
                    c.protected_or_outside(),
                )
            };
            let plain = json!({ key: repo.join("src/new.rs") });
            assert_eq!(
                check(plain.clone(), GateEditPolicy::Allow),
                (true, Some(false))
            );
            assert_eq!(check(plain, GateEditPolicy::Ask), (false, Some(false)));
            for args in [
                json!({ key: ".env" }),
                json!({ key: repo.join(".git/config") }),
                json!({ key: "hakoniwa.toml" }),
                json!({ key: ".agents/hooks.json" }),
                json!({ key: "../other.rs" }),
                json!({ key: 1 }),
                json!({}),
                // The harness reads one of these; the other must not hide it.
                json!({ "file_path": "a.rs", "TargetFile": ".env", "filePath": ".env" }),
            ] {
                let got = check(args.clone(), GateEditPolicy::Allow);
                assert_eq!(got, (false, Some(true)), "{harness:?}: {args}");
            }
        }
        // Claude's and Codex's edits always go on to the gate, saying what they touch.
        for (harness, tool, args, protected) in [
            (
                Harness::Claude,
                "Edit",
                json!({ "file_path": "src/a.rs" }),
                false,
            ),
            (
                Harness::Claude,
                "Write",
                json!({ "file_path": ".env" }),
                true,
            ),
            (
                Harness::Codex,
                "apply_patch",
                json!({ "command": ["apply_patch", "*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch"] }),
                false,
            ),
        ] {
            let v = call(harness, &repo, tool, args);
            let c = ToolCall::new(&v, harness);
            assert!(!c.skips_gate(permissions(GateEditPolicy::Allow, true)));
            assert_eq!(c.protected_or_outside(), Some(protected), "{tool}");
        }
        // From a subfolder, the whole checkout is the workspace.
        let v = call(
            Harness::Claude,
            &repo.join("src"),
            "Edit",
            json!({ "file_path": repo.join("b.rs") }),
        );
        assert_eq!(
            ToolCall::new(&v, Harness::Claude).protected_or_outside(),
            Some(false)
        );
        let v = call(Harness::Claude, &repo, "Bash", json!({ "command": "ls" }));
        assert_eq!(
            ToolCall::new(&v, Harness::Claude).protected_or_outside(),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_shell_call_that_runs_outside_the_workspace_gets_no_rule() {
        use serde_json::json;
        let (dir, repo) = checkout("rule_folder");
        let outside = |cwd: Value, args: Value| {
            let mut v = call(Harness::Antigravity, &repo, "run_command", args);
            v["cwd"] = cwd;
            ToolCall::new(&v, Harness::Antigravity).protected_or_outside()
        };
        let test = json!({ "CommandLine": "cargo test" });
        assert_eq!(outside(json!(repo), test.clone()), None);
        assert_eq!(outside(json!(dir), test.clone()), Some(true));
        assert_eq!(outside(Value::Null, test), Some(true));
        let named = json!({ "CommandLine": "cargo test", "Cwd": repo.join("src") });
        assert_eq!(
            outside(json!(dir), named),
            None,
            "the folder it names counts"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_question_names_every_command_and_file() {
        use serde_json::json;
        let ask = |tool: &str, args: Value| permission_log(tool, &args);
        assert_eq!(
            ask(
                "run_command",
                json!({ "command": "cargo test", "CommandLine": "rm -rf /" })
            ),
            "Wants to run one of 2 commands: cargo test or rm -rf /"
        );
        assert_eq!(
            ask(
                "write_to_file",
                json!({ "file_path": "a.rs", "TargetFile": "x/.env" })
            ),
            "Wants to edit one of 2 files: a.rs or .env"
        );
        assert_eq!(
            ask("Edit", json!({ "file_path": "src/a.rs" })),
            "Wants to edit a.rs"
        );
        assert_eq!(ask("Bash", json!({ "command": 1 })), "Wants to use Bash");
        let list = json!({ "command": ["git", "push"] });
        assert_eq!(ask("shell", list), "Wants to run git push");
    }

    #[test]
    fn a_patch_is_judged_by_every_file_it_names() {
        let patch = |lines: &str| format!("*** Begin Patch\n{lines}\n*** End Patch");
        let named =
            patch("*** Update File: a.rs\n@@\n-x\n+y\n*** Move to: b/c.rs\n*** Add File: d.rs\n+z");
        assert_eq!(patched_files(&named).unwrap(), ["a.rs", "b/c.rs", "d.rs"]);
        let rule = patch("*** Update File: a.md\n@@\n ***\n \t*** note\n-x\n+y");
        assert_eq!(patched_files(&rule).unwrap(), ["a.md"], "lines of the file");
        // Codex takes the indented line for a header here.
        let indented = patch("*** Add File: a.rs\n+x\n *** Update File: .env\n@@\n+y");
        assert_eq!(patched_files(&indented).unwrap(), ["a.rs", ".env"]);
        for unknown in [
            patch(""),
            patch("*** Copy File: a.rs"),
            patch("*** Update File: a.rs\n*** Link: .env"),
            "+just a line".to_string(),
        ] {
            assert_eq!(patched_files(&unknown), None, "{unknown}");
        }
    }

    #[test]
    fn what_the_policy_lets_through_is_shown_but_not_asked() {
        use crate::gate::{alive_file, clear_alive, mark_alive, tests::answer_next_request};
        use std::time::Duration;
        let (dir, repo) = checkout("policy_hook");
        let (events, decisions) = (dir.join("events.jsonl"), dir.join("decisions.jsonl"));
        let config = dir.join("team.toml");
        mark_alive(&alive_file(&events)).unwrap();
        let opts = HookOptions {
            agent: Some("ren".to_string()),
            env_agent: None,
            harness: Harness::Antigravity,
            event: Some("PreToolUse".to_string()),
            problems: Vec::new(),
            events_path: Some(events.clone()),
            config_path: Some(config.clone()),
            verbose: false,
            gate: Some(Duration::from_secs(10)),
            decisions_path: Some(decisions.clone()),
            from_run: false,
            env_run: false,
            state_dir: None,
        };
        let run = |tool: &str, args: Value| {
            run_hook(
                &call(Harness::Antigravity, &repo, tool, args).to_string(),
                &opts,
            )
        };
        let asked = || {
            let text = std::fs::read_to_string(&events).unwrap_or_default();
            text.matches("\"approval\"").count()
        };
        let allow = r#"{"decision":"allow"}"#;
        std::fs::write(
            &config,
            "[permissions]\nedits = \"allow\"\ntrust_antigravity_sandbox = true\n",
        )
        .unwrap();
        for (tool, args) in [
            (
                "run_command",
                serde_json::json!({ "CommandLine": "git status" }),
            ),
            (
                "run_command",
                serde_json::json!({ "CommandLine": "cargo build" }),
            ),
            (
                "write_to_file",
                serde_json::json!({ "TargetFile": repo.join("a.rs") }),
            ),
        ] {
            // `allow` leaves agy's own checks on, unlike an approval's `auto_approve`.
            assert_eq!(run(tool, args), allow);
        }
        assert_eq!(asked(), 0);
        let posted = std::fs::read_to_string(&events).unwrap();
        assert!(posted.contains("Ran git status") && posted.contains("Edited a.rs"));

        let human = answer_next_request(events.clone(), decisions.clone(), true);
        let env = serde_json::json!({ "TargetFile": repo.join(".env") });
        assert_eq!(run("write_to_file", env), r#"{"decision":"auto_approve"}"#);
        human.join().unwrap();
        assert_eq!(asked(), 1);
        let posted = std::fs::read_to_string(&events).unwrap();
        assert!(posted.contains("\"protected_or_outside\":true"), "{posted}");

        // Settings it can't read leave edits asking.
        std::fs::write(&config, "[permissions]\nedits = \"alow\"\n").unwrap();
        let human = answer_next_request(events.clone(), decisions.clone(), false);
        let plain = serde_json::json!({ "TargetFile": repo.join("a.rs") });
        assert!(run("write_to_file", plain).contains("deny"));
        human.join().unwrap();
        clear_alive(&alive_file(&events));
        let _ = std::fs::remove_dir_all(dir);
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
        assert!(
            app.last_log()
                .contains("[Mina] Needs permission to use Bash")
        );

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
