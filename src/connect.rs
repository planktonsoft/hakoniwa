//! `hakoniwa connect` / `disconnect`: install or remove `hakoniwa hook` entries in a coding
//! agent's settings file, and make sure the agent has a profile in `hakoniwa.toml`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use crate::config::{AgentConfig, ConfigError, HexColor, StudioConfig};
use crate::flags::{Flag, Table};

/// A coding agent whose settings file `connect` can edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Claude,
    Gemini,
    Antigravity,
    Codex,
    OpenCode,
}

/// What `connect` knows about one coding agent.
struct Spec {
    /// The `harness` value for its `[[agents]]` entry, and its agent id without `--agent`.
    name: &'static str,
    /// The settings file, relative to the project.
    file: &'static str,
    /// The settings file with `--global`, relative to home.
    global_file: &'static str,
    /// Hook events to register, with the tool matcher for tool events.
    events: &'static [(&'static str, Option<&'static str>)],
}

/// One for each [`Target`], in its order.
const SPECS: [Spec; 5] = [
    Spec {
        name: "claude",
        file: ".claude/settings.json",
        global_file: ".claude/settings.json",
        events: &[
            ("PreToolUse", Some("*")),
            ("PermissionRequest", Some("*")),
            ("Notification", None),
            ("UserPromptSubmit", None),
            ("Stop", None),
        ],
    },
    Spec {
        name: "gemini",
        file: ".gemini/settings.json",
        global_file: ".gemini/settings.json",
        events: &[
            ("BeforeTool", Some(".*")),
            ("Notification", None),
            ("BeforeAgent", None),
            ("AfterAgent", None),
        ],
    },
    // Antigravity reads workspace hooks from `.agents/`, and user hooks from the config it
    // shares between its app and CLI (not `~/.gemini/antigravity-cli/`).
    Spec {
        name: "antigravity",
        file: ".agents/hooks.json",
        global_file: ".gemini/config/hooks.json",
        // No PostToolUse / PostInvocation: a process per call, and no station change.
        events: &[
            ("SessionStart", None),
            ("PreInvocation", None),
            ("PreToolUse", Some(".*")),
            ("Stop", None),
        ],
    },
    Spec {
        name: "codex",
        file: ".codex/hooks.json",
        global_file: ".codex/hooks.json",
        events: &[
            ("SessionStart", None),
            ("UserPromptSubmit", None),
            ("PreToolUse", Some("*")),
            ("PermissionRequest", Some("*")),
            ("Stop", None),
        ],
    },
    Spec {
        name: "opencode",
        file: ".opencode/plugins/hakoniwa.js",
        global_file: ".config/opencode/plugins/hakoniwa.js",
        // OpenCode uses a managed JavaScript plugin rather than JSON hook entries.
        events: &[],
    },
];

impl Target {
    fn spec(self) -> &'static Spec {
        &SPECS[self as usize]
    }
}

/// Header marker placed at the top of Hakoniwa's managed OpenCode plugin file.
const OPENCODE_MARKER: &str = "// hakoniwa-managed";

/// Builds the zero-dependency OpenCode plugin that forwards tool and session lifecycle
/// events to `hakoniwa hook --harness opencode`.
fn install_opencode(existing: &str, agent: &str, gate: bool) -> Result<String, ConfigError> {
    if !existing.trim().is_empty() && !is_managed_opencode(existing) {
        return Err(ConfigError::new(
            "opencode plugin already exists and isn't managed by Hakoniwa; move it aside first",
        ));
    }
    let agent_json = serde_json::to_string(agent)
        .map_err(|e| ConfigError::with_cause("failed to encode agent id", e))?;
    let gate_flag = if gate { "true" } else { "false" };
    // A template rather than `format!`, so the JavaScript stays plain JavaScript. The
    // gate goes in first: the agent id is user text and may itself contain `__GATE__`.
    Ok(OPENCODE_PLUGIN
        .replacen("__GATE__", gate_flag, 1)
        .replacen("__AGENT__", &agent_json, 1))
}

/// The managed OpenCode plugin, with `__AGENT__` and `__GATE__` for `connect` to fill in.
/// Its first line is [`OPENCODE_MARKER`].
const OPENCODE_PLUGIN: &str = include_str!("opencode_plugin.js");

fn is_managed_opencode(existing: &str) -> bool {
    existing.starts_with(OPENCODE_MARKER)
}

/// The top-level group Hakoniwa owns in an Antigravity `hooks.json`.
const ANTIGRAVITY_GROUP: &str = "hakoniwa";

/// How long Antigravity lets one of our hooks run, in seconds.
const ANTIGRAVITY_HOOK_TIMEOUT_SECS: u64 = 10;

/// Returns an Antigravity `hooks.json` with Hakoniwa's group for `agent` in it. The file's
/// top level is named groups; ours is `"hakoniwa"`, replaced in place, and every other
/// group is kept in its order.
///
/// Each command names its harness and event: agy before 1.5.4 sends no event name, and the
/// reply to `PreToolUse` has to be `{"decision":"allow"}` even when the payload can't be read.
/// The agent goes on the command line, since hooks may not see the user's environment.
///
/// With `gate`, `PreToolUse` waits for Y/N in Hakoniwa on edits and shell commands.
fn install_antigravity(existing: &str, agent: &str, gate: bool) -> Result<String, ConfigError> {
    let mut root = parse_settings(existing)?;
    let mut group = Map::new();
    for (event, matcher) in Target::Antigravity.spec().events {
        let command =
            format!("hakoniwa hook --harness antigravity --agent {agent} --event {event}");
        let hook = gated_hook(Target::Antigravity, event, &command, gate)
            .unwrap_or_else(|| hook_entry(&command, ANTIGRAVITY_HOOK_TIMEOUT_SECS));
        // Tool events take matcher groups; the others a flat list of handlers.
        let handlers = match matcher {
            Some(m) => json!([{ "matcher": m, "hooks": [hook] }]),
            None => json!([hook]),
        };
        group.insert(event.to_string(), handlers);
    }
    root.insert(ANTIGRAVITY_GROUP.to_string(), Value::Object(group));
    write_settings(&root)
}

fn hook_entry(command: &str, timeout: u64) -> Value {
    json!({ "type": "command", "command": command, "timeout": timeout })
}

/// The entry of a hook that waits for Y/N in Hakoniwa, if `gate` asks for one and `event`
/// is the one `target` asks permission with.
fn gated_hook(target: Target, event: &str, command: &str, gate: bool) -> Option<Value> {
    let timeout = match (target, event) {
        (Target::Claude | Target::Codex, "PermissionRequest") => GATE_HOOK_TIMEOUT_SECS,
        (Target::Antigravity, "PreToolUse") => GATE_HOOK_TIMEOUT_SECS,
        // Gemini CLI takes milliseconds.
        (Target::Gemini, "BeforeTool") => GATE_HOOK_TIMEOUT_SECS * 1000,
        _ => return None,
    };
    gate.then(|| hook_entry(&format!("{command} --gate"), timeout))
}

/// Returns an Antigravity `hooks.json` without Hakoniwa's group, or `None` when that group
/// was all the file held, so the file can go.
fn remove_antigravity(existing: &str) -> Result<Option<String>, ConfigError> {
    let mut root = parse_settings(existing)?;
    if root.shift_remove(ANTIGRAVITY_GROUP).is_some() && root.is_empty() {
        return Ok(None);
    }
    write_settings(&root).map(Some)
}

/// How long the harness lets a gated hook run, in seconds (Gemini CLI takes it in
/// milliseconds). Longer than the gate's own wait (`hook --gate`, 120 s), so the gate
/// answers or gives up first.
pub const GATE_HOOK_TIMEOUT_SECS: u64 = 180;

/// Returns `existing` settings JSON with Hakoniwa's hook entries for `agent` added.
/// Everything already in the file is kept, in its order; our entries go last.
/// With `gate`, Claude's `PermissionRequest` hook and Gemini's `BeforeTool` hook wait for
/// Y/N in Hakoniwa's approval gate.
pub fn install_hooks(
    target: Target,
    existing: &str,
    agent: &str,
    gate: bool,
) -> Result<String, ConfigError> {
    let mut root = parse_settings(existing)?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| ConfigError::new("settings 'hooks' is not a JSON object"))?;
    for (event, matcher) in target.spec().events {
        let groups = hooks
            .entry(event.to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| ConfigError::new(format!("settings hook '{event}' is not a list")))?;
        strip_managed(groups);
        groups.push(hook_group(target, event, *matcher, agent, gate));
    }
    write_settings(&root)
}

/// Our entry in an event's list of matcher groups.
fn hook_group(
    target: Target,
    event: &str,
    matcher: Option<&str>,
    agent: &str,
    gate: bool,
) -> Value {
    let command = match target {
        Target::Codex => format!("hakoniwa hook --harness codex --agent {agent}"),
        _ => format!("hakoniwa hook --agent {agent}"),
    };
    let hook = gated_hook(target, event, &command, gate)
        .unwrap_or_else(|| json!({ "type": "command", "command": command }));
    match matcher {
        Some(m) => json!({ "matcher": m, "hooks": [hook] }),
        None => json!({ "hooks": [hook] }),
    }
}

/// Returns `existing` settings JSON with every Hakoniwa hook entry removed. Events and the
/// `hooks` object are dropped only when our entries were all they held.
pub fn remove_hooks(existing: &str) -> Result<String, ConfigError> {
    let mut root = parse_settings(existing)?;
    if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        let had_events = !hooks.is_empty();
        hooks.retain(|_, groups| match groups.as_array_mut() {
            Some(list) => {
                let before = list.len();
                strip_managed(list);
                !(list.is_empty() && before > 0)
            }
            None => true,
        });
        if had_events && hooks.is_empty() {
            root.remove("hooks");
        }
    }
    write_settings(&root)
}

/// Options for one `hakoniwa connect` or `hakoniwa disconnect` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectOptions {
    /// `disconnect`: remove our hooks instead of adding them.
    pub remove: bool,
    pub targets: Vec<Target>,
    /// Agent id for the hooks; defaults to the target's name (`claude`, `gemini`).
    pub agent: Option<String>,
    /// Edit the user-level settings file instead of the project's.
    pub global: bool,
    /// Claude only: edit `.claude/settings.local.json`, the personal file git ignores.
    pub local: bool,
    /// Claude only: send permission prompts to Hakoniwa's approval gate (Y/N in the TUI).
    pub gate: bool,
    /// Print what would change without writing anything.
    pub dry_run: bool,
    pub config_path: Option<std::path::PathBuf>,
}

/// The folder a command works in: `home` with `--global`, else the project.
pub(crate) fn base_folder<'a>(
    global: bool,
    project: &'a Path,
    home: Option<&'a Path>,
) -> Result<&'a Path, ConfigError> {
    if !global {
        return Ok(project);
    }
    home.ok_or_else(|| ConfigError::new("--global needs $HOME to be set"))
}

/// Applies `opts` in `project` (or under `home` with `--global`) and returns a report of
/// what changed, file by file. With `dry_run` it writes nothing and shows each new file.
pub fn run(
    opts: &ConnectOptions,
    project: &Path,
    home: Option<&Path>,
) -> Result<String, ConfigError> {
    let base = base_folder(opts.global, project, home)?;
    let mut report = String::new();
    opts.targets
        .iter()
        .try_for_each(|target| change_hooks(&mut report, opts, *target, base))?;
    if !opts.remove {
        add_to_roster(&mut report, opts, project)?;
    }
    Ok(report)
}

/// A file `connect` may change.
struct Edited {
    path: PathBuf,
    /// How the report names it.
    label: String,
    current: Option<String>,
}

impl Edited {
    fn read(path: PathBuf, label: String) -> Result<Self, ConfigError> {
        let current = read_optional(&path)?;
        Ok(Self {
            path,
            label,
            current,
        })
    }

    fn text(&self) -> &str {
        self.current.as_deref().unwrap_or("")
    }
}

/// What to do with a settings file.
enum Change {
    /// Nothing, for this reason.
    Keep(&'static str),
    /// Delete it: only our hooks were in it.
    Remove,
    Write(String),
}

/// Adds our hooks to `target`'s settings file below `base`, or takes them out.
fn change_hooks(
    report: &mut String,
    opts: &ConnectOptions,
    target: Target,
    base: &Path,
) -> Result<(), ConfigError> {
    let (rel, label) = settings_file(opts, target);
    let file = Edited::read(base.join(rel), label)?;
    let change = if opts.remove {
        removal(target, file.current.as_deref())?
    } else {
        Change::Write(install(
            target,
            file.text(),
            agent_id(opts, target),
            opts.gate,
        )?)
    };
    carry_out(report, opts, target, &file, change)
}

fn carry_out(
    report: &mut String,
    opts: &ConnectOptions,
    target: Target,
    file: &Edited,
    change: Change,
) -> Result<(), ConfigError> {
    match change {
        Change::Keep(why) => {
            report.push_str(&format!("unchanged {} ({why})\n", file.label));
            Ok(())
        }
        Change::Remove => remove_file(report, file, opts.dry_run),
        Change::Write(next) => write_hooks(report, opts, target, file, next),
    }
}

fn write_hooks(
    report: &mut String,
    opts: &ConnectOptions,
    target: Target,
    file: &Edited,
    next: String,
) -> Result<(), ConfigError> {
    apply(report, file, next, opts.dry_run)?;
    if target == Target::Antigravity && !opts.remove && !opts.global {
        report.push_str(
            "note: Antigravity reads .agents/hooks.json only in a folder you trust in Antigravity\n",
        );
    }
    Ok(())
}

/// `target`'s settings file, relative to the base folder, and how the report names it.
fn settings_file(opts: &ConnectOptions, target: Target) -> (&'static str, String) {
    if opts.global {
        let file = target.spec().global_file;
        return (file, format!("~/{file}"));
    }
    let file = if opts.local && target == Target::Claude {
        ".claude/settings.local.json"
    } else {
        target.spec().file
    };
    (file, file.to_string())
}

fn agent_id(opts: &ConnectOptions, target: Target) -> &str {
    opts.agent.as_deref().unwrap_or(target.spec().name)
}

/// The settings file's text with our hooks in it.
fn install(target: Target, existing: &str, agent: &str, gate: bool) -> Result<String, ConfigError> {
    match target {
        Target::Antigravity => install_antigravity(existing, agent, gate),
        Target::OpenCode => install_opencode(existing, agent, gate),
        _ => install_hooks(target, existing, agent, gate),
    }
}

/// What takes our hooks out of a settings file.
fn removal(target: Target, current: Option<&str>) -> Result<Change, ConfigError> {
    let Some(text) = current else {
        return Ok(Change::Keep("no file"));
    };
    match target {
        Target::Antigravity => {
            remove_antigravity(text).map(|left| left.map_or(Change::Remove, Change::Write))
        }
        Target::OpenCode => Ok(remove_opencode(text)),
        _ => remove_hooks(text).map(Change::Write),
    }
}

fn remove_opencode(existing: &str) -> Change {
    if is_managed_opencode(existing) {
        Change::Remove
    } else {
        Change::Keep("not managed by Hakoniwa")
    }
}

/// The `hakoniwa.toml` to add agents to, and how the report names it.
fn roster_file(opts: &ConnectOptions, project: &Path) -> (PathBuf, String) {
    match &opts.config_path {
        Some(p) => (p.clone(), p.display().to_string()),
        None => (project.join("hakoniwa.toml"), "hakoniwa.toml".to_string()),
    }
}

/// Gives every connected agent an `[[agents]]` entry in `hakoniwa.toml`.
fn add_to_roster(
    report: &mut String,
    opts: &ConnectOptions,
    project: &Path,
) -> Result<(), ConfigError> {
    let (path, label) = roster_file(opts, project);
    let file = Edited::read(path, label)?;
    let mut next = file.text().to_string();
    for target in &opts.targets {
        next = ensure_agent(&next, agent_id(opts, *target), target.spec().name)?;
    }
    if file.current.is_none() {
        let first = opts.targets.first().map(|t| agent_id(opts, *t));
        next.push_str(&first.map(new_file_examples).unwrap_or_default());
    }
    apply(report, &file, next, opts.dry_run)
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ConfigError::with_cause(
            format!("failed to read '{}'", path.display()),
            e,
        )),
    }
}

/// Deletes a settings file that held only Hakoniwa's hooks, and its folder if that is left
/// empty.
fn remove_file(report: &mut String, file: &Edited, dry_run: bool) -> Result<(), ConfigError> {
    let Edited { path, label, .. } = file;
    if dry_run {
        report.push_str(&format!(
            "would remove {label} (only Hakoniwa's hooks were in it)\n"
        ));
        return Ok(());
    }
    fs::remove_file(path).map_err(|e| {
        ConfigError::with_cause(format!("failed to remove '{}'", path.display()), e)
    })?;
    if let Some(parent) = path.parent() {
        // Fails, and is meant to, when the folder holds anything else.
        let _ = fs::remove_dir(parent);
    }
    report.push_str(&format!(
        "removed {label} (only Hakoniwa's hooks were in it)\n"
    ));
    Ok(())
}

/// Writes `next` to `file` when it differs from what is there, and says what happened.
fn apply(
    report: &mut String,
    file: &Edited,
    next: String,
    dry_run: bool,
) -> Result<(), ConfigError> {
    let label = &file.label;
    if file.current.as_ref() == Some(&next) {
        report.push_str(&format!("unchanged {label}\n"));
        return Ok(());
    }
    let verb = file.current.as_ref().map_or("create", |_| "update");
    if dry_run {
        let lines: String = next.lines().map(|l| format!("    {l}\n")).collect();
        report.push_str(&format!("would {verb} {label}:\n{lines}"));
        return Ok(());
    }
    write_file(&file.path, &next)?;
    report.push_str(&format!("{verb}d {label}\n"));
    Ok(())
}

fn write_file(path: &Path, text: &str) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| {
            ConfigError::with_cause(format!("failed to create '{}'", parent.display()), e)
        })?;
    }
    fs::write(path, text)
        .map_err(|e| ConfigError::with_cause(format!("failed to write '{}'", path.display()), e))
}

const FLAGS: Table<ConnectOptions> = Table {
    kind: "flag",
    word: Some(|o, name| {
        if !o.targets.is_empty() {
            return Err(ConfigError::new(format!("unexpected argument '{name}'")));
        }
        o.targets = parse_targets(&name)?;
        Ok(())
    }),
    flags: &[
        Flag::value(&["--agent", "-a"], |o, v| {
            o.agent = Some(v);
            Ok(())
        }),
        Flag::value(&["--config", "-c"], |o, v| {
            o.config_path = Some(v.into());
            Ok(())
        }),
        Flag::on(&["--global", "-g"], |o| o.global = true),
        Flag::on(&["--local", "-l"], |o| o.local = true),
        Flag::on(&["--gate"], |o| o.gate = true),
        Flag::on(&["--dry-run", "-n"], |o| o.dry_run = true),
    ],
};

const TARGET_NAMES: &[(&[&str], &[Target])] = &[
    (&["claude", "claude-code"], &[Target::Claude]),
    (&["gemini", "gemini-cli"], &[Target::Gemini]),
    (&["antigravity", "agy"], &[Target::Antigravity]),
    (&["codex", "codex-cli"], &[Target::Codex]),
    (&["opencode", "open-code"], &[Target::OpenCode]),
    (
        &["all"],
        &[
            Target::Claude,
            Target::Gemini,
            Target::Antigravity,
            Target::Codex,
            Target::OpenCode,
        ],
    ),
];

fn parse_targets(raw: &str) -> Result<Vec<Target>, ConfigError> {
    let name = raw.to_ascii_lowercase();
    TARGET_NAMES
        .iter()
        .find(|(names, _)| names.contains(&name.as_str()))
        .map(|(_, targets)| targets.to_vec())
        .ok_or_else(|| {
            ConfigError::new(format!(
                "unknown agent '{name}' (expected claude, gemini, antigravity, codex, opencode, or all)"
            ))
        })
}

/// Parses the arguments after `connect` / `disconnect`.
pub fn parse_args(remove: bool, args: &[String]) -> Result<ConnectOptions, ConfigError> {
    let mut opts = ConnectOptions {
        remove,
        targets: Vec::new(),
        agent: None,
        global: false,
        local: false,
        gate: false,
        dry_run: false,
        config_path: None,
    };
    FLAGS.parse(args, &mut opts)?;
    match conflict(&opts) {
        Some(problem) => Err(ConfigError::new(problem)),
        None => Ok(opts),
    }
}

/// The first thing wrong with the options taken together.
fn conflict(opts: &ConnectOptions) -> Option<&'static str> {
    // Antigravity's project file is already the personal choice: `--local` means it too.
    let no_local = opts
        .targets
        .iter()
        .any(|t| matches!(t, Target::Gemini | Target::Codex | Target::OpenCode));
    let conflicts = [
        (
            opts.targets.is_empty(),
            "name the agent to connect: claude, gemini, antigravity, codex, opencode, or all",
        ),
        (
            opts.agent.is_some() && opts.targets.len() > 1,
            "--agent needs one target; connect each agent separately",
        ),
        (
            opts.local && no_local,
            "--local is only for claude (.claude/settings.local.json) and antigravity (.agents/hooks.json)",
        ),
        (
            opts.gate && opts.remove,
            "--gate is for connect; disconnect removes the gated hooks too",
        ),
        (
            opts.local && opts.global,
            "use --local or --global, not both",
        ),
    ];
    conflicts
        .iter()
        .find(|(wrong, _)| *wrong)
        .map(|(_, problem)| *problem)
}

/// Outfit colours for agents added by `connect`, tried in order until one is unused.
const OUTFITS: [HexColor; 8] = [
    HexColor::from_rgb(112, 198, 255),
    HexColor::from_rgb(255, 134, 180),
    HexColor::from_rgb(138, 232, 168),
    HexColor::from_rgb(255, 202, 112),
    HexColor::from_rgb(186, 152, 255),
    HexColor::from_rgb(255, 120, 96),
    HexColor::from_rgb(96, 220, 220),
    HexColor::from_rgb(230, 230, 120),
];

/// Ends a `hakoniwa.toml` that `connect` creates: settings to uncomment, none of them set.
fn new_file_examples(role: &str) -> String {
    format!("{BUDGET_EXAMPLE}{}", pipeline_example(role))
}

/// How to set a budget. It says what counts, as a team on Codex may never reach one.
const BUDGET_EXAMPLE: &str = "
# To limit what runs spend, set a budget in USD. The header warns near it, and once it is
# spent a pipeline starts no new ticket or fix round. Both count reported and estimated cost
# (see `[pricing]` in the README). Unpriced usage isn't counted: the header and the stop
# messages name the harnesses it leaves out, such as `excl. Codex`.
#
# [studio]
# budget_usd = 20.0
";

/// Example `[[pipeline]]` stages, with `role` as their agent.
/// Stages are the project's own choice, so `connect` writes none; this shows how to add them.
fn pipeline_example(role: &str) -> String {
    let role = toml_string(role);
    format!(
        r#"
# To hand work from agent to agent with `/pipeline <input>`, add stages. Each stage's
# role is an agent Hakoniwa can start (harness = "claude", "gemini", "antigravity",
# "codex", or "opencode"). See docs/cookbook.md.
#
# [[pipeline]]
# name = "build"
# role = {role}
# skill = "tdd"      # optional
#
# [[pipeline]]
# name = "check"
# role = {role}
# prompt = "Run the tests. Don't change the code; report what fails."
# gate = true        # ask before finishing
"#
    )
}

/// Returns `hakoniwa.toml` text with an `[[agents]]` entry for `id`, run by `harness`,
/// appended, unless the roster already has that id (compared without case). Existing text
/// is kept byte for byte. An empty `existing` gives a new roster holding just this agent.
pub fn ensure_agent(existing: &str, id: &str, harness: &str) -> Result<String, ConfigError> {
    let roster = read_roster(existing)?;
    if roster.iter().any(|a| a.id.eq_ignore_ascii_case(id)) {
        return Ok(existing.to_string());
    }
    let gap = gap_after(existing);
    let entry = roster_entry(&roster, id, harness);
    Ok(format!("{existing}{gap}{entry}"))
}

/// What puts an empty line between `text` and what is added to it.
fn gap_after(text: &str) -> &'static str {
    match text {
        "" => "",
        _ if text.ends_with('\n') => "\n",
        _ => "\n\n",
    }
}

/// The agents `hakoniwa.toml` lists itself. Without `[[agents]]` the loader falls back to the
/// demo roster; that isn't the file's.
fn read_roster(text: &str) -> Result<Vec<AgentConfig>, ConfigError> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| ConfigError::with_cause("hakoniwa.toml is not valid TOML", e))?;
    let cfg = StudioConfig::parse_toml(text)?;
    Ok(if doc.contains_key("agents") {
        cfg.agents
    } else {
        Vec::new()
    })
}

/// An `[[agents]]` entry with a hotkey and an outfit nobody in `roster` has.
fn roster_entry(roster: &[AgentConfig], id: &str, harness: &str) -> String {
    let hotkey = ('1'..='9')
        .find(|k| roster.iter().all(|a| a.hotkey != Some(*k)))
        .map(|k| format!("hotkey = \"{k}\"\n"))
        .unwrap_or_default();
    let outfit = OUTFITS
        .iter()
        .find(|c| roster.iter().all(|a| a.outfit != **c))
        .unwrap_or(&OUTFITS[roster.len() % OUTFITS.len()]);
    let [r, g, b] = outfit.0;
    let mut name: String = id.chars().take(1).flat_map(char::to_uppercase).collect();
    name.extend(id.chars().skip(1));
    format!(
        "[[agents]]\nid = {}\nname = {}\nstation = \"Lounge\"\nharness = {}\n{hotkey}\
         outfit = \"#{r:02X}{g:02X}{b:02X}\"\n",
        toml_string(id),
        toml_string(&name),
        toml_string(harness),
    )
}

/// A TOML basic string literal.
fn toml_string(s: &str) -> String {
    let escaped: String = s
        .chars()
        .flat_map(|c| match c {
            '"' => vec!['\\', '"'],
            '\\' => vec!['\\', '\\'],
            c if c.is_control() => vec![],
            c => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

/// Prefix of every hook command Hakoniwa installs; how `connect` recognises its own entries.
const MANAGED_PREFIX: &str = "hakoniwa hook";

fn is_managed(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.trim_start().starts_with(MANAGED_PREFIX))
}

/// Removes Hakoniwa's hook commands from an event's groups, and any group left empty by that.
/// Groups and hooks that are not Hakoniwa's are left exactly as they were.
fn strip_managed(groups: &mut Vec<Value>) {
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !is_managed(h));
        !(hooks.is_empty() && before > 0)
    });
}

/// Parses a settings file; an empty or missing file is an empty object.
fn parse_settings(text: &str) -> Result<Map<String, Value>, ConfigError> {
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(ConfigError::new("settings file is not a JSON object")),
        Err(e) => Err(ConfigError::with_cause(
            "settings file is not valid JSON",
            e,
        )),
    }
}

fn write_settings(root: &Map<String, Value>) -> Result<String, ConfigError> {
    let mut text = serde_json::to_string_pretty(root)
        .map_err(|e| ConfigError::with_cause("failed to write settings JSON", e))?;
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn every_target_has_its_spec() {
        for (i, target) in parse_targets("all").unwrap().into_iter().enumerate() {
            // Doesn't compile until a new target is added here, a reminder that it needs a
            // spec, and a place in `TARGET_NAMES`, too.
            let name = match target {
                Target::Claude => "claude",
                Target::Gemini => "gemini",
                Target::Antigravity => "antigravity",
                Target::Codex => "codex",
                Target::OpenCode => "opencode",
            };
            assert_eq!(target.spec().name, name);
            assert_eq!(target as usize, i, "{name}");
        }
        assert_eq!(parse_targets("all").unwrap().len(), SPECS.len());
    }

    #[test]
    fn settings_that_arent_a_json_object_are_left_alone() {
        let err = |text: &str| {
            install_hooks(Target::Claude, text, "mina", false)
                .unwrap_err()
                .to_string()
        };
        assert!(err("{oops").contains("not valid JSON"));
        assert!(err("[1]").contains("not a JSON object"));
        assert!(err(r#"{"hooks": 1}"#).contains("'hooks' is not a JSON object"));
        assert!(err(r#"{"hooks": {"Stop": 1}}"#).contains("'Stop' is not a list"));
    }

    #[test]
    fn connecting_claude_to_a_project_without_settings() {
        let out = parse(&install_hooks(Target::Claude, "", "mina", false).unwrap());
        let cmd = json!([{ "type": "command", "command": "hakoniwa hook --agent mina" }]);
        assert_eq!(
            out,
            json!({ "hooks": {
                "PreToolUse":        [{ "matcher": "*", "hooks": cmd }],
                "PermissionRequest": [{ "matcher": "*", "hooks": cmd }],
                "Notification":      [{ "hooks": cmd }],
                "UserPromptSubmit":  [{ "hooks": cmd }],
                "Stop":              [{ "hooks": cmd }],
            }})
        );
    }

    const USER_SETTINGS: &str = r#"{
  "permissions": { "allow": ["Bash(cargo test:*)"] },
  "model": "opus",
  "hooks": {
    "Stop": [{ "hooks": [{ "type": "command", "command": "./notify.sh" }] }],
    "PostToolUse": [{ "matcher": "Edit", "hooks": [{ "type": "command", "command": "cargo fmt" }] }]
  }
}"#;

    #[test]
    fn connecting_keeps_existing_settings_and_hooks_in_order() {
        let text = install_hooks(Target::Claude, USER_SETTINGS, "mina", false).unwrap();
        let out = parse(&text);
        assert_eq!(out["permissions"], parse(USER_SETTINGS)["permissions"]);
        assert_eq!(out["model"], "opus");
        assert_eq!(
            out["hooks"]["PostToolUse"],
            parse(USER_SETTINGS)["hooks"]["PostToolUse"]
        );
        // The user's own Stop hook stays first; ours is added after it.
        let stop = out["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "./notify.sh");
        assert_eq!(stop[1]["hooks"][0]["command"], "hakoniwa hook --agent mina");
        // Keys keep the file's order, so a diff of the file stays small.
        let keys: Vec<&str> = out
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["permissions", "model", "hooks"]);
    }

    #[test]
    fn connecting_twice_changes_nothing_and_a_new_agent_replaces_ours() {
        let once = install_hooks(Target::Claude, USER_SETTINGS, "mina", false).unwrap();
        let twice = install_hooks(Target::Claude, &once, "mina", false).unwrap();
        assert_eq!(once, twice);

        let other = parse(&install_hooks(Target::Claude, &once, "ren", false).unwrap());
        let stop = other["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "./notify.sh");
        assert_eq!(stop[1]["hooks"][0]["command"], "hakoniwa hook --agent ren");
    }

    #[test]
    fn disconnecting_removes_only_our_entries() {
        let connected = install_hooks(Target::Claude, USER_SETTINGS, "mina", false).unwrap();
        let back = parse(&remove_hooks(&connected).unwrap());
        assert_eq!(back, parse(USER_SETTINGS));

        // A hook group that mixes ours with the user's keeps the user's command.
        let mixed = r#"{"hooks":{"Stop":[{"hooks":[
            {"type":"command","command":"hakoniwa hook --agent mina"},
            {"type":"command","command":"./notify.sh"}]}]}}"#;
        let out = parse(&remove_hooks(mixed).unwrap());
        assert_eq!(
            out,
            json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"./notify.sh"}]}]}})
        );

        // Nothing of ours left: no empty "hooks" object is left behind either.
        let only_ours = install_hooks(Target::Claude, "", "mina", false).unwrap();
        assert_eq!(parse(&remove_hooks(&only_ours).unwrap()), json!({}));
    }

    #[test]
    fn connecting_with_the_gate_routes_only_permission_requests_to_it() {
        let out = parse(&install_hooks(Target::Claude, "", "mina", true).unwrap());
        let hooks = &out["hooks"];
        assert_eq!(
            hooks["PermissionRequest"],
            json!([{ "matcher": "*", "hooks": [{
                "type": "command",
                "command": "hakoniwa hook --agent mina --gate",
                "timeout": GATE_HOOK_TIMEOUT_SECS,
            }]}])
        );
        assert_eq!(
            hooks["Stop"][0]["hooks"][0]["command"],
            "hakoniwa hook --agent mina"
        );

        // Connecting again without --gate swaps the gated hook back, and disconnect removes it.
        let plain = install_hooks(Target::Claude, &out.to_string(), "mina", false).unwrap();
        let plain = parse(&plain);
        assert_eq!(
            plain["hooks"]["PermissionRequest"][0]["hooks"],
            json!([{ "type": "command", "command": "hakoniwa hook --agent mina" }])
        );
        let gated = install_hooks(Target::Claude, "", "mina", true).unwrap();
        assert_eq!(parse(&remove_hooks(&gated).unwrap()), json!({}));
    }

    #[test]
    fn gemini_and_antigravity_gate_their_tool_hook() {
        // Gemini's hook timeout is in milliseconds.
        let out = parse(&install_hooks(Target::Gemini, "", "ren", true).unwrap());
        assert_eq!(
            out["hooks"]["BeforeTool"],
            json!([{ "matcher": ".*", "hooks": [{
                "type": "command",
                "command": "hakoniwa hook --agent ren --gate",
                "timeout": GATE_HOOK_TIMEOUT_SECS * 1000,
            }]}])
        );
        assert_eq!(
            out["hooks"]["AfterAgent"][0]["hooks"][0]["command"],
            "hakoniwa hook --agent ren"
        );
        let plain = parse(&install_hooks(Target::Gemini, &out.to_string(), "ren", false).unwrap());
        assert_eq!(
            plain["hooks"]["BeforeTool"][0]["hooks"],
            json!([{ "type": "command", "command": "hakoniwa hook --agent ren" }])
        );

        let out = parse(&install_antigravity("", "agy", true).unwrap());
        assert_eq!(
            out["hakoniwa"]["PreToolUse"],
            json!([{ "matcher": ".*", "hooks": [{
                "type": "command",
                "command": "hakoniwa hook --harness antigravity --agent agy --event PreToolUse --gate",
                "timeout": GATE_HOOK_TIMEOUT_SECS,
            }]}])
        );
        assert_eq!(out["hakoniwa"]["Stop"][0]["timeout"], 10);
        assert_eq!(remove_antigravity(&out.to_string()).unwrap(), None);
    }

    #[test]
    fn connecting_gemini_registers_its_own_events() {
        let out = parse(&install_hooks(Target::Gemini, "", "ren", false).unwrap());
        let cmd = json!([{ "type": "command", "command": "hakoniwa hook --agent ren" }]);
        assert_eq!(
            out,
            json!({ "hooks": {
                "BeforeTool":   [{ "matcher": ".*", "hooks": cmd }],
                "Notification": [{ "hooks": cmd }],
                "BeforeAgent":  [{ "hooks": cmd }],
                "AfterAgent":   [{ "hooks": cmd }],
            }})
        );
    }

    /// Someone's own Antigravity hooks, in their order.
    const AGY_HOOKS: &str = r#"{
  "safety-gate": {
    "enabled": true,
    "PreToolUse": [{ "matcher": "run_command", "hooks": [{ "type": "command", "command": "./gate.py" }] }]
  },
  "notify": { "Stop": [{ "type": "command", "command": "./ding.sh" }] }
}"#;

    #[test]
    fn connecting_antigravity_writes_one_group_of_its_own() {
        let out = parse(&install_antigravity("", "agy", false).unwrap());
        let cmd = |event: &str| {
            json!({
                "type": "command",
                "command": format!("hakoniwa hook --harness antigravity --agent agy --event {event}"),
                "timeout": 10,
            })
        };
        assert_eq!(
            out,
            json!({ "hakoniwa": {
                "SessionStart":  [cmd("SessionStart")],
                "PreInvocation": [cmd("PreInvocation")],
                "PreToolUse":    [{ "matcher": ".*", "hooks": [cmd("PreToolUse")] }],
                "Stop":          [cmd("Stop")],
            }})
        );
    }

    #[test]
    fn antigravity_connect_keeps_other_groups_and_is_idempotent() {
        let once = install_antigravity(AGY_HOOKS, "agy", false).unwrap();
        let out = parse(&once);
        let keys: Vec<&str> = out
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["safety-gate", "notify", "hakoniwa"]);
        assert_eq!(out["safety-gate"], parse(AGY_HOOKS)["safety-gate"]);
        assert_eq!(install_antigravity(&once, "agy", false).unwrap(), once);

        // Another agent replaces our group where it stands.
        let moved = r#"{"hakoniwa":{"Stop":[]},"notify":{}}"#;
        let out = parse(&install_antigravity(moved, "ren", false).unwrap());
        let keys: Vec<&str> = out
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["hakoniwa", "notify"]);
        assert!(
            out["hakoniwa"]["Stop"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--agent ren")
        );

        // Disconnect takes our group out and leaves the rest exactly as it was.
        let back = remove_antigravity(&once).unwrap().unwrap();
        assert_eq!(parse(&back), parse(AGY_HOOKS));
        let keys: Vec<String> = parse(&back).as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["safety-gate", "notify"]);
        // A file that held only our group can go.
        let ours = install_antigravity("", "agy", false).unwrap();
        assert_eq!(remove_antigravity(&ours).unwrap(), None);
    }

    #[test]
    fn connect_and_disconnect_antigravity_in_a_real_project() {
        use std::fs;
        let dir = temp_dir("connect_agy");
        let (project, home) = (dir.join("project"), dir.join("home"));
        fs::create_dir_all(&project).unwrap();
        let file = project.join(".agents/hooks.json");
        let mut o = opts(false, false);
        o.targets = vec![Target::Antigravity];

        let plan = run(
            &ConnectOptions {
                dry_run: true,
                ..o.clone()
            },
            &project,
            None,
        )
        .unwrap();
        assert!(plan.contains("would create .agents/hooks.json"), "{plan}");
        assert!(!file.exists(), "a dry run writes nothing");

        let report = run(&o, &project, None).unwrap();
        assert!(report.contains("created .agents/hooks.json"), "{report}");
        assert!(report.contains("trust"), "{report}");
        let cfg = StudioConfig::load_file(&project.join("hakoniwa.toml")).unwrap();
        assert_eq!(cfg.agents[0].id, "antigravity");
        let again = run(&o, &project, None).unwrap();
        assert!(again.contains("unchanged .agents/hooks.json"), "{again}");

        // Disconnect: the file held only our group, so it goes, with its empty folder.
        o.remove = true;
        let plan = run(
            &ConnectOptions {
                dry_run: true,
                ..o.clone()
            },
            &project,
            None,
        )
        .unwrap();
        assert!(plan.contains("would remove .agents/hooks.json"), "{plan}");
        assert!(file.exists());
        let report = run(&o, &project, None).unwrap();
        assert!(report.contains("removed .agents/hooks.json"), "{report}");
        assert!(!project.join(".agents").exists());
        let again = run(&o, &project, None).unwrap();
        assert!(
            again.contains("unchanged .agents/hooks.json (no file)"),
            "{again}"
        );

        // With other groups in it, the file stays, holding just those.
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, AGY_HOOKS).unwrap();
        o.remove = false;
        run(&o, &project, None).unwrap();
        o.remove = true;
        run(&o, &project, None).unwrap();
        assert_eq!(parse(&fs::read_to_string(&file).unwrap()), parse(AGY_HOOKS));

        // --global writes the hooks Antigravity's app and CLI share.
        o.remove = false;
        o.global = true;
        let report = run(&o, &project, Some(&home)).unwrap();
        assert!(
            report.contains("created ~/.gemini/config/hooks.json"),
            "{report}"
        );
        assert!(!report.contains("trust"), "{report}");
        assert!(home.join(".gemini/config/hooks.json").is_file());
        assert!(!home.join(".gemini/settings.json").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    use crate::config::StudioConfig;

    const ROSTER: &str = r##"# my studio
[studio]
title = "MY TEAM"

[[agents]]
id = "sora"
name = "Sora"
hotkey = "1"
outfit = "#70C6FF"

[[agents]]
id = "mina"
hotkey = "2"
outfit = "#FF86B4"
"##;

    #[test]
    fn a_new_agent_is_appended_with_its_own_colour_and_hotkey() {
        let text = ensure_agent(ROSTER, "claude", "claude").unwrap();
        assert!(
            text.starts_with(ROSTER),
            "existing roster text must stay as it was"
        );

        let cfg = StudioConfig::parse_toml(&text).unwrap();
        assert_eq!(cfg.title, "MY TEAM");
        let ids: Vec<&str> = cfg.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["sora", "mina", "claude"]);
        let claude = &cfg.agents[2];
        assert_eq!(claude.name, "Claude");
        assert_eq!(claude.hotkey, Some('3'));
        assert!(cfg.agents[..2].iter().all(|a| a.outfit != claude.outfit));
    }

    #[test]
    fn an_agent_already_in_the_roster_is_left_alone() {
        assert_eq!(ensure_agent(ROSTER, "mina", "claude").unwrap(), ROSTER);
        assert_eq!(ensure_agent(ROSTER, "SORA", "claude").unwrap(), ROSTER);
    }

    #[test]
    fn a_missing_roster_is_created_with_just_that_agent() {
        let text = ensure_agent("", "gemini", "gemini").unwrap();
        let cfg = StudioConfig::parse_toml(&text).unwrap();
        let ids: Vec<&str> = cfg.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["gemini"]);
        assert_eq!(cfg.agents[0].hotkey, Some('1'));
        assert_eq!(cfg.agents[0].harness, Some(crate::config::Harness::Gemini));
    }

    #[test]
    fn a_connected_project_can_run_its_agent_and_has_no_demo_stages() {
        use crate::app::{AgentAction, App, RunAction};
        let dir = temp_dir("connect_ready");
        let mut o = opts(false, false);
        o.targets = vec![Target::Claude];
        run(&o, &dir, None).unwrap();
        let text = std::fs::read_to_string(dir.join("hakoniwa.toml")).unwrap();
        assert!(text.contains("harness = \"claude\""), "{text}");
        // A new file shows how to add stages, without adding any.
        assert!(
            text.contains("# [[pipeline]]") && text.contains("# role = \"claude\""),
            "{text}"
        );
        // It says what a budget counts, without setting one.
        assert!(
            text.contains("# budget_usd = 20.0")
                && text.contains("reported and estimated cost")
                && text.contains("Unpriced usage isn't counted"),
            "{text}"
        );

        let cfg = StudioConfig::load_file(&dir.join("hakoniwa.toml")).unwrap();
        assert_eq!(cfg.budget_usd, None);
        assert!(
            cfg.pipeline.is_empty(),
            "no demo stages for a connected roster"
        );
        let mut app = App::from_config(&cfg);
        app.input.set("/run @claude say hi");
        app.submit_command();
        assert!(
            matches!(app.take_run_actions().as_slice(), [RunAction::Agent(AgentAction::Run { agent, .. })] if agent == "claude"),
            "{}",
            app.last_log()
        );
        app.input.set("/pipeline fix the bug");
        app.submit_command();
        assert!(app.last_log().contains("no stages"), "{}", app.last_log());

        // Connecting a second agent adds it with its own harness, and no second example.
        o.targets = vec![Target::Gemini];
        run(&o, &dir, None).unwrap();
        let text = std::fs::read_to_string(dir.join("hakoniwa.toml")).unwrap();
        assert!(text.contains("harness = \"gemini\""), "{text}");
        assert_eq!(text.matches("# [[pipeline]]").count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_already_in_the_roster_keeps_its_entry_and_no_example_is_added() {
        let dir = temp_dir("connect_existing");
        std::fs::write(dir.join("hakoniwa.toml"), ROSTER).unwrap();
        let mut o = opts(false, false);
        o.targets = vec![Target::Claude];
        o.agent = Some("mina".to_string());
        run(&o, &dir, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hakoniwa.toml")).unwrap(),
            ROSTER
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hakoniwa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn opts(remove: bool, dry_run: bool) -> ConnectOptions {
        ConnectOptions {
            remove,
            targets: vec![Target::Claude, Target::Gemini],
            agent: None,
            global: false,
            local: false,
            gate: false,
            dry_run,
            config_path: None,
        }
    }

    #[test]
    fn connect_twice_then_disconnect_in_a_real_project() {
        use std::fs;
        let dir = temp_dir("connect_e2e");
        let claude_file = dir.join(".claude/settings.json");
        let gemini_file = dir.join(".gemini/settings.json");
        let roster_file = dir.join("hakoniwa.toml");
        fs::create_dir_all(claude_file.parent().unwrap()).unwrap();
        fs::write(&claude_file, USER_SETTINGS).unwrap();
        fs::write(&roster_file, ROSTER).unwrap();
        let read = |p: &std::path::Path| fs::read_to_string(p).unwrap();

        // Connect: both settings files get our hooks, the roster gets both agents.
        let report = run(&opts(false, false), &dir, None).unwrap();
        assert!(report.contains("updated .claude/settings.json"), "{report}");
        assert!(report.contains("created .gemini/settings.json"), "{report}");
        assert!(report.contains("updated hakoniwa.toml"), "{report}");
        let claude = parse(&read(&claude_file));
        assert_eq!(claude["model"], "opus");
        assert_eq!(
            claude["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "hakoniwa hook --agent claude"
        );
        assert_eq!(
            parse(&read(&gemini_file))["hooks"]["BeforeTool"][0]["hooks"][0]["command"],
            "hakoniwa hook --agent gemini"
        );
        let cfg = StudioConfig::load_file(&roster_file).unwrap();
        let ids: Vec<&str> = cfg.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["sora", "mina", "claude", "gemini"]);

        // Connect again: nothing changes on disk.
        let snapshot = (read(&claude_file), read(&gemini_file), read(&roster_file));
        let again = run(&opts(false, false), &dir, None).unwrap();
        assert!(again.contains("unchanged .claude/settings.json"), "{again}");
        assert_eq!(
            snapshot,
            (read(&claude_file), read(&gemini_file), read(&roster_file))
        );

        // A dry run reports the plan and writes nothing.
        let plan = run(&opts(true, true), &dir, None).unwrap();
        assert!(
            plan.contains("would update .claude/settings.json"),
            "{plan}"
        );
        assert_eq!(
            snapshot,
            (read(&claude_file), read(&gemini_file), read(&roster_file))
        );

        // Disconnect: the user's settings are back; the roster keeps its agents.
        run(&opts(true, false), &dir, None).unwrap();
        assert_eq!(parse(&read(&claude_file)), parse(USER_SETTINGS));
        assert_eq!(parse(&read(&gemini_file)), json!({}));
        assert_eq!(read(&roster_file), snapshot.2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_connect_uses_the_personal_claude_settings() {
        use std::fs;
        let dir = temp_dir("connect_local");
        let shared = dir.join(".claude/settings.json");
        let local = dir.join(".claude/settings.local.json");
        let mut o = opts(false, false);
        o.targets = vec![Target::Claude];
        o.local = true;

        let report = run(&o, &dir, None).unwrap();
        assert!(
            report.contains("created .claude/settings.local.json"),
            "{report}"
        );
        assert!(!shared.exists(), "the shared settings file is left alone");
        assert!(
            fs::read_to_string(&local)
                .unwrap()
                .contains("hakoniwa hook")
        );

        o.remove = true;
        let report = run(&o, &dir, None).unwrap();
        assert!(report.contains(".claude/settings.local.json"), "{report}");
        assert!(
            !fs::read_to_string(&local)
                .unwrap()
                .contains("hakoniwa hook")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_connect_edits_the_home_settings() {
        let dir = temp_dir("connect_global");
        let (project, home) = (dir.join("project"), dir.join("home"));
        std::fs::create_dir_all(&project).unwrap();
        let mut o = opts(false, false);
        o.targets = vec![Target::Claude];
        o.agent = Some("mina".to_string());
        o.global = true;
        run(&o, &project, Some(&home)).unwrap();
        assert!(home.join(".claude/settings.json").is_file());
        assert!(!project.join(".claude").exists());
        // The roster stays per project.
        assert!(project.join("hakoniwa.toml").is_file());
        assert!(
            run(&o, &project, None).is_err(),
            "--global needs a home directory"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_and_disconnect_codex_and_opencode() {
        use std::fs;
        let dir = temp_dir("connect_codex_opencode");
        let mut o = opts(false, false);
        o.targets = vec![Target::Codex];
        o.gate = true;
        let report = run(&o, &dir, None).unwrap();
        assert!(report.contains("created .codex/hooks.json"), "{report}");
        let codex = parse(&fs::read_to_string(dir.join(".codex/hooks.json")).unwrap());
        assert_eq!(
            codex["hooks"]["PermissionRequest"][0]["hooks"][0]["command"],
            "hakoniwa hook --harness codex --agent codex --gate"
        );
        assert_eq!(
            codex["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "hakoniwa hook --harness codex --agent codex"
        );

        o.targets = vec![Target::OpenCode];
        o.gate = true;
        let report = run(&o, &dir, None).unwrap();
        assert!(
            report.contains("created .opencode/plugins/hakoniwa.js"),
            "{report}"
        );
        let plugin = fs::read_to_string(dir.join(".opencode/plugins/hakoniwa.js")).unwrap();
        assert!(plugin.starts_with(OPENCODE_MARKER));
        assert!(plugin.contains("const GATE = true;"));
        assert!(plugin.contains(r#"const AGENT = "opencode";"#));
        // #69: a synchronous spawn freezes OpenCode's event loop on every tool call.
        assert!(!plugin.contains("spawnSync"));

        let cfg = StudioConfig::load_file(&dir.join("hakoniwa.toml")).unwrap();
        let ids: Vec<&str> = cfg.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["codex", "opencode"]);

        // Disconnect removes our managed OpenCode plugin file cleanly.
        o.remove = true;
        o.gate = false;
        let report = run(&o, &dir, None).unwrap();
        assert!(
            report.contains("removed .opencode/plugins/hakoniwa.js"),
            "{report}"
        );
        assert!(!dir.join(".opencode/plugins/hakoniwa.js").exists());

        // User-authored OpenCode plugin is never overwritten or removed.
        fs::create_dir_all(dir.join(".opencode/plugins")).unwrap();
        fs::write(
            dir.join(".opencode/plugins/hakoniwa.js"),
            "// user plugin\n",
        )
        .unwrap();
        o.remove = false;
        assert!(run(&o, &dir, None).is_err());
        o.remove = true;
        let report = run(&o, &dir, None).unwrap();
        assert!(report.contains("not managed by Hakoniwa"), "{report}");
        assert!(dir.join(".opencode/plugins/hakoniwa.js").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// How the fake `hakoniwa` on `PATH` behaves for every call of one plugin run.
    #[derive(Clone, Copy)]
    struct FakeHook {
        /// Seconds to sleep before replying, or `random` for 0, 0.1 or 0.2 s per call.
        sleep: &'static str,
        reply: &'static str,
        exit: i32,
    }

    const QUICK_OK: FakeHook = FakeHook {
        sleep: "0",
        reply: "{}",
        exit: 0,
    };

    /// What one plugin run showed: the driver's report and the calls the fake received.
    struct PluginRun {
        /// `{"init": Result, "steps": [Result]}`; see `opencode_plugin_driver.mjs`.
        report: Value,
        /// Each `hakoniwa` call in the order it finished: its arguments and its stdin.
        calls: Vec<(String, Value)>,
        /// The project directory, as the plugin's `process.cwd()` reports it.
        cwd: String,
    }

    fn find_node() -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|d| d.join("node"))
            .find(|p| p.is_file())
    }

    /// Connects OpenCode in a temp project, then runs `steps` through the generated plugin
    /// in Node, with `fake` as the only `hakoniwa` on `PATH` (`None`: no `hakoniwa` at all).
    /// Returns `None` when Node isn't installed, unless `CI` is set, where that's a failure.
    fn run_plugin(
        name: &str,
        gate: bool,
        fake: Option<FakeHook>,
        steps: Value,
    ) -> Option<PluginRun> {
        use std::fs;
        let Some(node) = find_node() else {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI must have node on PATH to test the OpenCode plugin"
            );
            eprintln!("skipping OpenCode plugin test {name}: node isn't on PATH");
            return None;
        };
        let dir = temp_dir(name);
        let (project, bin) = (dir.join("project"), dir.join("bin"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let mut o = opts(false, false);
        o.targets = vec![Target::OpenCode];
        o.agent = Some("mina".to_string());
        o.gate = gate;
        run(&o, &project, None).unwrap();

        let log = dir.join("calls.log");
        let driver = dir.join("driver.mjs");
        fs::write(&driver, include_str!("opencode_plugin_driver.mjs")).unwrap();
        // Logs after sleeping, so the log's order is the order the calls finished in.
        let script = r#"#!/bin/sh
input=$(cat)
case "$FAKE_SLEEP" in
  random) n=$(od -An -N1 -tu1 /dev/urandom | tr -d ' '); sleep "0.$((n % 3))" ;;
  *) sleep "$FAKE_SLEEP" ;;
esac
printf '%s\t%s\n' "$*" "$input" >> "$FAKE_LOG"
printf '%s' "$FAKE_REPLY"
exit "$FAKE_EXIT"
"#;
        let mut cmd = std::process::Command::new(node);
        cmd.arg(&driver)
            .arg(project.join(".opencode/plugins/hakoniwa.js"))
            .arg(steps.to_string())
            .current_dir(&project)
            .env("FAKE_LOG", &log);
        if let Some(fake) = fake {
            use std::os::unix::fs::PermissionsExt;
            let exe = bin.join("hakoniwa");
            fs::write(&exe, script).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            cmd.env("FAKE_SLEEP", fake.sleep)
                .env("FAKE_REPLY", fake.reply)
                .env("FAKE_EXIT", fake.exit.to_string());
        }
        // `bin` holds the fake (or nothing); the system dirs give it `sleep`, `cat`, `od`.
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "node driver failed: {stderr}");
        let report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("driver output isn't JSON ({e}); stderr: {stderr}"));
        let calls = fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (args, input) = line.split_once('\t').unwrap();
                (args.to_string(), parse(input))
            })
            .collect();
        let cwd = project.canonicalize().unwrap().display().to_string();
        let _ = fs::remove_dir_all(&dir);
        Some(PluginRun { report, calls, cwd })
    }

    #[test]
    fn opencode_tool_calls_do_not_wait_for_hakoniwa_when_the_gate_is_off() {
        let slow = FakeHook {
            sleep: "1",
            ..QUICK_OK
        };
        let steps = json!([{"tool": "bash", "args": {"command": "ls"}}]);
        let Some(run) = run_plugin("opencode_gate_off", false, Some(slow), steps) else {
            return;
        };
        let (init, call) = (&run.report["init"], &run.report["steps"][0]);
        assert!(init["ms"].as_f64().unwrap() < 300.0, "{init}");
        assert!(call["ms"].as_f64().unwrap() < 300.0, "{call}");
        assert_eq!(call["error"], Value::Null);
        // The fake still got both calls, after OpenCode had moved on.
        let base = "hook --harness opencode --agent mina --event";
        assert_eq!(
            run.calls,
            [
                (format!("{base} SessionStart"), json!({"cwd": run.cwd})),
                (
                    format!("{base} PreToolUse"),
                    json!({"tool_name": "bash", "tool_input": {"command": "ls"}, "cwd": run.cwd})
                ),
            ]
        );
    }

    #[test]
    fn opencode_events_reach_hakoniwa_in_the_order_opencode_raised_them() {
        let jittery = FakeHook {
            sleep: "random",
            ..QUICK_OK
        };
        let tools = ["read", "grep", "edit", "bash", "write"];
        let mut steps: Vec<Value> = tools.iter().map(|t| json!({"tool": t})).collect();
        steps.push(json!({"idle": true}));
        let Some(run) = run_plugin("opencode_order", false, Some(jittery), json!(steps)) else {
            return;
        };
        let seen: Vec<String> = run
            .calls
            .iter()
            .map(|(args, input)| {
                let event = args.rsplit(' ').next().unwrap();
                match input["tool_name"].as_str() {
                    Some(tool) => format!("{event} {tool}"),
                    None => event.to_string(),
                }
            })
            .collect();
        assert_eq!(
            seen,
            [
                "SessionStart",
                "PreToolUse read",
                "PreToolUse grep",
                "PreToolUse edit",
                "PreToolUse bash",
                "PreToolUse write",
                "Stop",
            ]
        );
    }

    #[test]
    fn opencode_gated_tool_call_waits_for_a_deny_without_freezing_opencode() {
        let denies = FakeHook {
            sleep: "0.5",
            reply: r#"{"decision": "deny", "reason": "not on main"}"#,
            exit: 0,
        };
        let steps = json!([{"tool": "edit", "args": {"filePath": "a.rs"}}]);
        let Some(run) = run_plugin("opencode_gate_deny", true, Some(denies), steps) else {
            return;
        };
        // SessionStart never waits, even with the gate on.
        assert!(
            run.report["init"]["ms"].as_f64().unwrap() < 300.0,
            "{}",
            run.report
        );
        let call = &run.report["steps"][0];
        assert_eq!(call["error"], "not on main");
        // It waited for both hooks in the queue (0.5 s each), with timers still firing.
        assert!(call["ms"].as_f64().unwrap() >= 900.0, "{call}");
        assert!(call["ticks"].as_u64().unwrap() >= 20, "{call}");
        let gated = &run.calls[1].0;
        assert_eq!(
            gated,
            "hook --harness opencode --agent mina --event PreToolUse --gate"
        );
    }

    #[test]
    fn opencode_gated_tool_call_goes_ahead_unless_the_reply_is_deny() {
        let cases = [
            ("{}", Value::Null),
            (r#"{"decision": "allow"}"#, Value::Null),
            (
                r#"{"decision": "deny"}"#,
                json!("Rejected in the Hakoniwa approval gate"),
            ),
        ];
        for (reply, expected) in cases {
            let fake = FakeHook {
                sleep: "0.3",
                reply,
                exit: 0,
            };
            let steps = json!([{"tool": "bash"}]);
            let Some(run) = run_plugin("opencode_gate_reply", true, Some(fake), steps) else {
                return;
            };
            let call = &run.report["steps"][0];
            assert_eq!(call["error"], expected, "reply {reply}");
            assert!(
                call["ms"].as_f64().unwrap() >= 500.0,
                "reply {reply}: {call}"
            );
        }
    }

    #[test]
    fn opencode_plugin_fails_open_when_hakoniwa_is_missing_or_broken() {
        let broken = [
            ("missing", None),
            (
                "exits non-zero",
                Some(FakeHook {
                    reply: r#"{"decision": "deny"}"#,
                    exit: 1,
                    ..QUICK_OK
                }),
            ),
            (
                "prints garbage",
                Some(FakeHook {
                    reply: "not json",
                    ..QUICK_OK
                }),
            ),
        ];
        for (how, fake) in broken {
            for gate in [false, true] {
                let steps = json!([{"tool": "edit"}, {"idle": true}, {"tool": "bash"}]);
                let start = std::time::Instant::now();
                let Some(run) = run_plugin("opencode_fail_open", gate, fake, steps) else {
                    return;
                };
                // The plugin's shortest timeout is 10 s, so a timer left running shows here.
                let took = start.elapsed();
                assert!(took.as_secs() < 10, "{how}, gate {gate}: took {took:?}");
                assert_eq!(
                    run.report["init"]["error"],
                    Value::Null,
                    "{how}, gate {gate}"
                );
                for step in run.report["steps"].as_array().unwrap() {
                    assert_eq!(step["error"], Value::Null, "{how}, gate {gate}: {step}");
                }
            }
        }
    }
}
