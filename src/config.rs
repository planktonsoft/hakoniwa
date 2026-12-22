//! Validated studio, agent roster, and pipeline configuration loaded from `hakoniwa.toml`.
//!
//! All external strings (stations, hex colors, stage statuses, visual traits, unique agent IDs)
//! are parsed into constrained domain types at startup so invalid config fails fast with context.

use std::{
    collections::HashSet,
    fmt, fs,
    path::{Path, PathBuf},
};

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use toml_edit::{Document, Item, Table};

pub const DEFAULT_CONFIG_PATH: &str = "hakoniwa.toml";
pub const DEFAULT_EVENTS_PATH: &str = ".hakoniwa/events.jsonl";
pub const DEFAULT_DECISIONS_PATH: &str = ".hakoniwa/decisions.jsonl";
/// Activity log entries kept when `log_history` isn't set.
pub const DEFAULT_LOG_HISTORY: usize = 200;

#[derive(Debug)]
pub struct ConfigError {
    pub context: String,
    pub cause: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl ConfigError {
    pub fn new(context: impl Into<String>) -> Self {
        Self {
            context: context.into(),
            cause: None,
        }
    }

    pub fn with_cause<E>(context: impl Into<String>, err: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self {
            context: context.into(),
            cause: Some(Box::new(err)),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            Some(cause) => write!(f, "{}: {cause}", self.context),
            None => write!(f, "{}", self.context),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// Constrained isometric workstation inside the virtual office.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Station {
    Whiteboard,
    DevDesk,
    ServerRack,
    ApprovalGate,
    Lounge,
}

impl Station {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().replace(['-', '_', ' '], "").as_str() {
            "whiteboard" | "spec" => Ok(Self::Whiteboard),
            "devdesk" | "desk" | "dev" => Ok(Self::DevDesk),
            "serverrack" | "server" | "rack" | "qa" => Ok(Self::ServerRack),
            "approvalgate" | "gate" | "approval" => Ok(Self::ApprovalGate),
            "lounge" | "coffee" | "coffeelounge" => Ok(Self::Lounge),
            _ => Err(ConfigError::new(format!(
                "invalid station '{raw}' (expected Whiteboard, DevDesk, ServerRack, ApprovalGate, or Lounge)"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Whiteboard => "Whiteboard",
            Self::DevDesk => "DevDesk",
            Self::ServerRack => "ServerRack",
            Self::ApprovalGate => "ApprovalGate",
            Self::Lounge => "Lounge",
        }
    }
}

/// Constrained 24-bit RGB color parsed only from `#RRGGBB`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct HexColor(pub [u8; 3]);

impl HexColor {
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b])
    }

    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
        if hex.len() != 6 {
            return Err(ConfigError::new(format!(
                "invalid hex color '{raw}' (expected #RRGGBB)"
            )));
        }
        let byte = |range: std::ops::Range<usize>| {
            u8::from_str_radix(&hex[range], 16)
                .map_err(|e| ConfigError::with_cause(format!("invalid hex color '{raw}'"), e))
        };
        Ok(Self([byte(0..2)?, byte(2..4)?, byte(4..6)?]))
    }

    pub fn shaded(self) -> [u8; 3] {
        let [r, g, b] = self.0;
        [
            ((r as u16 * 72) / 100) as u8,
            ((g as u16 * 72) / 100) as u8,
            ((b as u16 * 78) / 100) as u8,
        ]
    }

    pub fn to_ratatui(self) -> Color {
        Color::Rgb(self.0[0], self.0[1], self.0[2])
    }
}

/// A coding agent program that can drive a character.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Harness {
    Claude,
    Gemini,
    Antigravity,
    Codex,
    OpenCode,
}

impl Harness {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "codex" | "codex-cli" => Ok(Self::Codex),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            _ => Err(ConfigError::new(format!(
                "unknown harness '{raw}' (expected claude, gemini, antigravity, codex, opencode)"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentStyle {
    Plain,
    Glasses,
    Ponytail,
    Cap,
}

impl AgentStyle {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "plain" | "default" | "messy" => Ok(Self::Plain),
            "glasses" => Ok(Self::Glasses),
            "ponytail" => Ok(Self::Ponytail),
            "cap" | "hat" => Ok(Self::Cap),
            _ => Err(ConfigError::new(format!(
                "invalid agent style '{raw}' (expected plain, glasses, ponytail, or cap)"
            ))),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WorkProp {
    None,
    Notebook,
    Headphones,
    Tablet,
    Mug,
}

impl WorkProp {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "notebook" | "notes" => Ok(Self::Notebook),
            "headphones" => Ok(Self::Headphones),
            "tablet" | "pad" => Ok(Self::Tablet),
            "mug" | "coffee" => Ok(Self::Mug),
            _ => Err(ConfigError::new(format!(
                "invalid agent prop '{raw}' (expected none, notebook, headphones, tablet, or mug)"
            ))),
        }
    }

    pub fn color(self) -> [u8; 3] {
        match self {
            Self::None => [0, 0, 0],
            Self::Notebook => [245, 238, 220],
            Self::Headphones => [68, 76, 96],
            Self::Tablet => [96, 112, 136],
            Self::Mug => [242, 236, 224],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StageStatus {
    Done,
    Active,
    Pending,
    /// Its run failed, which stopped the `/pipeline` chain.
    Failed,
}

impl StageStatus {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" | "complete" | "completed" => Ok(Self::Done),
            "active" | "running" | "in_progress" | "in-progress" => Ok(Self::Active),
            "pending" | "todo" | "queued" => Ok(Self::Pending),
            "failed" | "error" => Ok(Self::Failed),
            _ => Err(ConfigError::new(format!(
                "invalid stage status '{raw}' (expected done, active, pending, or failed)"
            ))),
        }
    }
}

/// The demo QA stage's instruction: check the work, leave the code alone.
const QA_PROMPT: &str = "Check what the earlier stages built against the goal: run the tests and \
try it out. Don't change the code; report what fails.";

#[derive(Clone, Debug)]
pub struct PipelineStageConfig {
    pub name: String,
    pub status: StageStatus,
    /// Who does the stage when `/pipeline` runs: an agent id, name or role. With a pool,
    /// its first agent, who stands for the stage in the log and at its gate.
    pub role: Option<String>,
    /// `role = ["mina", "kai"]`: the pool of a `per_ticket` stage, each agent working one
    /// ticket at a time. Empty when `role` is a single agent.
    pub pool: Vec<String>,
    /// How many of a `per_ticket` stage's tickets may be in flight at once (default: the
    /// pool's size).
    pub max_parallel: Option<u32>,
    /// The skill the stage runs (`tdd` sends `/tdd <input>`).
    pub skill: Option<String>,
    /// What the stage's agent should do, in its own words (after the skill, if any).
    pub prompt: Option<String>,
    /// Where the agent works during the stage; its own station when unset.
    pub station: Option<Station>,
    /// Wait for Y/N in the approval bar before the next stage.
    pub gate: bool,
    /// Run the stage once per open `ready-for-agent` issue.
    pub per_ticket: bool,
    /// With `per_ticket`: take each ticket all the way to a pull request (work, review,
    /// fixes, then commit, push and open it) before the next starts, each on a branch
    /// stacked on the one before.
    pub ship: bool,
    /// Agents (ids, names or roles) that review the stage's result before it moves on.
    pub reviewers: Vec<String>,
    /// How often a reviewer's `Verdict: block` sends the work back to the stage's agent
    /// before you decide at a gate.
    pub max_fix_rounds: u32,
}

impl PipelineStageConfig {
    /// Whether the stage works its tickets in parallel: it has a pool or a `max_parallel`.
    /// A stage without either works as it always has.
    pub fn parallel(&self) -> bool {
        !self.pool.is_empty() || self.max_parallel.is_some()
    }

    /// Who may work the stage's tickets: the pool, or the one agent.
    pub fn workers(&self) -> Vec<String> {
        if self.pool.is_empty() {
            self.role.iter().cloned().collect()
        } else {
            self.pool.clone()
        }
    }

    /// How many tickets may be in flight at once.
    pub fn ticket_limit(&self) -> usize {
        match self.max_parallel {
            Some(n) => n as usize,
            None => self.workers().len().max(1),
        }
    }
}

/// Fix rounds a reviewed stage gets when `max_fix_rounds` isn't set.
pub const DEFAULT_FIX_ROUNDS: u32 = 2;
/// The most fix rounds a stage can ask for.
pub const MAX_FIX_ROUNDS: u32 = 10;

impl PipelineStageConfig {
    /// A display-only stage, as `hakoniwa emit --stage` adds them.
    pub fn named(name: &str, status: StageStatus) -> Self {
        Self {
            name: name.to_string(),
            status,
            role: None,
            pool: Vec::new(),
            max_parallel: None,
            skill: None,
            prompt: None,
            station: None,
            gate: false,
            per_ticket: false,
            ship: false,
            reviewers: Vec::new(),
            max_fix_rounds: DEFAULT_FIX_ROUNDS,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub id: String,
    pub name: String,
    pub role: String,
    pub station: Station,
    pub command: Option<String>,
    pub hotkey: Option<char>,
    pub hotkey_station: Station,
    pub outfit: HexColor,
    pub hair: HexColor,
    pub open_cardigan: bool,
    pub style: AgentStyle,
    pub prop: WorkProp,
    pub sprite: Option<PathBuf>,
    pub alert: bool,
    /// The coding agent behind this character, if it's tied to one.
    pub harness: Option<Harness>,
    /// Model name passed to the harness when Hakoniwa starts the agent.
    pub model: Option<String>,
    /// Claude Code's effort level (`--effort`) when Hakoniwa starts the agent.
    pub effort: Option<String>,
    /// What its runs may do without asking; `None` takes `[studio] permission_mode`.
    pub permission_mode: Option<PermissionMode>,
    /// Folder the agent works in, usually a git worktree; created when missing.
    pub worktree: Option<PathBuf>,
    /// Skills the agent's runs must have: before a run starts, each is put where the
    /// agent's harness reads skills in the run's folder (see `skills::install_for_run`).
    pub skills: Vec<String>,
}

/// The levels Claude Code's `--effort` takes.
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The levels Codex's `model_reasoning_effort` names. Codex itself passes any other string
/// through to the model, so a typo would only fail mid-run; checking here catches it at
/// startup. Which of these a given model takes is up to that model.
pub const CODEX_EFFORT_LEVELS: [&str; 9] = [
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// The effort levels `harness` takes, or `None` when Hakoniwa can't pass one to it.
fn effort_levels(harness: Harness) -> Option<&'static [&'static str]> {
    match harness {
        Harness::Claude => Some(&EFFORT_LEVELS),
        Harness::Codex => Some(&CODEX_EFFORT_LEVELS),
        Harness::Gemini | Harness::Antigravity | Harness::OpenCode => None,
    }
}

/// Outfit and hair colours for agents that join without an `[[agents]]` entry.
const SPAWN_OUTFITS: [HexColor; 8] = [
    HexColor::from_rgb(112, 198, 255),
    HexColor::from_rgb(255, 134, 180),
    HexColor::from_rgb(138, 232, 168),
    HexColor::from_rgb(255, 202, 112),
    HexColor::from_rgb(186, 152, 255),
    HexColor::from_rgb(255, 120, 96),
    HexColor::from_rgb(96, 220, 220),
    HexColor::from_rgb(230, 230, 120),
];
const SPAWN_HAIR: [HexColor; 5] = [
    HexColor::from_rgb(42, 46, 62),
    HexColor::from_rgb(92, 56, 44),
    HexColor::from_rgb(36, 40, 48),
    HexColor::from_rgb(160, 110, 60),
    HexColor::from_rgb(200, 200, 210),
];
const SPAWN_STYLES: [AgentStyle; 4] = [
    AgentStyle::Plain,
    AgentStyle::Glasses,
    AgentStyle::Ponytail,
    AgentStyle::Cap,
];
const SPAWN_PROPS: [WorkProp; 5] = [
    WorkProp::None,
    WorkProp::Notebook,
    WorkProp::Headphones,
    WorkProp::Tablet,
    WorkProp::Mug,
];

/// FNV-1a: a fixed hash, so an id gets the same look in every build and on every run.
fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl AgentConfig {
    /// An agent for an id that sent an event but isn't in `[[agents]]`. Its look comes
    /// from a hash of the id; it starts in the Lounge with no hotkey or command.
    pub fn spawned(id: &str) -> Self {
        let h = stable_hash(&id.to_lowercase());
        let pick = |shift: u32, len: usize| ((h >> shift) % len as u64) as usize;
        let mut chars = id.chars();
        let name = match chars.next() {
            Some(c) => c.to_uppercase().chain(chars).collect(),
            None => String::new(),
        };
        Self {
            id: id.to_string(),
            name,
            role: "agent".to_string(),
            station: Station::Lounge,
            command: None,
            hotkey: None,
            hotkey_station: Station::Lounge,
            outfit: SPAWN_OUTFITS[pick(0, SPAWN_OUTFITS.len())],
            hair: SPAWN_HAIR[pick(16, SPAWN_HAIR.len())],
            open_cardigan: pick(24, 2) == 1,
            style: SPAWN_STYLES[pick(32, SPAWN_STYLES.len())],
            prop: SPAWN_PROPS[pick(40, SPAWN_PROPS.len())],
            sprite: None,
            alert: false,
            harness: None,
            model: None,
            effort: None,
            permission_mode: None,
            worktree: None,
            skills: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StudioConfig {
    pub title: String,
    pub midnight_mode: bool,
    pub events_file: PathBuf,
    pub decisions_file: PathBuf,
    pub office_bg: PathBuf,
    /// Give an agent id that isn't in `[[agents]]` its own character when it sends an event.
    pub auto_spawn_agents: bool,
    /// Seconds without events before an agent walks to the Lounge (0 turns this off).
    pub idle_lounge_secs: u64,
    /// Activity log entries kept for scrolling back (at least 1).
    pub log_history: usize,
    /// Optional USD spend limit for the studio session: the header warns as it is approached,
    /// and once it is spent a pipeline starts no new ticket or fix round.
    pub budget_usd: Option<f64>,
    /// `[studio] max_parallel_runs`: the most agent runs, setups and teardowns at once.
    /// `None` means [`default_run_cap`].
    pub max_parallel_runs: Option<usize>,
    /// Emit terminal notifications (OSC 9 / bell) when approvals arrive or pipelines finish.
    pub notify: bool,
    /// `[studio] permission_mode`, for agents without their own.
    pub permission_mode: PermissionMode,
    pub agents: Vec<AgentConfig>,
    pub pipeline: Vec<PipelineStageConfig>,
    /// `[worktrees]`: when set, a `per_ticket` stage works each ticket in a git worktree of
    /// its own instead of the agent's folder.
    pub worktrees: Option<WorktreesConfig>,
    pub permissions: PermissionsConfig,
}

/// `permission_mode`: what the runs Hakoniwa starts may do without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PermissionMode {
    /// The harness's own default.
    #[default]
    Default,
    AcceptEdits,
    Auto,
}

impl PermissionMode {
    fn parse(raw: &str, scope: &str) -> Result<Self, ConfigError> {
        match raw {
            "default" => Ok(Self::Default),
            "accept-edits" => Ok(Self::AcceptEdits),
            "auto" => Ok(Self::Auto),
            _ => Err(ConfigError::new(format!(
                "invalid {scope}.permission_mode '{raw}' (expected \"default\", \
                 \"accept-edits\" or \"auto\")"
            ))),
        }
    }

    /// Whether Hakoniwa can pass one to `harness`.
    fn is_for(harness: Harness) -> bool {
        matches!(
            harness,
            Harness::Claude | Harness::Gemini | Harness::Antigravity
        )
    }
}

fn parse_permission_mode(tbl: &Table, scope: &str) -> Result<Option<PermissionMode>, ConfigError> {
    opt_str(tbl, "permission_mode")?
        .map(|raw| PermissionMode::parse(&raw, scope))
        .transpose()
}

/// `[studio] permission_mode`. An error if an agent couldn't follow it, rather than leaving
/// it out for that one.
fn studio_permission_mode(
    doc: &Table,
    agents: &[AgentConfig],
) -> Result<PermissionMode, ConfigError> {
    let studio = doc.get("studio").and_then(Item::as_table);
    let mode = studio.map_or(Ok(None), |t| parse_permission_mode(t, "studio"))?;
    let mode = mode.unwrap_or_default();
    let unable = agents
        .iter()
        .enumerate()
        .filter_map(|(i, a)| Some((i, a.harness?)))
        .find(|(_, h)| mode != PermissionMode::Default && !PermissionMode::is_for(*h));
    match unable {
        None => Ok(mode),
        Some((i, harness)) => Err(ConfigError::new(format!(
            "studio.permission_mode {ONLY_FOR_MODES} (agents[{i}] uses \"{}\"); set \
             permission_mode on individual agents instead",
            harness.as_str()
        ))),
    }
}

const ONLY_FOR_MODES: &str = "is only for harness = \"claude\", \"gemini\", or \"antigravity\"";

/// An agent's own `permission_mode`.
fn agent_permission_mode(
    tbl: &Table,
    scope: &str,
    harness: Option<Harness>,
) -> Result<Option<PermissionMode>, ConfigError> {
    let mode = parse_permission_mode(tbl, scope)?;
    if mode.is_some() && !harness.is_some_and(PermissionMode::is_for) {
        return Err(ConfigError::new(format!(
            "{scope}.permission_mode {ONLY_FOR_MODES}"
        )));
    }
    Ok(mode)
}

/// `[permissions]`: what `hakoniwa hook --gate` lets through without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PermissionsConfig {
    /// Edits to files of the workspace that aren't protected (see `policy`).
    pub edits: GateEditPolicy,
    /// Leave commands Antigravity doesn't mark `BypassSandbox` to its own sandbox and rules.
    /// Off by default: its hook doesn't say whether that sandbox is on.
    pub trust_antigravity_sandbox: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GateEditPolicy {
    #[default]
    Ask,
    Allow,
}

impl GateEditPolicy {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw {
            "ask" => Ok(Self::Ask),
            "allow" => Ok(Self::Allow),
            _ => Err(ConfigError::new(format!(
                "invalid permissions.edits '{raw}' (expected \"ask\" or \"allow\")"
            ))),
        }
    }
}

/// `[worktrees]`: where ticket worktrees go and how a new one is got ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreesConfig {
    /// Ticket worktrees go to `<dir>/issue-<n>`, relative to the project.
    pub dir: PathBuf,
    /// Files copied from the project into a new worktree before setup (gitignored ones,
    /// like `.env`), relative to the project.
    pub copy: Vec<String>,
    /// Run as `sh -c` in a new worktree before any agent works in it.
    pub setup: Option<String>,
    /// Run as `sh -c` in a worktree before it is removed (to stop what setup started).
    pub teardown: Option<String>,
    /// The full suite, run as `sh -c` in the integration worktree once a parallel stage's
    /// tickets are merged. `None` or empty: no suite.
    pub test: Option<String>,
    /// Slot `s` gets ports `port_base + s * port_block` onwards, `port_block` of them.
    pub port_base: u16,
    pub port_block: u16,
    /// `[worktrees.env]`: more variables for each ticket, with [`ENV_PLACEHOLDERS`]
    /// filled in.
    pub env: Vec<(String, String)>,
}

/// `[studio] max_parallel_runs` when it isn't set: half the machine's cores, at least one.
/// Each ticket usually starts builds and tests of its own, so one run per core is too many.
pub fn default_run_cap() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

/// What a `[worktrees.env]` value may name in braces, filled in per ticket.
pub const ENV_PLACEHOLDERS: [&str; 5] =
    ["ticket", "slot", "port_base", "db_name", "compose_project"];

impl Default for WorktreesConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from(".worktrees"),
            copy: Vec::new(),
            setup: None,
            teardown: None,
            test: None,
            port_base: 20_000,
            port_block: 10,
            env: Vec::new(),
        }
    }
}

impl Default for StudioConfig {
    fn default() -> Self {
        Self {
            title: "HAKONIWA".to_string(),
            midnight_mode: false,
            events_file: PathBuf::from(DEFAULT_EVENTS_PATH),
            decisions_file: PathBuf::from(DEFAULT_DECISIONS_PATH),
            office_bg: PathBuf::from("assets/office_bg.png"),
            auto_spawn_agents: true,
            idle_lounge_secs: 120,
            log_history: DEFAULT_LOG_HISTORY,
            budget_usd: None,
            max_parallel_runs: None,
            permission_mode: PermissionMode::Default,
            notify: true,
            agents: vec![
                AgentConfig {
                    id: "sora".to_string(),
                    name: "Sora".to_string(),
                    role: "/to-spec".to_string(),
                    station: Station::Whiteboard,
                    command: Some("/to-spec".to_string()),
                    hotkey: Some('1'),
                    hotkey_station: Station::DevDesk,
                    outfit: HexColor::from_rgb(112, 198, 255),
                    hair: HexColor::from_rgb(42, 46, 62),
                    open_cardigan: true,
                    style: AgentStyle::Glasses,
                    prop: WorkProp::Notebook,
                    sprite: Some(PathBuf::from("assets/chars/sora.png")),
                    alert: false,
                    harness: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    worktree: None,
                    skills: Vec::new(),
                },
                AgentConfig {
                    id: "mina".to_string(),
                    name: "Mina".to_string(),
                    role: "/tdd".to_string(),
                    station: Station::DevDesk,
                    command: Some("/tdd".to_string()),
                    hotkey: Some('2'),
                    hotkey_station: Station::Whiteboard,
                    outfit: HexColor::from_rgb(255, 134, 180),
                    hair: HexColor::from_rgb(92, 56, 44),
                    open_cardigan: false,
                    style: AgentStyle::Ponytail,
                    prop: WorkProp::Headphones,
                    sprite: Some(PathBuf::from("assets/chars/mina.png")),
                    alert: false,
                    harness: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    worktree: None,
                    skills: Vec::new(),
                },
                AgentConfig {
                    id: "ren".to_string(),
                    name: "Ren".to_string(),
                    role: "/qa".to_string(),
                    station: Station::ServerRack,
                    command: Some("/qa".to_string()),
                    hotkey: Some('3'),
                    hotkey_station: Station::ApprovalGate,
                    outfit: HexColor::from_rgb(138, 232, 168),
                    hair: HexColor::from_rgb(36, 40, 48),
                    open_cardigan: false,
                    style: AgentStyle::Plain,
                    prop: WorkProp::Tablet,
                    sprite: Some(PathBuf::from("assets/chars/ren.png")),
                    alert: false,
                    harness: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    worktree: None,
                    skills: Vec::new(),
                },
            ],
            // The default chain: spec (with a human sign-off), TDD, review, QA.
            pipeline: vec![
                PipelineStageConfig {
                    role: Some("sora".into()),
                    skill: Some("to-spec".into()),
                    gate: true,
                    ..PipelineStageConfig::named("/to-spec", StageStatus::Done)
                },
                PipelineStageConfig {
                    role: Some("mina".into()),
                    skill: Some("tdd".into()),
                    ..PipelineStageConfig::named("/tdd", StageStatus::Active)
                },
                PipelineStageConfig {
                    role: Some("sora".into()),
                    skill: Some("code-review".into()),
                    ..PipelineStageConfig::named("/review", StageStatus::Pending)
                },
                PipelineStageConfig {
                    role: Some("ren".into()),
                    prompt: Some(QA_PROMPT.into()),
                    ..PipelineStageConfig::named("/qa", StageStatus::Pending)
                },
            ],
            worktrees: None,
            permissions: PermissionsConfig::default(),
        }
    }
}

impl StudioConfig {
    /// Loads `explicit_path` (erroring if missing), or `hakoniwa.toml` when present,
    /// falling back to `StudioConfig::default()` if no config file exists yet.
    pub fn load_or_default(explicit_path: Option<&Path>) -> Result<Self, ConfigError> {
        match explicit_path {
            Some(path) => Self::load_file(path),
            None => {
                let default_path = Path::new(DEFAULT_CONFIG_PATH);
                if default_path.is_file() {
                    Self::load_file(default_path)
                } else {
                    Ok(Self::default())
                }
            }
        }
    }

    pub fn load_file(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|e| {
            ConfigError::with_cause(format!("failed to read config '{}'", path.display()), e)
        })?;
        Self::parse_toml(&text).map_err(|e| ConfigError {
            context: format!("{}: {}", path.display(), e.context),
            cause: e.cause,
        })
    }

    pub fn parse_toml(text: &str) -> Result<Self, ConfigError> {
        let doc =
            Document::parse(text).map_err(|e| ConfigError::with_cause("TOML syntax error", e))?;
        let mut cfg = Self::default();

        if let Some(studio) = doc.get("studio").and_then(Item::as_table) {
            if let Some(title) = parse_title(studio)? {
                cfg.title = title;
            }
            if let Some(midnight) = opt_bool(studio, "midnight_mode")? {
                cfg.midnight_mode = midnight;
            }
            if let Some(ev) = opt_str(studio, "events_file")? {
                cfg.events_file = PathBuf::from(ev);
            }
            if let Some(dec) = opt_str(studio, "decisions_file")? {
                cfg.decisions_file = PathBuf::from(dec);
            }
            if let Some(bg) = opt_str(studio, "office_bg")? {
                cfg.office_bg = PathBuf::from(bg);
            }
            if let Some(spawn) = opt_bool(studio, "auto_spawn_agents")? {
                cfg.auto_spawn_agents = spawn;
            }
            if let Some(item) = studio.get("idle_lounge_secs") {
                cfg.idle_lounge_secs = item
                    .as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or_else(|| {
                        ConfigError::new(
                            "expected 'idle_lounge_secs' to be a whole number of seconds (0 or more)",
                        )
                    })?;
            }
            if let Some(item) = studio.get("log_history") {
                cfg.log_history = item
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        ConfigError::new(
                            "expected 'log_history' to be a number of log entries (1 or more)",
                        )
                    })?;
            }
            if let Some(item) = studio.get("budget_usd") {
                let val = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|n| n as f64))
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| {
                        ConfigError::new(
                            "expected 'budget_usd' to be a positive USD amount (e.g. 5.0)",
                        )
                    })?;
                cfg.budget_usd = Some(val);
            }
            if let Some(item) = studio.get("max_parallel_runs") {
                let n = item
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        ConfigError::new(
                            "expected 'max_parallel_runs' to be a number of runs at once (1 or more)",
                        )
                    })?;
                cfg.max_parallel_runs = Some(n);
            }
            if let Some(notify) = opt_bool(studio, "notify")? {
                cfg.notify = notify;
            }
        }

        if let Some(agents_item) = doc.get("agents") {
            let arr = agents_item
                .as_array_of_tables()
                .ok_or_else(|| ConfigError::new("expected [[agents]] array of tables"))?;
            if arr.is_empty() {
                return Err(ConfigError::new(
                    "[[agents]] must contain at least one agent",
                ));
            }

            let mut seen_ids = HashSet::new();
            let mut agents = Vec::with_capacity(arr.len());
            for (idx, tbl) in arr.iter().enumerate() {
                let agent = parse_agent_table(idx, tbl)?;
                if !seen_ids.insert(agent.id.to_ascii_lowercase()) {
                    return Err(ConfigError::new(format!(
                        "duplicate agent id '{}' in [[agents]]",
                        agent.id
                    )));
                }
                agents.push(agent);
            }
            cfg.agents = agents;
        }

        // The demo chain names the demo team. A file with a team of its own but no stages
        // gets no stages, rather than a chain whose agents it doesn't have.
        if doc.contains_key("agents") && !doc.contains_key("pipeline") {
            cfg.pipeline = Vec::new();
        }

        if let Some(pipe_item) = doc.get("pipeline") {
            let arr = pipe_item
                .as_array_of_tables()
                .ok_or_else(|| ConfigError::new("expected [[pipeline]] array of tables"))?;
            let mut stages = Vec::with_capacity(arr.len());
            for (idx, tbl) in arr.iter().enumerate() {
                let scope = format!("pipeline[{idx}]");
                let name = req_str(tbl, "name", &scope)?;
                let status = match opt_str(tbl, "status")? {
                    Some(s) => StageStatus::parse(&s)?,
                    None => StageStatus::Pending,
                };
                let nonempty = |key: &str| -> Result<Option<String>, ConfigError> {
                    match opt_str(tbl, key)? {
                        Some(v) if v.trim().is_empty() => Err(ConfigError::new(format!(
                            "{scope}.{key} is empty; give a value or leave it out"
                        ))),
                        v => Ok(v.map(|v| v.trim().trim_start_matches(['/', '@']).to_string())),
                    }
                };
                let reviewers = match tbl.get("reviewers") {
                    None => Vec::new(),
                    Some(item) => item
                        .as_array()
                        .and_then(|arr| {
                            arr.iter()
                                .map(|v| v.as_str().map(|s| s.trim_start_matches('@').to_string()))
                                .collect::<Option<Vec<_>>>()
                        })
                        .ok_or_else(|| {
                            ConfigError::new(format!(
                                "{scope}.reviewers must be a list of agents or roles, like [\"security\"]"
                            ))
                        })?,
                };
                let max_fix_rounds = match tbl.get("max_fix_rounds") {
                    None => DEFAULT_FIX_ROUNDS,
                    Some(_) if reviewers.is_empty() => {
                        return Err(ConfigError::new(format!(
                            "{scope}.max_fix_rounds is for a stage with reviewers; add reviewers or leave it out"
                        )))
                    }
                    Some(item) => item
                        .as_integer()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n <= MAX_FIX_ROUNDS)
                        .ok_or_else(|| {
                            ConfigError::new(format!(
                                "{scope}.max_fix_rounds must be a number from 0 to {MAX_FIX_ROUNDS}"
                            ))
                        })?,
                };
                let per_ticket = opt_bool(tbl, "per_ticket")?.unwrap_or(false);
                let ship = opt_bool(tbl, "ship")?.unwrap_or(false);
                if ship && !per_ticket {
                    return Err(ConfigError::new(format!(
                        "{scope}.ship needs per_ticket = true: it opens a pull request per ticket"
                    )));
                }
                let (role, pool) = match tbl.get("role") {
                    Some(item) if item.is_array() => {
                        let bad = || {
                            ConfigError::new(format!(
                                "{scope}.role must be an agent, or a list of agents like [\"mina\", \"kai\"]"
                            ))
                        };
                        let list = item
                            .as_array()
                            .and_then(|arr| {
                                arr.iter()
                                    .map(|v| {
                                        v.as_str()
                                            .map(|s| s.trim().trim_start_matches(['/', '@']))
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_string)
                                    })
                                    .collect::<Option<Vec<_>>>()
                            })
                            .filter(|l| !l.is_empty())
                            .ok_or_else(bad)?;
                        let mut seen = HashSet::new();
                        if let Some(dup) =
                            list.iter().find(|a| !seen.insert(a.to_ascii_lowercase()))
                        {
                            return Err(ConfigError::new(format!(
                                "{scope}.role lists {dup} twice"
                            )));
                        }
                        if !per_ticket {
                            return Err(ConfigError::new(format!(
                                "{scope}.role is a list: a pool needs per_ticket = true, so each agent can take a ticket"
                            )));
                        }
                        (list.first().cloned(), list)
                    }
                    _ => (nonempty("role")?, Vec::new()),
                };
                let max_parallel = match tbl.get("max_parallel") {
                    None => None,
                    Some(_) if !per_ticket => {
                        return Err(ConfigError::new(format!(
                            "{scope}.max_parallel is for a per_ticket stage; add per_ticket = true or leave it out"
                        )))
                    }
                    Some(item) => Some(
                        item.as_integer()
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|&n| n >= 1)
                            .ok_or_else(|| {
                                ConfigError::new(format!(
                                    "{scope}.max_parallel must be a number of tickets (1 or more)"
                                ))
                            })?,
                    ),
                };
                stages.push(PipelineStageConfig {
                    name,
                    status,
                    role,
                    pool,
                    max_parallel,
                    skill: nonempty("skill")?,
                    prompt: match opt_str(tbl, "prompt")? {
                        Some(p) if p.trim().is_empty() => {
                            return Err(ConfigError::new(format!(
                                "{scope}.prompt is empty; give a value or leave it out"
                            )))
                        }
                        p => p.map(|p| p.trim().to_string()),
                    },
                    station: opt_str(tbl, "station")?
                        .map(|s| Station::parse(&s))
                        .transpose()?,
                    gate: opt_bool(tbl, "gate")?.unwrap_or(false),
                    per_ticket,
                    ship,
                    reviewers,
                    max_fix_rounds,
                });
            }
            cfg.pipeline = stages;
        }

        if let Some(item) = doc.get("permissions") {
            let tbl = item
                .as_table()
                .ok_or_else(|| ConfigError::new("expected a [permissions] table"))?;
            cfg.permissions = parse_permissions(tbl)?;
        }

        if let Some(item) = doc.get("worktrees") {
            let tbl = item
                .as_table()
                .ok_or_else(|| ConfigError::new("expected a [worktrees] table"))?;
            cfg.worktrees = Some(parse_worktrees(tbl)?);
        }
        if cfg.worktrees.is_none() {
            if let Some((i, _)) = cfg.pipeline.iter().enumerate().find(|(_, s)| s.parallel()) {
                return Err(ConfigError::new(format!(
                    "pipeline[{i}] works tickets in parallel (a role list or max_parallel), \
                     which needs a [worktrees] section: each ticket gets a worktree of its own"
                )));
            }
        }
        // Parallel tickets' pull requests open once they were tested together.
        let no_suite = cfg.worktrees.as_ref().is_some_and(|w| w.test.is_none());
        if let Some((i, _)) = cfg
            .pipeline
            .iter()
            .enumerate()
            .find(|(_, s)| s.ship && s.parallel() && no_suite)
        {
            return Err(ConfigError::new(format!(
                "pipeline[{i}] ships tickets worked in parallel, which needs [worktrees] test: \
                 your full suite, run on all of them merged together before any pull request \
                 opens (or test = \"\" to open them without one)"
            )));
        }

        cfg.permission_mode = studio_permission_mode(&doc, &cfg.agents)?;
        Ok(cfg)
    }
}

fn parse_title(studio: &Table) -> Result<Option<String>, ConfigError> {
    let title = opt_str(studio, "title")?;
    if title.as_ref().is_some_and(|t| t.trim().is_empty()) {
        return Err(ConfigError::new("studio.title cannot be empty"));
    }
    Ok(title)
}

fn parse_effort(raw: &str, scope: &str, harness: Option<Harness>) -> Result<String, ConfigError> {
    let Some((h, levels)) = harness.and_then(|h| Some((h, effort_levels(h)?))) else {
        return Err(ConfigError::new(format!(
            "{scope}.effort is only for harness = \"claude\" or \"codex\": Gemini CLI \
             sets its thinking in its own settings, and Antigravity's model name \
             carries the level (pick one from `agy models`)"
        )));
    };
    let level = raw.trim().to_ascii_lowercase();
    if !levels.contains(&level.as_str()) {
        return Err(ConfigError::new(format!(
            "{scope}.effort '{raw}' isn't a {} level (expected {})",
            h.as_str(),
            levels.join(", ")
        )));
    }
    Ok(level)
}

fn parse_agent_table(idx: usize, tbl: &Table) -> Result<AgentConfig, ConfigError> {
    let scope = format!("agents[{idx}]");
    let id = req_str(tbl, "id", &scope)?;
    let name = opt_str(tbl, "name")?.unwrap_or_else(|| id.clone());
    let role = opt_str(tbl, "role")?.unwrap_or_else(|| "/work".to_string());
    let station = match (opt_str(tbl, "station")?, opt_str(tbl, "home_station")?) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::new(format!(
                "{scope} sets both 'station' and 'home_station'; use one"
            )));
        }
        (Some(s), None) | (None, Some(s)) => Station::parse(&s)?,
        (None, None) => Station::DevDesk,
    };
    let command = opt_str(tbl, "command")?;
    let hotkey = match opt_str(tbl, "hotkey")? {
        Some(h) if h.chars().count() == 1 => h.chars().next(),
        Some(h) => {
            return Err(ConfigError::new(format!(
                "{scope}.hotkey '{h}' must be a single character"
            )));
        }
        None => None,
    };
    let hotkey_station = match opt_str(tbl, "hotkey_station")? {
        Some(s) => Station::parse(&s)?,
        None => station,
    };
    let outfit = match opt_str(tbl, "outfit")? {
        Some(hex) => HexColor::parse(&hex)?,
        None => default_outfit_for_index(idx),
    };
    let hair = match opt_str(tbl, "hair")? {
        Some(hex) => HexColor::parse(&hex)?,
        None => HexColor::from_rgb(42, 46, 62),
    };
    let open_cardigan = opt_bool(tbl, "open_cardigan")?.unwrap_or(false);
    let style = match opt_str(tbl, "style")? {
        Some(s) => AgentStyle::parse(&s)?,
        None => AgentStyle::Plain,
    };
    let prop = match opt_str(tbl, "prop")? {
        Some(p) => WorkProp::parse(&p)?,
        None => WorkProp::None,
    };
    let sprite = opt_str(tbl, "sprite")?.map(PathBuf::from);
    let alert = opt_bool(tbl, "alert")?.unwrap_or(false);
    let harness = opt_str(tbl, "harness")?
        .map(|h| Harness::parse(&h))
        .transpose()
        .map_err(|e| ConfigError::new(format!("{scope}.harness: {}", e.context)))?;
    let model = opt_str(tbl, "model")?;
    let effort = opt_str(tbl, "effort")?
        .map(|e| parse_effort(&e, &scope, harness))
        .transpose()?;
    let permission_mode = agent_permission_mode(tbl, &scope, harness)?;
    let worktree = match opt_str(tbl, "worktree")? {
        Some(w) if w.trim().is_empty() => {
            return Err(ConfigError::new(format!(
                "{scope}.worktree is empty; give a folder path or leave it out"
            )));
        }
        w => w.map(PathBuf::from),
    };
    let skills = match tbl.get("skills") {
        None => Vec::new(),
        Some(item) => item
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "{scope}.skills must be a list of names, like [\"tdd\"]"
                ))
            })?,
    };

    Ok(AgentConfig {
        id,
        name,
        role,
        station,
        command,
        hotkey,
        hotkey_station,
        outfit,
        hair,
        open_cardigan,
        style,
        prop,
        sprite,
        alert,
        harness,
        model,
        effort,
        permission_mode,
        worktree,
        skills,
    })
}

fn default_outfit_for_index(idx: usize) -> HexColor {
    const PALETTE: &[HexColor] = &[
        HexColor::from_rgb(112, 198, 255),
        HexColor::from_rgb(255, 134, 180),
        HexColor::from_rgb(138, 232, 168),
        HexColor::from_rgb(255, 202, 112),
        HexColor::from_rgb(186, 152, 255),
    ];
    PALETTE[idx % PALETTE.len()]
}

/// Unlike other sections, a key it doesn't know is an error: a mistyped permission that is
/// quietly ignored would leave you guessing what the gate lets through.
fn parse_permissions(tbl: &Table) -> Result<PermissionsConfig, ConfigError> {
    if let Some((key, _)) = tbl
        .iter()
        .find(|(k, _)| !["edits", "trust_antigravity_sandbox"].contains(k))
    {
        return Err(ConfigError::new(format!(
            "unknown key 'permissions.{key}' (expected edits or trust_antigravity_sandbox)"
        )));
    }
    let mut permissions = PermissionsConfig::default();
    if let Some(edits) = opt_str(tbl, "edits")? {
        permissions.edits = GateEditPolicy::parse(&edits)?;
    }
    if let Some(trust) = opt_bool(tbl, "trust_antigravity_sandbox")? {
        permissions.trust_antigravity_sandbox = trust;
    }
    Ok(permissions)
}

fn parse_worktrees(tbl: &Table) -> Result<WorktreesConfig, ConfigError> {
    let mut wt = WorktreesConfig::default();
    if let Some(dir) = opt_str(tbl, "dir")? {
        if dir.trim().is_empty() {
            return Err(ConfigError::new("worktrees.dir cannot be empty"));
        }
        wt.dir = PathBuf::from(dir.trim());
    }
    if let Some(item) = tbl.get("copy") {
        let files = item
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| {
                ConfigError::new("worktrees.copy must be a list of files, like [\".env\"]")
            })?;
        // Only files inside the project are copied, into the same place in the worktree.
        for f in &files {
            let path = Path::new(f);
            let inside = !f.trim().is_empty()
                && path.is_relative()
                && path
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !inside {
                return Err(ConfigError::new(format!(
                    "worktrees.copy: '{f}' must be a path inside the project, like \".env\""
                )));
            }
        }
        wt.copy = files;
    }
    if let Some(setup) = opt_str(tbl, "setup")? {
        if setup.trim().is_empty() {
            return Err(ConfigError::new(
                "worktrees.setup cannot be empty; leave it out for no setup",
            ));
        }
        wt.setup = Some(setup);
    }
    if let Some(teardown) = opt_str(tbl, "teardown")? {
        if teardown.trim().is_empty() {
            return Err(ConfigError::new(
                "worktrees.teardown cannot be empty; leave it out for no teardown",
            ));
        }
        wt.teardown = Some(teardown);
    }
    // `test = ""` says on purpose that there is no suite.
    wt.test = opt_str(tbl, "test")?;
    let port = |key: &str, min: i64| -> Result<Option<u16>, ConfigError> {
        let Some(item) = tbl.get(key) else {
            return Ok(None);
        };
        item.as_integer()
            .filter(|n| (min..=65_535).contains(n))
            .map(|n| Some(n as u16))
            .ok_or_else(|| {
                ConfigError::new(format!(
                    "worktrees.{key} must be a whole number from {min} to 65535"
                ))
            })
    };
    if let Some(base) = port("port_base", 1024)? {
        wt.port_base = base;
    }
    if let Some(block) = port("port_block", 1)? {
        wt.port_block = block;
    }
    if u32::from(wt.port_base) + u32::from(wt.port_block) > 65_536 {
        return Err(ConfigError::new(
            "worktrees.port_base + port_block must stay within port 65535",
        ));
    }
    if let Some(item) = tbl.get("env") {
        let env = item
            .as_table_like()
            .ok_or_else(|| ConfigError::new("expected a [worktrees.env] table"))?;
        for (key, value) in env.iter() {
            let name_ok = key
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !name_ok {
                return Err(ConfigError::new(format!(
                    "worktrees.env: '{key}' isn't a variable name (letters, digits and _)"
                )));
            }
            let value = value
                .as_str()
                .ok_or_else(|| ConfigError::new(format!("worktrees.env.{key} must be a string")))?;
            fill_placeholders(value, |name| {
                ENV_PLACEHOLDERS.contains(&name).then(String::new)
            })
            .map_err(|e| {
                ConfigError::new(format!(
                    "worktrees.env.{key}: {e}; it can use {} ({{{{ and }}}} for a brace)",
                    ENV_PLACEHOLDERS.map(|p| format!("{{{p}}}")).join(", ")
                ))
            })?;
            wt.env.push((key.to_string(), value.to_string()));
        }
    }
    Ok(wt)
}

/// `value` with each `{name}` replaced by `fill(name)`, and `{{` and `}}` by one brace,
/// so JSON or `${HOME}` can be written as `{{"a":1}}` or `${{HOME}}`. Fails on a name
/// `fill` doesn't know, an unclosed `{`, or a lone `}`.
pub fn fill_placeholders(
    value: &str,
    fill: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(after) = tail.strip_prefix("{{").or_else(|| tail.strip_prefix("}}")) {
            out.push_str(&tail[..1]);
            rest = after;
        } else if tail.starts_with('}') {
            return Err("a lone } (write }} for one)".into());
        } else {
            let Some((name, after)) = tail[1..].split_once('}') else {
                return Err(format!("{tail} has no closing }} (write {{{{ for a brace)"));
            };
            out.push_str(&fill(name).ok_or_else(|| format!("unknown {{{name}}}"))?);
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn req_str(tbl: &Table, key: &str, scope: &str) -> Result<String, ConfigError> {
    let val = opt_str(tbl, key)?
        .ok_or_else(|| ConfigError::new(format!("missing required field '{scope}.{key}'")))?;
    if val.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "field '{scope}.{key}' cannot be empty"
        )));
    }
    Ok(val)
}

fn opt_str(tbl: &Table, key: &str) -> Result<Option<String>, ConfigError> {
    match tbl.get(key) {
        None => Ok(None),
        Some(item) => item
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| ConfigError::new(format!("expected '{key}' to be a string"))),
    }
}

fn opt_bool(tbl: &Table, key: &str) -> Result<Option<bool>, ConfigError> {
    match tbl.get(key) {
        None => Ok(None),
        Some(item) => item
            .as_bool()
            .map(Some)
            .ok_or_else(|| ConfigError::new(format!("expected '{key}' to be a boolean"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_permission_mode_is_the_agents_own_or_the_studios() {
        let modes = |text: &str| {
            let cfg = StudioConfig::parse_toml(text).unwrap();
            let agents: Vec<_> = cfg.agents.iter().map(|a| a.permission_mode).collect();
            (cfg.permission_mode, agents)
        };
        let agents = "[[agents]]\nid = \"a\"\nharness = \"claude\"\n\
                      [[agents]]\nid = \"b\"\nharness = \"gemini\"\npermission_mode = \"default\"\n\
                      [[agents]]\nid = \"c\"\nharness = \"antigravity\"\npermission_mode = \"accept-edits\"\n\
                      [[agents]]\nid = \"d\"\n";
        let own = vec![
            None,
            Some(PermissionMode::Default),
            Some(PermissionMode::AcceptEdits),
            None,
        ];
        assert_eq!(modes(agents), (PermissionMode::Default, own.clone()));
        let studio = format!("[studio]\npermission_mode = \"auto\"\n{agents}");
        assert_eq!(modes(&studio), (PermissionMode::Auto, own));
        // The default asks nothing of a harness.
        modes("[studio]\npermission_mode = \"default\"\n[[agents]]\nid = \"a\"\nharness = \"codex\"\n");
    }

    #[test]
    fn a_permission_mode_nothing_would_follow_is_an_error() {
        let err = |text: &str| StudioConfig::parse_toml(text).unwrap_err().to_string();
        for wrong in ["yolo", "Auto", ""] {
            let line = format!("permission_mode = \"{wrong}\"\n");
            let agent = "[[agents]]\nid = \"a\"\nharness = \"claude\"\n";
            for text in [format!("[studio]\n{line}{agent}"), format!("{agent}{line}")] {
                let e = err(&text);
                for level in ["\"default\"", "\"accept-edits\"", "\"auto\""] {
                    assert!(e.contains(level), "{e}");
                }
            }
        }
        let supported = "is only for harness = \"claude\", \"gemini\", or \"antigravity\"";
        for harness in ["harness = \"codex\"", "harness = \"opencode\"", ""] {
            let e = err(&format!(
                "[[agents]]\nid = \"a\"\n{harness}\npermission_mode = \"default\"\n"
            ));
            assert!(
                e.contains(&format!("agents[0].permission_mode {supported}")),
                "{e}"
            );
        }
        for (mode, harness) in [("accept-edits", "codex"), ("auto", "opencode")] {
            let e = err(&format!(
                "[studio]\npermission_mode = \"{mode}\"\n[[agents]]\nid = \"a\"\n\
                 [[agents]]\nid = \"b\"\nharness = \"{harness}\"\n"
            ));
            assert!(
                e.contains(&format!("studio.permission_mode {supported}")),
                "{e}"
            );
            assert!(e.contains(&format!("agents[1] uses \"{harness}\"")), "{e}");
        }
    }

    #[test]
    fn a_team_of_its_own_without_stages_gets_no_demo_stages() {
        let own = "[[agents]]\nid = \"dev\"\nharness = \"claude\"\n";
        assert!(StudioConfig::parse_toml(own).unwrap().pipeline.is_empty());

        let with_stages = format!("{own}\n[[pipeline]]\nname = \"build\"\nrole = \"dev\"\n");
        let cfg = StudioConfig::parse_toml(&with_stages).unwrap();
        let names: Vec<&str> = cfg.pipeline.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["build"]);

        // Without a team of its own, the demo team keeps the demo chain.
        let studio_only = "[studio]\ntitle = \"MINE\"\n";
        let cfg = StudioConfig::parse_toml(studio_only).unwrap();
        assert_eq!(cfg.pipeline.len(), StudioConfig::default().pipeline.len());
        assert_eq!(cfg.agents.len(), 3);
    }

    #[test]
    fn pipeline_stages_name_who_does_them_and_how() {
        let cfg = StudioConfig::parse_toml(
            r#"
[[pipeline]]
name = "spec"
role = "@qa"
skill = "/to-spec"
prompt = """
  Keep it short.
"""
station = "Whiteboard"
gate = true
per_ticket = true
ship = true
reviewers = ["@security", "Kai"]
max_fix_rounds = 3

[[pipeline]]
name = "shown only"
status = "failed"
"#,
        )
        .unwrap();
        let spec = &cfg.pipeline[0];
        assert_eq!(spec.role.as_deref(), Some("qa"));
        assert_eq!(spec.skill.as_deref(), Some("to-spec"));
        assert_eq!(spec.prompt.as_deref(), Some("Keep it short."));
        assert_eq!(spec.station, Some(Station::Whiteboard));
        assert!(spec.gate && spec.per_ticket && spec.ship);
        assert_eq!(spec.reviewers, ["security", "Kai"]);
        assert_eq!(spec.max_fix_rounds, 3);
        let shown = &cfg.pipeline[1];
        assert_eq!(shown.max_fix_rounds, DEFAULT_FIX_ROUNDS);
        assert_eq!(
            (shown.role.as_ref(), shown.gate, shown.per_ticket),
            (None, false, false)
        );
        assert_eq!(shown.status, StageStatus::Failed);

        let err = |body: &str| {
            StudioConfig::parse_toml(&format!("[[pipeline]]\nname = \"x\"\n{body}\n"))
                .unwrap_err()
                .to_string()
        };
        assert!(err("reviewers = \"security\"").contains("reviewers must be a list"));
        assert!(err("gate = \"yes\"").contains("'gate' to be a boolean"));
        assert!(err("per_ticket = 1").contains("'per_ticket' to be a boolean"));
        assert!(err("ship = true").contains("pipeline[0].ship needs per_ticket = true"));
        assert!(err("per_ticket = true\nship = 1").contains("'ship' to be a boolean"));
        assert!(err("role = \" \"").contains("pipeline[0].role is empty"));
        assert!(err("prompt = \"\"").contains("pipeline[0].prompt is empty"));
        assert!(err("station = \"Roof\"").to_lowercase().contains("roof"));
        let reviewed = |n: &str| err(&format!("reviewers = [\"kai\"]\nmax_fix_rounds = {n}"));
        for bad in ["-1", "11", "\"two\""] {
            assert!(
                reviewed(bad).contains("max_fix_rounds must be a number from 0 to 10"),
                "{bad}"
            );
        }
        assert!(err("max_fix_rounds = 1").contains("is for a stage with reviewers"));
    }

    #[test]
    fn agents_declare_a_harness_model_worktree_and_skills() {
        let cfg = StudioConfig::parse_toml(
            r#"
[[agents]]
id = "dev-claude"
harness = "claude"
role = "dev"
model = "opus"
effort = "High"
worktree = ".worktrees/dev"
skills = ["tdd", "diagnosing-bugs"]
home_station = "DevDesk"

[[agents]]
id = "qa-gemini"
harness = "Gemini"
role = "qa"

[[agents]]
id = "plain"

[[agents]]
id = "dev-codex"
harness = "codex"
effort = " Minimal"
"#,
        )
        .unwrap();
        let [dev, qa, plain, codex] = &cfg.agents[..] else {
            panic!("expected four agents");
        };
        assert_eq!(codex.effort.as_deref(), Some("minimal"));
        assert_eq!(dev.harness, Some(Harness::Claude));
        assert_eq!(dev.role, "dev");
        assert_eq!(dev.model.as_deref(), Some("opus"));
        assert_eq!(dev.effort.as_deref(), Some("high"));
        assert_eq!(qa.effort, None);
        assert_eq!(dev.worktree, Some(PathBuf::from(".worktrees/dev")));
        assert_eq!(dev.skills, ["tdd", "diagnosing-bugs"]);
        assert_eq!(dev.station, Station::DevDesk);
        assert_eq!(qa.harness, Some(Harness::Gemini));
        assert_eq!(qa.role, "qa");
        assert_eq!(plain.harness, None);
        assert!(plain.skills.is_empty());
        assert_eq!(Harness::Antigravity.as_str(), "antigravity");
        assert_eq!(Harness::parse("codex").unwrap(), Harness::Codex);
        assert_eq!(Harness::Codex.as_str(), "codex");
        assert_eq!(Harness::parse("opencode").unwrap(), Harness::OpenCode);
        assert_eq!(Harness::OpenCode.as_str(), "opencode");
    }

    #[test]
    fn bad_agent_harness_settings_are_reported() {
        let err = |extra: &str| {
            StudioConfig::parse_toml(&format!("[[agents]]\nid = \"a\"\n{extra}\n"))
                .unwrap_err()
                .to_string()
        };
        let e = err(r#"harness = "unknown-cli""#);
        assert!(
            e.contains("unknown-cli") && e.contains("claude, gemini, antigravity, codex, opencode"),
            "{e}"
        );
        assert!(err(r#"worktree = """#).contains("agents[0].worktree"));
        let e = err("harness = \"claude\"\neffort = \"extreme\"");
        assert!(
            e.contains("'extreme'") && e.contains("low, medium, high, xhigh, max"),
            "{e}"
        );
        // Each harness checks against its own levels.
        let e = err("harness = \"codex\"\neffort = \"extreme\"");
        assert!(
            e.contains("'extreme' isn't a codex level")
                && e.contains("none, minimal, low, medium, high, xhigh, max, ultra, persistent"),
            "{e}"
        );
        let e = err("harness = \"claude\"\neffort = \"minimal\"");
        assert!(e.contains("isn't a claude level"), "{e}");
        // Only Claude Code and Codex take an effort level; the others say where theirs lives.
        let e = err("harness = \"gemini\"\neffort = \"high\"");
        assert!(
            e.contains("only for harness = \"claude\" or \"codex\""),
            "{e}"
        );
        assert!(err("harness = \"opencode\"\neffort = \"high\"").contains("only for harness"));
        assert!(err("harness = \"antigravity\"\neffort = \"low\"").contains("agy models"));
        assert!(err("effort = \"low\"").contains("only for harness"));
        assert!(err(r#"skills = "tdd""#).contains("skills"));
        assert!(err(r#"skills = ["tdd", 3]"#).contains("skills"));
        let e = err("station = \"Lounge\"\nhome_station = \"DevDesk\"");
        assert!(e.contains("station") && e.contains("home_station"), "{e}");
    }

    #[test]
    fn worktrees_settings() {
        assert_eq!(StudioConfig::parse_toml("").unwrap().worktrees, None);
        let wt = StudioConfig::parse_toml("[worktrees]\n").unwrap().worktrees;
        assert_eq!(wt, Some(WorktreesConfig::default()));
        let wt = StudioConfig::parse_toml(
            "[worktrees]\ndir = \"../wt\"\ncopy = [\".env\", \"config/local.toml\"]\nsetup = \"cargo fetch\"\n",
        )
        .unwrap()
        .worktrees
        .unwrap();
        assert_eq!(wt.dir, PathBuf::from("../wt"));
        assert_eq!(wt.copy, [".env", "config/local.toml"]);
        assert_eq!(wt.setup.as_deref(), Some("cargo fetch"));
        let err = |toml: &str| {
            StudioConfig::parse_toml(&format!("[worktrees]\n{toml}\n"))
                .unwrap_err()
                .to_string()
        };
        assert!(err("dir = \" \"").contains("worktrees.dir"));
        assert!(err("setup = \"\"").contains("worktrees.setup"));
        assert!(err("copy = \".env\"").contains("worktrees.copy"));
        for outside in ["/etc/passwd", "../secrets", "a/../../b", ""] {
            assert!(
                err(&format!("copy = [\"{outside}\"]")).contains("inside the project"),
                "{outside}"
            );
        }
        assert!(StudioConfig::parse_toml("worktrees = 3\n").is_err());
    }

    #[test]
    fn a_pool_max_parallel_and_the_run_cap() {
        let team = r#"
[[agents]]
id = "mina"
harness = "claude"
[[agents]]
id = "kai"
harness = "codex"
"#;
        let parse = |rest: &str| StudioConfig::parse_toml(&format!("{team}{rest}"));
        let cfg = parse(
            r#"
[studio]
max_parallel_runs = 3
[worktrees]
[[pipeline]]
name = "tdd"
role = ["@mina", "kai"]
per_ticket = true
[[pipeline]]
name = "one"
role = "mina"
per_ticket = true
max_parallel = 1
[[pipeline]]
name = "plain"
role = "mina"
per_ticket = true
"#,
        )
        .unwrap();
        assert_eq!(cfg.max_parallel_runs, Some(3));
        let [pool, one, plain] = &cfg.pipeline[..] else {
            panic!()
        };
        assert_eq!(
            pool.role.as_deref(),
            Some("mina"),
            "the first stands for the stage"
        );
        assert_eq!(pool.pool, ["mina", "kai"]);
        assert_eq!(pool.workers(), ["mina", "kai"]);
        assert_eq!((pool.ticket_limit(), pool.parallel()), (2, true));
        assert_eq!(one.max_parallel, Some(1));
        assert_eq!((one.ticket_limit(), one.parallel()), (1, true));
        assert_eq!(plain.workers(), ["mina"]);
        assert!(!plain.parallel(), "a stage without either works as before");
        assert_eq!(StudioConfig::default().max_parallel_runs, None);
        assert!(default_run_cap() >= 1);

        let err = |rest: &str| parse(rest).unwrap_err().to_string();
        let stage = |extra: &str| format!("[worktrees]\n[[pipeline]]\nname = \"tdd\"\n{extra}\n");
        assert!(err(&stage("role = [\"mina\", \"kai\"]"))
            .contains("pipeline[0].role is a list: a pool needs per_ticket = true"));
        assert!(err(&stage("role = []\nper_ticket = true")).contains("pipeline[0].role must be"));
        assert!(err(&stage("role = [\"mina\", 3]\nper_ticket = true"))
            .contains("pipeline[0].role must be"));
        assert!(
            err(&stage("role = [\"mina\", \"Mina\"]\nper_ticket = true"))
                .contains("pipeline[0].role lists Mina twice")
        );
        assert!(err(&stage("role = \"mina\"\nmax_parallel = 2"))
            .contains("pipeline[0].max_parallel is for a per_ticket stage"));
        assert!(err(&stage(
            "role = \"mina\"\nper_ticket = true\nmax_parallel = 0"
        ))
        .contains("pipeline[0].max_parallel must be a number of tickets (1 or more)"));
        let ship = "[[pipeline]]\nname = \"tdd\"\nrole = [\"mina\", \"kai\"]\nper_ticket = true\nship = true\n";
        assert!(err(&format!("[worktrees]\n{ship}")).contains(
            "pipeline[0] ships tickets worked in parallel, which needs [worktrees] test"
        ));
        for test in ["cargo test", ""] {
            assert!(
                StudioConfig::parse_toml(&format!("[worktrees]\ntest = \"{test}\"\n{ship}"))
                    .is_ok(),
                "{test:?}"
            );
        }
        assert!(err("[[pipeline]]\nname = \"tdd\"\nrole = [\"mina\", \"kai\"]\nper_ticket = true\n")
            .contains("pipeline[0] works tickets in parallel (a role list or max_parallel), which needs a [worktrees] section"));
        for bad in ["0", "-1", "\"4\"", "1.5"] {
            assert!(
                err(&format!("[studio]\nmax_parallel_runs = {bad}\n"))
                    .contains("max_parallel_runs"),
                "{bad}"
            );
        }
    }

    #[test]
    fn worktrees_ports_teardown_and_env() {
        let wt = StudioConfig::parse_toml(
            r#"
[worktrees]
teardown = "docker compose down -v"
port_base = 30000
port_block = 5

[worktrees.env]
DATABASE_URL = "postgres://localhost/{db_name}"
APP_PORT = "{port_base}"
"#,
        )
        .unwrap()
        .worktrees
        .unwrap();
        assert_eq!(wt.teardown.as_deref(), Some("docker compose down -v"));
        assert_eq!(wt.test, None);
        assert_eq!((wt.port_base, wt.port_block), (30000, 5));
        let suite = |toml: &str| {
            StudioConfig::parse_toml(&format!("[worktrees]\n{toml}\n"))
                .unwrap()
                .worktrees
                .unwrap()
                .test
        };
        assert_eq!(
            suite("test = \"cargo test\"").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            suite("test = \"\"").as_deref(),
            Some(""),
            "no suite, on purpose"
        );
        assert_eq!(
            wt.env,
            [
                (
                    "DATABASE_URL".into(),
                    "postgres://localhost/{db_name}".into()
                ),
                ("APP_PORT".into(), "{port_base}".into())
            ]
        );
        let defaults = WorktreesConfig::default();
        assert_eq!((defaults.port_base, defaults.port_block), (20000, 10));

        let err = |toml: &str| {
            StudioConfig::parse_toml(&format!("[worktrees]\n{toml}\n"))
                .unwrap_err()
                .to_string()
        };
        assert!(err("teardown = \"\"").contains("worktrees.teardown"));
        assert!(err("port_base = 80").contains("1024 to 65535"));
        assert!(err("port_block = 0").contains("port_block"));
        assert!(err("port_base = 65530\nport_block = 10").contains("65535"));
        assert!(err("[worktrees.env]\nURL = \"{tiket}\"").contains("unknown {tiket}"));
        assert!(err("[worktrees.env]\nURL = \"{port_base\"").contains("has no closing }"));
        assert!(err("[worktrees.env]\nURL = \"a}b\"").contains("a lone }"));
        assert!(StudioConfig::parse_toml(
            "[worktrees.env]\nJ = '{{\"a\":1}}'\nH = '${{HOME}}/{ticket}'\n"
        )
        .is_ok());
        let known = |n: &str| (n == "ticket").then(|| "7".to_string());
        assert_eq!(
            fill_placeholders(r#"{{"t":{ticket}}} ${{HOME}}"#, known).unwrap(),
            r#"{"t":7} ${HOME}"#
        );
        assert!(err("[worktrees.env]\n\"2X\" = \"a\"").contains("isn't a variable name"));
        assert!(err("[worktrees.env]\nN = 3").contains("must be a string"));
    }

    #[test]
    fn studio_budget_and_notify_settings() {
        let d = StudioConfig::default();
        assert_eq!(d.budget_usd, None);
        assert!(d.notify);

        let cfg =
            StudioConfig::parse_toml("[studio]\nbudget_usd = 12.5\nnotify = false\n").unwrap();
        assert_eq!(cfg.budget_usd, Some(12.5));
        assert!(!cfg.notify);

        let cfg_int = StudioConfig::parse_toml("[studio]\nbudget_usd = 5\n").unwrap();
        assert_eq!(cfg_int.budget_usd, Some(5.0));

        for bad in ["0", "-2.5", "\"lots\""] {
            let err =
                StudioConfig::parse_toml(&format!("[studio]\nbudget_usd = {bad}\n")).unwrap_err();
            assert!(err.to_string().contains("budget_usd"), "{bad}: {err}");
        }
    }

    #[test]
    fn permissions_ask_unless_set_and_reject_typos() {
        let of = |toml: &str| StudioConfig::parse_toml(toml).map(|c| c.permissions);
        let ask = PermissionsConfig {
            edits: GateEditPolicy::Ask,
            trust_antigravity_sandbox: false,
        };
        assert_eq!(StudioConfig::default().permissions, ask);
        assert_eq!(of("").unwrap(), ask);
        assert_eq!(of("[permissions]\n").unwrap(), ask);
        assert_eq!(of("[permissions]\nedits = \"ask\"\n").unwrap(), ask);
        assert_eq!(
            of("[permissions]\nedits = \"allow\"\ntrust_antigravity_sandbox = true\n").unwrap(),
            PermissionsConfig {
                edits: GateEditPolicy::Allow,
                trust_antigravity_sandbox: true,
            }
        );
        for (bad, why) in [
            (
                "[permissions]\nedits = \"yes\"",
                "expected \"ask\" or \"allow\"",
            ),
            ("[permissions]\nedits = true", "'edits' to be a string"),
            (
                "[permissions]\ntrust_antigravity_sandbox = \"yes\"",
                "to be a boolean",
            ),
            ("[permissions]\nedit = \"allow\"", "permissions.edit"),
            ("[permissions]\nallow = [\"rm\"]", "permissions.allow"),
            ("permissions = \"allow\"", "[permissions] table"),
        ] {
            let e = of(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn studio_idle_and_spawn_settings() {
        let d = StudioConfig::default();
        assert!(d.auto_spawn_agents);
        assert_eq!(d.idle_lounge_secs, 120);

        let cfg = StudioConfig::parse_toml(
            "[studio]\nauto_spawn_agents = false\nidle_lounge_secs = 30\n",
        )
        .unwrap();
        assert!(!cfg.auto_spawn_agents);
        assert_eq!(cfg.idle_lounge_secs, 30);

        let err = StudioConfig::parse_toml("[studio]\nidle_lounge_secs = -1\n").unwrap_err();
        assert!(err.to_string().contains("idle_lounge_secs"), "{err}");
    }

    #[test]
    fn log_history_is_configurable() {
        assert_eq!(StudioConfig::default().log_history, 200);
        let cfg = StudioConfig::parse_toml("[studio]\nlog_history = 50\n").unwrap();
        assert_eq!(cfg.log_history, 50);
        for bad in ["0", "-3", "\"lots\""] {
            let err =
                StudioConfig::parse_toml(&format!("[studio]\nlog_history = {bad}\n")).unwrap_err();
            assert!(err.to_string().contains("log_history"), "{bad}: {err}");
        }
    }

    #[test]
    fn repo_hakoniwa_toml_parses_cleanly() {
        let cfg = StudioConfig::load_file(Path::new("hakoniwa.toml")).unwrap();
        assert_eq!(cfg.title, "HAKONIWA");
        assert_eq!(cfg.agents.len(), 3);
        assert_eq!(cfg.agents[0].id, "sora");
        assert_eq!(cfg.agents[1].style, AgentStyle::Ponytail);
        assert_eq!(cfg.agents[2].station, Station::ServerRack);
        let stages: Vec<_> = cfg.pipeline.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(stages, ["spec", "tickets", "tdd", "qa"]);
        assert!(cfg.pipeline[0].gate, "you approve the spec");
        assert!(
            cfg.pipeline[2].per_ticket,
            "Mina's tdd works through the tickets"
        );
        // Ren reviews each ticket, on another harness than the code was written with, and
        // a block goes back to Mina.
        assert_eq!(cfg.pipeline[2].reviewers, ["ren"]);
        assert_eq!(cfg.pipeline[2].max_fix_rounds, 2);
        assert_eq!(cfg.agents[2].harness, Some(Harness::Antigravity));
        // Ren checks the work; without a prompt the QA stage would redo it.
        let qa = &cfg.pipeline[3];
        assert!(qa.gate, "you read the QA report before merging");
        assert_eq!(qa.role.as_deref(), Some("ren"));
        assert!(qa
            .prompt
            .as_deref()
            .is_some_and(|p| p.contains("Don't change the code")));
    }

    #[test]
    fn custom_four_agent_toml_parses_all_traits() {
        let toml = r##"
            [studio]
            title = "TEAM STUDIO"
            midnight_mode = true

            [[agents]]
            id = "claude"
            name = "Claude"
            role = "/arch"
            station = "Whiteboard"
            hotkey = "1"
            outfit = "#D97757"
            hair = "#2D2A2E"
            style = "glasses"
            prop = "notebook"

            [[agents]]
            id = "codex"
            name = "Codex"
            role = "/impl"
            station = "DevDesk"
            hotkey = "2"
            outfit = "#6EE7B7"
            style = "cap"
            prop = "mug"
        "##;
        let cfg = StudioConfig::parse_toml(toml).unwrap();
        assert_eq!(cfg.title, "TEAM STUDIO");
        assert!(cfg.midnight_mode);
        assert_eq!(cfg.agents.len(), 2);
        assert_eq!(cfg.agents[1].style, AgentStyle::Cap);
        assert_eq!(cfg.agents[1].prop, WorkProp::Mug);
        assert_eq!(cfg.agents[1].outfit, HexColor([0x6E, 0xE7, 0xB7]));
    }

    #[test]
    fn invalid_configs_fail_fast_with_context() {
        // Duplicate IDs
        let dup = r#"
            [[agents]]
            id = "mina"
            [[agents]]
            id = "MINA"
        "#;
        assert!(StudioConfig::parse_toml(dup)
            .unwrap_err()
            .to_string()
            .contains("duplicate agent id"));

        // Invalid station
        let bad_station = r#"
            [[agents]]
            id = "mina"
            station = "RoofTop"
        "#;
        assert!(StudioConfig::parse_toml(bad_station)
            .unwrap_err()
            .to_string()
            .contains("invalid station"));

        // Invalid hex color
        let bad_hex = r##"
            [[agents]]
            id = "mina"
            outfit = "#12345"
        "##;
        assert!(StudioConfig::parse_toml(bad_hex)
            .unwrap_err()
            .to_string()
            .contains("invalid hex color"));
    }
}
