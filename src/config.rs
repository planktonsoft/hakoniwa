//! Validated studio, agent roster, and pipeline configuration loaded from `hakoniwa.toml`.
//!
//! All external strings (stations, hex colors, stage statuses, visual traits, unique agent IDs)
//! are parsed into constrained domain types at startup so invalid config fails fast with context.

use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs,
    path::{Component, Path, PathBuf},
};

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use toml_edit::{Document, Item, Table, TableLike};

use crate::forge::Forge;
use crate::team::{ReviewSlot, role_key};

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

/// The names each value goes by in the config: the first is what Hakoniwa calls it.
type Names<T> = &'static [(T, &'static [&'static str])];

/// The value that goes by `name`, whatever its case.
fn named<T: Copy>(name: &str, names: Names<T>) -> Option<T> {
    names
        .iter()
        .find(|(_, all)| all.iter().any(|n| n.eq_ignore_ascii_case(name)))
        .map(|(value, _)| *value)
}

fn name_of<T: PartialEq>(value: T, names: Names<T>) -> &'static str {
    names
        .iter()
        .find(|(v, _)| *v == value)
        .map_or("", |(_, all)| all[0])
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

/// Compared without the `-`, `_` and spaces of `dev-desk`.
const STATIONS: Names<Station> = &[
    (Station::Whiteboard, &["Whiteboard", "spec"]),
    (Station::DevDesk, &["DevDesk", "desk", "dev"]),
    (Station::ServerRack, &["ServerRack", "server", "rack", "qa"]),
    (Station::ApprovalGate, &["ApprovalGate", "gate", "approval"]),
    (Station::Lounge, &["Lounge", "coffee", "coffeelounge"]),
];

impl Station {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        named(raw.trim().replace(['-', '_', ' '], "").as_str(), STATIONS).ok_or_else(|| {
            ConfigError::new(format!(
                "invalid station '{raw}' (expected Whiteboard, DevDesk, ServerRack, ApprovalGate, or Lounge)"
            ))
        })
    }

    pub fn as_str(self) -> &'static str {
        name_of(self, STATIONS)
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

    /// Black or white, whichever reads better on this colour.
    pub fn ink(self) -> Color {
        let [r, g, b] = self.0.map(u32::from);
        let brightness = (r * 299 + g * 587 + b * 114) / 1000;
        if brightness >= 128 {
            Color::Black
        } else {
            Color::White
        }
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

/// What `harness` takes.
const HARNESSES: Names<Harness> = &[
    (Harness::Claude, &["claude", "claude-code"]),
    (Harness::Gemini, &["gemini", "gemini-cli"]),
    (Harness::Antigravity, &["antigravity", "agy"]),
    (Harness::Codex, &["codex", "codex-cli"]),
    (Harness::OpenCode, &["opencode", "open-code"]),
];

impl Harness {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        named(raw.trim(), HARNESSES).ok_or_else(|| {
            ConfigError::new(format!(
                "unknown harness '{raw}' (expected claude, gemini, antigravity, codex, opencode)"
            ))
        })
    }

    pub fn as_str(self) -> &'static str {
        name_of(self, HARNESSES)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentStyle {
    Plain,
    Glasses,
    Ponytail,
    Cap,
}

/// What `style` takes.
const STYLES: Names<AgentStyle> = &[
    (AgentStyle::Plain, &["plain", "default", "messy"]),
    (AgentStyle::Glasses, &["glasses"]),
    (AgentStyle::Ponytail, &["ponytail"]),
    (AgentStyle::Cap, &["cap", "hat"]),
];

impl AgentStyle {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        named(raw.trim(), STYLES).ok_or_else(|| {
            ConfigError::new(format!(
                "invalid agent style '{raw}' (expected plain, glasses, ponytail, or cap)"
            ))
        })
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

/// What `prop` takes.
const PROPS: Names<WorkProp> = &[
    (WorkProp::None, &["none"]),
    (WorkProp::Notebook, &["notebook", "notes"]),
    (WorkProp::Headphones, &["headphones"]),
    (WorkProp::Tablet, &["tablet", "pad"]),
    (WorkProp::Mug, &["mug", "coffee"]),
];

impl WorkProp {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        named(raw.trim(), PROPS).ok_or_else(|| {
            ConfigError::new(format!(
                "invalid agent prop '{raw}' (expected none, notebook, headphones, tablet, or mug)"
            ))
        })
    }

    /// Black for [`WorkProp::None`], which isn't drawn.
    pub fn color(self) -> [u8; 3] {
        const COLORS: [(WorkProp, [u8; 3]); 4] = [
            (WorkProp::Notebook, [245, 238, 220]),
            (WorkProp::Headphones, [68, 76, 96]),
            (WorkProp::Tablet, [96, 112, 136]),
            (WorkProp::Mug, [242, 236, 224]),
        ];
        COLORS
            .iter()
            .find(|(prop, _)| *prop == self)
            .map_or([0, 0, 0], |(_, color)| *color)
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

/// What a stage's `status` takes.
const STATUSES: Names<StageStatus> = &[
    (StageStatus::Done, &["done", "complete", "completed"]),
    (
        StageStatus::Active,
        &["active", "running", "in_progress", "in-progress"],
    ),
    (StageStatus::Pending, &["pending", "todo", "queued"]),
    (StageStatus::Failed, &["failed", "error"]),
];

impl StageStatus {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        named(raw.trim(), STATUSES).ok_or_else(|| {
            ConfigError::new(format!(
                "invalid stage status '{raw}' (expected done, active, pending, or failed)"
            ))
        })
    }
}

/// The demo QA stage's instruction: check the work, leave the code alone.
const QA_PROMPT: &str = "Check what the earlier stages built against the goal: run the tests and \
try it out. Don't change the code; report what fails.";

#[derive(Clone, Debug)]
pub struct PipelineStageConfig {
    pub name: String,
    pub status: StageStatus,
    /// Who does the stage when `/pipeline` runs: an agent id, name or role. None with a pool.
    pub role: Option<String>,
    /// `role = ["mina", "dev"]`: the pool of a `per_ticket` stage, each agent working one
    /// ticket at a time. An entry is an agent id or name, or a role, which stands for every
    /// agent that has it (see [`crate::team::expand`]). Empty when `role` is a single agent.
    pub pool: Vec<String>,
    /// How many of a `per_ticket` stage's tickets may be in flight at once (default: the
    /// number of agents in the pool).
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
    /// With `ship`: ask the stage's agent for a short Why, which each ticket's pull request
    /// and last commit show (see [`crate::why`]).
    pub why: bool,
    /// The fixed reviewers: agents (ids, names or roles) that always review the stage's
    /// result before it moves on.
    pub reviewers: Vec<String>,
    /// `reviewers = [{ role = "dev" }]`: the review slots. Hakoniwa picks the agents who fill
    /// them (see [`crate::team::fill_slots`]).
    pub review_slots: Vec<ReviewSlot>,
    /// How often a reviewer's `Verdict: block` sends the work back to the stage's agent
    /// before you decide at a gate.
    pub max_fix_rounds: u32,
    /// Whether a review that passes with nits sends them, once, to the stage's agent to fix
    /// or answer before the reviewers look again.
    pub nit_round: bool,
}

impl PipelineStageConfig {
    /// Whether the stage works its tickets in parallel: it has a pool or a `max_parallel`.
    /// A stage without either works as it always has.
    pub fn parallel(&self) -> bool {
        !self.pool.is_empty() || self.max_parallel.is_some()
    }

    /// Whether the stage ships its tickets one at a time, each on top of the one before.
    pub fn ships_in_turn(&self) -> bool {
        self.ship && !self.parallel()
    }

    /// Whether its work goes to reviewers.
    pub fn reviewed(&self) -> bool {
        !self.reviewers.is_empty() || !self.review_slots.is_empty()
    }

    /// How many tickets may be in flight at once when `workers` agents work them.
    pub fn ticket_limit(&self, workers: usize) -> usize {
        self.max_parallel.map_or(workers, |n| n as usize)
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
            why: false,
            reviewers: Vec::new(),
            review_slots: Vec::new(),
            max_fix_rounds: DEFAULT_FIX_ROUNDS,
            nit_round: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub id: String,
    pub name: String,
    pub role: String,
    /// Extra roles that commands find the agent by, after everyone's `role`. None is blank
    /// or repeats another, `role` included (see `read_extra_roles`).
    pub roles: Vec<String>,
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
            roles: Vec::new(),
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

impl StudioConfig {
    /// The folder with local tickets, as configured; `None` when tickets are the forge's issues.
    pub fn local_plans(&self) -> Option<&Path> {
        (self.tickets == Some(TicketSource::Local)).then_some(self.plans_dir.as_path())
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
    /// and once it is spent a pipeline starts no new ticket or fix round. Reported and estimated
    /// cost count; unpriced usage doesn't.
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
    /// `[studio] tickets`: where a `per_ticket` stage's tickets come from. `None`: the issues of
    /// the project's own forge.
    pub tickets: Option<TicketSource>,
    /// `[studio] forge`: where the project is hosted. `None`: its `origin` says.
    pub forge: Option<Forge>,
    /// `[studio] plans_dir`: with local tickets, the folder the features are in, relative to
    /// the project unless it is a full path.
    pub plans_dir: PathBuf,
    /// `[worktrees]`: when set, a `per_ticket` stage works each ticket in a git worktree of
    /// its own instead of the agent's folder.
    pub worktrees: Option<WorktreesConfig>,
    pub permissions: PermissionsConfig,
    /// `[pricing]`: your own prices per model. Empty without one.
    pub pricing: PriceTable,
}

/// `tickets`: where a `per_ticket` stage's tickets come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketSource {
    /// The repository's GitHub issues.
    Github,
    /// The ticket files under `plans_dir`.
    Local,
}

impl TicketSource {
    fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw {
            "github" => Ok(Self::Github),
            "local" => Ok(Self::Local),
            _ => Err(ConfigError::new(format!(
                "invalid studio.tickets '{raw}' (expected \"github\" or \"local\")"
            ))),
        }
    }
}

/// `plans_dir`. Git is told to leave this folder alone, so it can't be the project itself, and
/// a `..` would hide where it really is.
fn parse_plans_dir(tbl: &Table) -> Result<Option<PathBuf>, ConfigError> {
    let raw = not_blank(opt_str(tbl, "plans_dir")?, || {
        "studio.plans_dir cannot be empty; give a folder or leave it out for .scratch".into()
    })?;
    let Some(dir) = raw.map(|d| PathBuf::from(d.trim())) else {
        return Ok(None);
    };
    let named = |c: Component| matches!(c, Component::Normal(_));
    if !dir.components().any(named) || dir.components().any(|c| c == Component::ParentDir) {
        return Err(ConfigError::new(format!(
            "studio.plans_dir '{}' must be a folder of its own, without '..' (a full path may \
             point outside the project)",
            dir.display()
        )));
    }
    Ok(Some(dir))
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

/// Prices by model name, exactly as written in an agent's `model`: `gpt-5.1-codex` and
/// `openai/gpt-5.1-codex` are different entries.
pub type PriceTable = BTreeMap<String, ModelPrice>;

/// `[pricing."<model>"]`: what one model's tokens cost.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelPrice {
    /// For input tokens that weren't read from the cache.
    pub input: UsdPerMillion,
    pub cached_input: UsdPerMillion,
    pub output: UsdPerMillion,
}

/// A price in USD per million tokens: finite and never negative, since only
/// [`UsdPerMillion::parse`] builds one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsdPerMillion(f64);

impl UsdPerMillion {
    fn parse(item: &Item) -> Option<Self> {
        number(item)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(Self)
    }

    pub fn amount(self) -> f64 {
        self.0
    }
}

/// `[worktrees]`: where ticket worktrees go and how a new one is got ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreesConfig {
    /// Ticket worktrees go to `<dir>/issue-<n>` (a local ticket's to
    /// `<dir>/plan-<feature>-<n>`), relative to the project.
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
            tickets: None,
            forge: None,
            plans_dir: PathBuf::from(".scratch"),
            notify: true,
            agents: vec![
                AgentConfig {
                    id: "sora".to_string(),
                    name: "Sora".to_string(),
                    role: "/to-spec".to_string(),
                    roles: Vec::new(),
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
                    roles: Vec::new(),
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
                    roles: Vec::new(),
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
            pricing: PriceTable::new(),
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
        Self::parse_on(&text, origin_forge).map_err(|e| ConfigError {
            context: format!("{}: {}", path.display(), e.context),
            cause: e.cause,
        })
    }

    /// Reads `text` as the config of a project whose `origin` is on GitHub.
    pub fn parse_toml(text: &str) -> Result<Self, ConfigError> {
        Self::parse_on(text, Forge::default)
    }

    /// Reads `text`. Where a check depends on the forge, that is the one `text` names, or else
    /// `origin`'s, which is only looked up then.
    fn parse_on(text: &str, origin: fn() -> Forge) -> Result<Self, ConfigError> {
        let doc =
            Document::parse(text).map_err(|e| ConfigError::with_cause("TOML syntax error", e))?;
        let mut cfg = Self::default();
        read(SECTIONS, &mut cfg, &doc, "")?;
        check_tickets(&cfg, origin)?;
        check_shipping(&cfg, origin)?;
        Ok(cfg)
    }
}

/// The forge of the project Hakoniwa runs in. GitHub when git can't tell, as for the office,
/// which warns of it when it opens.
fn origin_forge() -> Forge {
    Forge::of_project(Path::new("git"), Path::new(".")).unwrap_or_default()
}

/// Refuses `tickets = "github"` for a project on GitLab: `gh` can't list its issues.
fn check_tickets(cfg: &StudioConfig, origin: fn() -> Forge) -> Result<(), ConfigError> {
    let wants_github = cfg.tickets == Some(TicketSource::Github);
    if wants_github && cfg.forge.unwrap_or_else(origin) == Forge::Gitlab {
        return Err(ConfigError::new(
            "studio.tickets = \"github\" can't be used, as the project is on GitLab: leave \
             tickets out to work its GitLab issues, or set it to \"local\" to work ticket files. \
             If the project is on GitHub, set studio.forge = \"github\"",
        ));
    }
    Ok(())
}

/// Something a stage that ships its tickets, or asks for a Why, needs.
struct ShippingNeed {
    /// Whether a stage lacks it; `tested` when `[worktrees]` sets a `test`, if only to `""`.
    lacks: fn(&PipelineStageConfig, tested: bool) -> bool,
    /// The mistake, after the stage's place, given the stage's name and what the forge calls a
    /// request to merge a branch.
    why: fn(&str, &str) -> String,
}

const SHIPPING_NEEDS: &[ShippingNeed] = &[
    ShippingNeed {
        lacks: |stage, _| stage.ship && !stage.per_ticket,
        why: |_, request| format!(".ship needs per_ticket = true: it opens a {request} per ticket"),
    },
    ShippingNeed {
        lacks: |stage, _| stage.why && !stage.ship,
        why: |name, request| {
            format!(".why needs ship = true: stage '{name}' opens no {request} to show it in")
        },
    },
    // Parallel tickets' requests open once they were tested together.
    ShippingNeed {
        lacks: |stage, tested| stage.ship && stage.parallel() && !tested,
        why: |_, request| {
            format!(
                " ships tickets worked in parallel, which needs [worktrees] test: your full \
                 suite, run on all of them merged together before any {request} opens (or \
                 test = \"\" to open them without one)"
            )
        },
    },
];

/// Whether each stage that ships, or asks for a Why, has what it needs. A mistake is told in the
/// words of the forge the config names, or else of `origin`.
fn check_shipping(cfg: &StudioConfig, origin: fn() -> Forge) -> Result<(), ConfigError> {
    let tested = cfg.worktrees.as_ref().is_some_and(|w| w.test.is_some());
    let mistake = cfg.pipeline.iter().enumerate().find_map(|(i, stage)| {
        let need = SHIPPING_NEEDS.iter().find(|n| (n.lacks)(stage, tested))?;
        Some((i, stage, need))
    });
    let Some((i, stage, need)) = mistake else {
        return Ok(());
    };
    let request = cfg.forge.unwrap_or_else(origin).request();
    let why = (need.why)(&stage.name, request);
    Err(ConfigError::new(format!("pipeline[{i}]{why}")))
}

/// Reads one key (or a few that belong together) of a table into `T`. The last argument is
/// the table's name in errors, such as `agents[0]`.
type Key<T> = fn(&mut T, &Table, &str) -> Result<(), ConfigError>;

/// Reads a table key by key, in order, stopping at the first mistake.
fn read<T>(keys: &[Key<T>], into: &mut T, tbl: &Table, scope: &str) -> Result<(), ConfigError> {
    keys.iter().try_for_each(|key| key(into, tbl, scope))
}

/// Replaces what is in `slot` when the config gives a value.
fn put<T>(slot: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *slot = value;
    }
}

const SECTIONS: &[Key<StudioConfig>] = &[
    |cfg, doc, _| match doc.get("studio").and_then(Item::as_table) {
        Some(studio) => read(STUDIO_KEYS, cfg, studio, "studio"),
        None => Ok(()),
    },
    read_agents,
    read_pipeline,
    |cfg, doc, _| {
        put(
            &mut cfg.permissions,
            section(doc, "permissions", parse_permissions)?,
        );
        Ok(())
    },
    |cfg, doc, _| {
        cfg.worktrees = section(doc, "worktrees", parse_worktrees)?;
        Ok(())
    },
    |cfg, doc, _| {
        put(&mut cfg.pricing, section(doc, "pricing", parse_pricing)?);
        Ok(())
    },
    check_parallel_stages,
    |cfg, doc, _| {
        cfg.permission_mode = studio_permission_mode(doc, &cfg.agents)?;
        Ok(())
    },
];

const STUDIO_KEYS: &[Key<StudioConfig>] = &[
    |o, t, _| {
        put(&mut o.title, parse_title(t)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.midnight_mode, opt_bool(t, "midnight_mode")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.events_file, opt_path(t, "events_file")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.decisions_file, opt_path(t, "decisions_file")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.office_bg, opt_path(t, "office_bg")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.auto_spawn_agents, opt_bool(t, "auto_spawn_agents")?);
        Ok(())
    },
    |o, t, _| {
        let expected = "expected 'idle_lounge_secs' to be a whole number of seconds (0 or more)";
        put(
            &mut o.idle_lounge_secs,
            opt(t, "idle_lounge_secs", |i| int(i, 0..), || expected.into())?,
        );
        Ok(())
    },
    |o, t, _| {
        let expected = "expected 'log_history' to be a number of log entries (1 or more)";
        put(
            &mut o.log_history,
            opt(t, "log_history", |i| int(i, 1..), || expected.into())?,
        );
        Ok(())
    },
    |o, t, _| {
        let expected = "expected 'budget_usd' to be a positive USD amount (e.g. 5.0)";
        o.budget_usd = opt(t, "budget_usd", positive_amount, || expected.into())?;
        Ok(())
    },
    |o, t, _| {
        let expected = "expected 'max_parallel_runs' to be a number of runs at once (1 or more)";
        o.max_parallel_runs = opt(t, "max_parallel_runs", |i| int(i, 1..), || expected.into())?;
        Ok(())
    },
    |o, t, _| {
        o.tickets = opt_with(t, "tickets", TicketSource::parse)?;
        Ok(())
    },
    |o, t, _| {
        o.forge = opt_with(t, "forge", Forge::parse)?;
        Ok(())
    },
    |o, t, _| {
        put(&mut o.plans_dir, parse_plans_dir(t)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.notify, opt_bool(t, "notify")?);
        Ok(())
    },
];

/// The table `name`, read by `parse`, if the file has one.
fn section<T>(
    doc: &Table,
    name: &str,
    parse: fn(&Table) -> Result<T, ConfigError>,
) -> Result<Option<T>, ConfigError> {
    let Some(item) = doc.get(name) else {
        return Ok(None);
    };
    let tbl = item
        .as_table()
        .ok_or_else(|| ConfigError::new(format!("expected a [{name}] table")))?;
    parse(tbl).map(Some)
}

/// The tables of `[[name]]`, if the file has any.
fn table_array<'a>(
    doc: &'a Table,
    name: &str,
) -> Result<Option<&'a toml_edit::ArrayOfTables>, ConfigError> {
    let Some(item) = doc.get(name) else {
        return Ok(None);
    };
    item.as_array_of_tables()
        .map(Some)
        .ok_or_else(|| ConfigError::new(format!("expected [[{name}]] array of tables")))
}

fn read_agents(cfg: &mut StudioConfig, doc: &Table, _: &str) -> Result<(), ConfigError> {
    let Some(tables) = table_array(doc, "agents")? else {
        return Ok(());
    };
    if tables.is_empty() {
        return Err(ConfigError::new(
            "[[agents]] must contain at least one agent",
        ));
    }
    cfg.agents = parse_agents(tables)?;
    // The demo chain names the demo team. A file with a team of its own but no stages
    // gets no stages, rather than a chain whose agents it doesn't have.
    cfg.pipeline = Vec::new();
    Ok(())
}

fn parse_agents(tables: &toml_edit::ArrayOfTables) -> Result<Vec<AgentConfig>, ConfigError> {
    let mut seen_ids = HashSet::new();
    let mut agents = Vec::with_capacity(tables.len());
    for (idx, tbl) in tables.iter().enumerate() {
        let agent = parse_agent_table(idx, tbl)?;
        if !seen_ids.insert(agent.id.to_ascii_lowercase()) {
            return Err(ConfigError::new(format!(
                "duplicate agent id '{}' in [[agents]]",
                agent.id
            )));
        }
        agents.push(agent);
    }
    Ok(agents)
}

fn read_pipeline(cfg: &mut StudioConfig, doc: &Table, _: &str) -> Result<(), ConfigError> {
    if let Some(tables) = table_array(doc, "pipeline")? {
        cfg.pipeline = tables
            .iter()
            .enumerate()
            .map(|(idx, tbl)| parse_stage(idx, tbl))
            .collect::<Result<_, _>>()?;
    }
    Ok(())
}

fn parse_stage(idx: usize, tbl: &Table) -> Result<PipelineStageConfig, ConfigError> {
    let scope = format!("pipeline[{idx}]");
    let name = req_str(tbl, "name", &scope)?;
    let mut stage = PipelineStageConfig::named(&name, StageStatus::Pending);
    read(STAGE_KEYS, &mut stage, tbl, &scope)?;
    Ok(stage)
}

const STAGE_KEYS: &[Key<PipelineStageConfig>] = &[
    |o, t, _| {
        put(&mut o.status, opt_with(t, "status", StageStatus::parse)?);
        Ok(())
    },
    read_reviewers,
    read_fix_rounds,
    read_nit_round,
    |o, t, _| {
        put(&mut o.per_ticket, opt_bool(t, "per_ticket")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.ship, opt_bool(t, "ship")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.why, opt_bool(t, "why")?);
        Ok(())
    },
    read_role,
    read_max_parallel,
    |o, t, scope| {
        o.skill = bare_name(t, "skill", scope)?;
        Ok(())
    },
    |o, t, scope| {
        o.prompt = stage_text(t, "prompt", scope)?.map(|p| p.trim().to_string());
        Ok(())
    },
    |o, t, _| {
        o.station = opt_with(t, "station", Station::parse)?;
        Ok(())
    },
    |o, t, _| {
        put(&mut o.gate, opt_bool(t, "gate")?);
        Ok(())
    },
];

/// The `key` of a stage or of one of its review slots, which can't be blank.
fn stage_text(tbl: &dyn TableLike, key: &str, scope: &str) -> Result<Option<String>, ConfigError> {
    not_blank(opt_str(tbl, key)?, || {
        format!("{scope}.{key} is empty; give a value or leave it out")
    })
}

/// The name of an agent or skill, without the `@` or `/` it may be written with.
fn bare_name(tbl: &Table, key: &str, scope: &str) -> Result<Option<String>, ConfigError> {
    let name = stage_text(tbl, key, scope)?;
    Ok(name.map(|n| n.trim().trim_start_matches(['/', '@']).to_string()))
}

/// `reviewers`: a list of fixed reviewers (strings) and review slots (tables), in any order.
fn read_reviewers(
    stage: &mut PipelineStageConfig,
    tbl: &Table,
    scope: &str,
) -> Result<(), ConfigError> {
    let entries = opt(
        tbl,
        "reviewers",
        |item| item.as_array().cloned(),
        || not_reviewers(scope),
    )?;
    let mut entries = entries.iter().flatten().enumerate();
    entries.try_for_each(|(i, entry)| read_reviewer(stage, entry, i, scope))
}

/// Entry `i` of `reviewers`.
fn read_reviewer(
    stage: &mut PipelineStageConfig,
    entry: &toml_edit::Value,
    i: usize,
    scope: &str,
) -> Result<(), ConfigError> {
    if let Some(agent) = entry.as_str() {
        let agent = agent.trim_start_matches('@').to_string();
        stage.reviewers.push(agent);
    } else if let Some(slot) = entry.as_inline_table() {
        let slot = review_slot(slot, &format!("{scope}.reviewers[{i}]"))?;
        stage.review_slots.push(slot);
    } else {
        return Err(ConfigError::new(not_reviewers(scope)));
    }
    Ok(())
}

fn not_reviewers(scope: &str) -> String {
    format!(
        "{scope}.reviewers must be a list of agents, or of roles to pick one by, \
         like [\"ren\", {{ role = \"security\" }}]"
    )
}

/// A review slot: `{ role = "security", prompt = "Check paths." }`, where `prompt` may be left
/// out.
fn review_slot(slot: &dyn TableLike, scope: &str) -> Result<ReviewSlot, ConfigError> {
    only_keys(slot, scope, &["role", "prompt"])?;
    Ok(ReviewSlot {
        role: slot_role(slot, scope)?,
        prompt: stage_text(slot, "prompt", scope)?.map(|p| p.trim().to_string()),
    })
}

/// The role of a review slot, without the `@`, `/` and spaces it may be written with at its
/// start, in any order.
fn slot_role(slot: &dyn TableLike, scope: &str) -> Result<String, ConfigError> {
    let role = req_str(slot, "role", scope)?;
    let bare = role
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '/' | '@'))
        .trim_end();
    if bare.is_empty() {
        return Err(empty_field(scope, "role"));
    }
    Ok(bare.to_string())
}

fn read_fix_rounds(
    stage: &mut PipelineStageConfig,
    tbl: &Table,
    scope: &str,
) -> Result<(), ConfigError> {
    if tbl.contains_key("max_fix_rounds") && !stage.reviewed() {
        return Err(ConfigError::new(format!(
            "{scope}.max_fix_rounds is for a stage with reviewers; add reviewers or leave it out"
        )));
    }
    let rounds = opt(
        tbl,
        "max_fix_rounds",
        |i| int(i, 0..=MAX_FIX_ROUNDS),
        || format!("{scope}.max_fix_rounds must be a number from 0 to {MAX_FIX_ROUNDS}"),
    )?;
    put(&mut stage.max_fix_rounds, rounds);
    Ok(())
}

fn read_nit_round(
    stage: &mut PipelineStageConfig,
    tbl: &Table,
    scope: &str,
) -> Result<(), ConfigError> {
    if tbl.contains_key("nit_round") && !stage.reviewed() {
        return Err(ConfigError::new(format!(
            "{scope}.nit_round is for a stage with reviewers; add reviewers or leave it out"
        )));
    }
    put(&mut stage.nit_round, opt_bool(tbl, "nit_round")?);
    Ok(())
}

/// `role`: an agent, or a list of them, which is the stage's pool.
fn read_role(stage: &mut PipelineStageConfig, tbl: &Table, scope: &str) -> Result<(), ConfigError> {
    let Some(list) = tbl.get("role").filter(|i| i.is_array()) else {
        stage.role = bare_name(tbl, "role", scope)?;
        return Ok(());
    };
    stage.pool = parse_pool(list, scope)?;
    if !stage.per_ticket {
        return Err(ConfigError::new(format!(
            "{scope}.role is a list: a pool needs per_ticket = true, so each agent can take a ticket"
        )));
    }
    Ok(())
}

fn parse_pool(list: &Item, scope: &str) -> Result<Vec<String>, ConfigError> {
    let pool: Vec<String> = str_list(list)
        .unwrap_or_default()
        .iter()
        .map(|a| a.trim().trim_start_matches(['/', '@']).to_string())
        .collect();
    if pool.is_empty() || pool.iter().any(String::is_empty) {
        return Err(ConfigError::new(format!(
            "{scope}.role must be an agent, or a list of agents like [\"mina\", \"kai\"]"
        )));
    }
    let mut seen = HashSet::new();
    match pool.iter().find(|a| !seen.insert(a.to_ascii_lowercase())) {
        Some(twice) => Err(ConfigError::new(format!(
            "{scope}.role lists {twice} twice"
        ))),
        None => Ok(pool),
    }
}

fn read_max_parallel(
    stage: &mut PipelineStageConfig,
    tbl: &Table,
    scope: &str,
) -> Result<(), ConfigError> {
    if tbl.contains_key("max_parallel") && !stage.per_ticket {
        return Err(ConfigError::new(format!(
            "{scope}.max_parallel is for a per_ticket stage; add per_ticket = true or leave it out"
        )));
    }
    stage.max_parallel = opt(
        tbl,
        "max_parallel",
        |i| int(i, 1..),
        || format!("{scope}.max_parallel must be a number of tickets (1 or more)"),
    )?;
    Ok(())
}

/// Stages that work tickets in parallel need `[worktrees]`.
fn check_parallel_stages(cfg: &mut StudioConfig, _: &Table, _: &str) -> Result<(), ConfigError> {
    let parallel = cfg.pipeline.iter().position(PipelineStageConfig::parallel);
    match parallel {
        Some(i) if cfg.worktrees.is_none() => Err(ConfigError::new(format!(
            "pipeline[{i}] works tickets in parallel (a role list or max_parallel), \
             which needs a [worktrees] section: each ticket gets a worktree of its own"
        ))),
        _ => Ok(()),
    }
}

fn parse_title(studio: &Table) -> Result<Option<String>, ConfigError> {
    not_blank(opt_str(studio, "title")?, || {
        "studio.title cannot be empty".into()
    })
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
    let mut agent = AgentConfig {
        name: id.clone(),
        id,
        role: "/work".to_string(),
        roles: Vec::new(),
        station: Station::DevDesk,
        command: None,
        hotkey: None,
        hotkey_station: Station::DevDesk,
        outfit: default_outfit_for_index(idx),
        hair: HexColor::from_rgb(42, 46, 62),
        open_cardigan: false,
        style: AgentStyle::Plain,
        prop: WorkProp::None,
        sprite: None,
        alert: false,
        harness: None,
        model: None,
        effort: None,
        permission_mode: None,
        worktree: None,
        skills: Vec::new(),
    };
    read(AGENT_KEYS, &mut agent, tbl, &scope)?;
    Ok(agent)
}

const AGENT_KEYS: &[Key<AgentConfig>] = &[
    |o, t, _| {
        put(&mut o.name, opt_str(t, "name")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.role, opt_str(t, "role")?);
        Ok(())
    },
    read_extra_roles,
    |o, t, scope| {
        put(&mut o.station, agent_station(t, scope)?);
        Ok(())
    },
    |o, t, _| {
        o.command = opt_str(t, "command")?;
        Ok(())
    },
    |o, t, scope| {
        o.hotkey = agent_hotkey(t, scope)?;
        Ok(())
    },
    |o, t, _| {
        o.hotkey_station = opt_with(t, "hotkey_station", Station::parse)?.unwrap_or(o.station);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.outfit, opt_with(t, "outfit", HexColor::parse)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.hair, opt_with(t, "hair", HexColor::parse)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.open_cardigan, opt_bool(t, "open_cardigan")?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.style, opt_with(t, "style", AgentStyle::parse)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.prop, opt_with(t, "prop", WorkProp::parse)?);
        Ok(())
    },
    |o, t, _| {
        o.sprite = opt_path(t, "sprite")?;
        Ok(())
    },
    |o, t, _| {
        put(&mut o.alert, opt_bool(t, "alert")?);
        Ok(())
    },
    |o, t, scope| {
        let name = opt_str(t, "harness")?;
        o.harness = name
            .map(|h| Harness::parse(&h))
            .transpose()
            .map_err(|e| ConfigError::new(format!("{scope}.harness: {}", e.context)))?;
        Ok(())
    },
    |o, t, _| {
        o.model = opt_str(t, "model")?;
        Ok(())
    },
    |o, t, scope| {
        let level = opt_str(t, "effort")?;
        o.effort = level
            .map(|e| parse_effort(&e, scope, o.harness))
            .transpose()?;
        Ok(())
    },
    |o, t, scope| {
        o.permission_mode = agent_permission_mode(t, scope, o.harness)?;
        Ok(())
    },
    |o, t, scope| {
        let folder = not_blank(opt_str(t, "worktree")?, || {
            format!("{scope}.worktree is empty; give a folder path or leave it out")
        })?;
        o.worktree = folder.map(PathBuf::from);
        Ok(())
    },
    |o, t, scope| {
        let skills = opt(t, "skills", str_list, || {
            format!("{scope}.skills must be a list of names, like [\"tdd\"]")
        })?;
        o.skills = skills.unwrap_or_default();
        Ok(())
    },
];

/// `roles`: what else the agent is besides its `role`, which is read before it. Each is a
/// name, and an agent has it once: `tdd`, `TDD` and `/tdd` are the same role here, and `role`
/// counts too.
fn read_extra_roles(agent: &mut AgentConfig, tbl: &Table, scope: &str) -> Result<(), ConfigError> {
    let list = opt(tbl, "roles", str_list, || {
        format!("{scope}.roles must be a list of roles, like [\"security\"]")
    })?;
    let roles: Vec<String> = list
        .unwrap_or_default()
        .iter()
        // Commands drop the `@` of the agent they name, so a role kept with one is never found.
        .map(|r| r.trim().trim_start_matches('@').trim().to_string())
        .collect();
    if roles.iter().any(|r| role_key(r).is_empty()) {
        return Err(ConfigError::new(format!(
            "{scope}.roles has an empty role; give it a name or leave it out"
        )));
    }
    let mut seen = HashSet::from([role_key(&agent.role)]);
    if let Some(twice) = roles.iter().find(|r| !seen.insert(role_key(r))) {
        return Err(ConfigError::new(format!(
            "{scope}.roles gives '{twice}' twice: case and a leading '/' make no difference, \
             and its role '{}' counts",
            agent.role
        )));
    }
    agent.roles = roles;
    Ok(())
}

/// `station`, or its other name `home_station`.
fn agent_station(tbl: &Table, scope: &str) -> Result<Option<Station>, ConfigError> {
    let (station, home) = (opt_str(tbl, "station")?, opt_str(tbl, "home_station")?);
    if station.is_some() && home.is_some() {
        return Err(ConfigError::new(format!(
            "{scope} sets both 'station' and 'home_station'; use one"
        )));
    }
    station.or(home).map(|s| Station::parse(&s)).transpose()
}

fn agent_hotkey(tbl: &Table, scope: &str) -> Result<Option<char>, ConfigError> {
    let Some(key) = opt_str(tbl, "hotkey")? else {
        return Ok(None);
    };
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(Some(c)),
        _ => Err(ConfigError::new(format!(
            "{scope}.hotkey '{key}' must be a single character"
        ))),
    }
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

/// A key it doesn't know is an error: a mistyped permission that is quietly ignored would
/// leave you guessing what the gate lets through.
fn parse_permissions(tbl: &Table) -> Result<PermissionsConfig, ConfigError> {
    only_keys(tbl, "permissions", &["edits", "trust_antigravity_sandbox"])?;
    Ok(PermissionsConfig {
        edits: opt_with(tbl, "edits", GateEditPolicy::parse)?.unwrap_or_default(),
        trust_antigravity_sandbox: opt_bool(tbl, "trust_antigravity_sandbox")?.unwrap_or_default(),
    })
}

/// `[pricing]`: a price for each model it names, whether or not an agent uses that model.
fn parse_pricing(tbl: &Table) -> Result<PriceTable, ConfigError> {
    tbl.iter()
        .map(|(model, entry)| Ok((model.to_string(), parse_model_price(model, entry)?)))
        .collect()
}

/// The price of `model`, in USD per million tokens. Without `cached_input`, cached tokens cost
/// as much as `input`, so leaving it out overestimates what was spent rather than
/// underestimating it. A key it doesn't know is an error, so a typo can't pass for that.
fn parse_model_price(model: &str, entry: &Item) -> Result<ModelPrice, ConfigError> {
    let scope = format!("pricing.{model:?}");
    let prices = price_keys(entry, &scope)?;
    let input = required_price(prices, &scope, "input")?;
    Ok(ModelPrice {
        input,
        cached_input: opt_price(prices, &scope, "cached_input")?.unwrap_or(input),
        output: required_price(prices, &scope, "output")?,
    })
}

/// The table of prices in `entry`, with no keys but the three it may have.
fn price_keys<'a>(entry: &'a Item, scope: &str) -> Result<&'a dyn TableLike, ConfigError> {
    let prices = entry.as_table_like().ok_or_else(|| {
        ConfigError::new(format!(
            "expected {scope} to be a table with input and output prices"
        ))
    })?;
    // Before the prices are read: a mistyped `output` is a typo, not a missing price.
    only_keys(prices, scope, &["input", "cached_input", "output"])?;
    Ok(prices)
}

fn required_price(
    tbl: &dyn TableLike,
    scope: &str,
    key: &str,
) -> Result<UsdPerMillion, ConfigError> {
    opt_price(tbl, scope, key)?.ok_or_else(|| {
        ConfigError::new(format!(
            "missing '{scope}.{key}' (a price in USD per million tokens)"
        ))
    })
}

fn opt_price(
    tbl: &dyn TableLike,
    scope: &str,
    key: &str,
) -> Result<Option<UsdPerMillion>, ConfigError> {
    opt(tbl, key, UsdPerMillion::parse, || {
        format!("expected '{scope}.{key}' to be a price in USD per million tokens (0 or more)")
    })
}

fn parse_worktrees(tbl: &Table) -> Result<WorktreesConfig, ConfigError> {
    let mut wt = WorktreesConfig::default();
    read(WORKTREE_KEYS, &mut wt, tbl, "worktrees")?;
    Ok(wt)
}

const WORKTREE_KEYS: &[Key<WorktreesConfig>] = &[
    |o, t, _| {
        let dir = not_blank(opt_str(t, "dir")?, || {
            "worktrees.dir cannot be empty".into()
        })?;
        put(&mut o.dir, dir.map(|d| PathBuf::from(d.trim())));
        Ok(())
    },
    |o, t, _| {
        put(&mut o.copy, parse_copy(t)?);
        Ok(())
    },
    |o, t, _| {
        o.setup = worktree_command(t, "setup")?;
        Ok(())
    },
    |o, t, _| {
        o.teardown = worktree_command(t, "teardown")?;
        Ok(())
    },
    // `test = ""` says on purpose that there is no suite.
    |o, t, _| {
        o.test = opt_str(t, "test")?;
        Ok(())
    },
    |o, t, _| {
        put(&mut o.port_base, parse_port(t, "port_base", 1024)?);
        Ok(())
    },
    |o, t, _| {
        put(&mut o.port_block, parse_port(t, "port_block", 1)?);
        Ok(())
    },
    |o, _, _| {
        if u32::from(o.port_base) + u32::from(o.port_block) > 65_536 {
            return Err(ConfigError::new(
                "worktrees.port_base + port_block must stay within port 65535",
            ));
        }
        Ok(())
    },
    |o, t, _| {
        o.env = parse_env(t)?;
        Ok(())
    },
];

fn worktree_command(tbl: &Table, key: &str) -> Result<Option<String>, ConfigError> {
    not_blank(opt_str(tbl, key)?, || {
        format!("worktrees.{key} cannot be empty; leave it out for no {key}")
    })
}

fn parse_port(tbl: &Table, key: &str, min: u16) -> Result<Option<u16>, ConfigError> {
    opt(
        tbl,
        key,
        |i| int(i, min..),
        || format!("worktrees.{key} must be a whole number from {min} to 65535"),
    )
}

/// `copy`. Only files inside the project are copied, into the same place in the worktree.
fn parse_copy(tbl: &Table) -> Result<Option<Vec<String>>, ConfigError> {
    let files = opt(tbl, "copy", str_list, || {
        "worktrees.copy must be a list of files, like [\".env\"]".into()
    })?;
    match files.iter().flatten().find(|f| !is_inside_path(f)) {
        Some(f) => Err(ConfigError::new(format!(
            "worktrees.copy: '{f}' must be a path inside the project, like \".env\""
        ))),
        None => Ok(files),
    }
}

/// Whether `file` names something below the folder it is relative to.
fn is_inside_path(file: &str) -> bool {
    let path = Path::new(file);
    !file.trim().is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// `[worktrees.env]`.
fn parse_env(tbl: &Table) -> Result<Vec<(String, String)>, ConfigError> {
    let Some(item) = tbl.get("env") else {
        return Ok(Vec::new());
    };
    item.as_table_like()
        .ok_or_else(|| ConfigError::new("expected a [worktrees.env] table"))?
        .iter()
        .map(|(key, value)| Ok((key.to_string(), parse_env_value(key, value)?)))
        .collect()
}

fn parse_env_value(key: &str, value: &Item) -> Result<String, ConfigError> {
    if !is_variable_name(key) {
        return Err(ConfigError::new(format!(
            "worktrees.env: '{key}' isn't a variable name (letters, digits and _)"
        )));
    }
    let value = value
        .as_str()
        .ok_or_else(|| ConfigError::new(format!("worktrees.env.{key} must be a string")))?;
    let known = |name: &str| ENV_PLACEHOLDERS.contains(&name).then(String::new);
    fill_placeholders(value, known).map_err(|e| {
        ConfigError::new(format!(
            "worktrees.env.{key}: {e}; it can use {} ({{{{ and }}}} for a brace)",
            ENV_PLACEHOLDERS.map(|p| format!("{{{p}}}")).join(", ")
        ))
    })?;
    Ok(value.to_string())
}

fn is_variable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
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

fn req_str(tbl: &dyn TableLike, key: &str, scope: &str) -> Result<String, ConfigError> {
    let value = opt_str(tbl, key)?
        .ok_or_else(|| ConfigError::new(format!("missing required field '{scope}.{key}'")))?;
    if value.trim().is_empty() {
        return Err(empty_field(scope, key));
    }
    Ok(value)
}

fn empty_field(scope: &str, key: &str) -> ConfigError {
    ConfigError::new(format!("field '{scope}.{key}' cannot be empty"))
}

/// `value`, or the error `problem` when it is there but blank.
fn not_blank(
    value: Option<String>,
    problem: impl FnOnce() -> String,
) -> Result<Option<String>, ConfigError> {
    match value {
        Some(v) if v.trim().is_empty() => Err(ConfigError::new(problem())),
        v => Ok(v),
    }
}

/// An error if `tbl` has a key that isn't one of `known`.
fn only_keys(tbl: &dyn TableLike, scope: &str, known: &[&str]) -> Result<(), ConfigError> {
    match tbl.iter().find(|(key, _)| !known.contains(key)) {
        None => Ok(()),
        Some((key, _)) => Err(ConfigError::new(format!(
            "unknown key '{scope}.{key}' (expected {})",
            known.join(" or ")
        ))),
    }
}

/// `key` as `convert` reads it, or the error `problem` when it can't.
fn opt<T>(
    tbl: &dyn TableLike,
    key: &str,
    convert: impl FnOnce(&Item) -> Option<T>,
    problem: impl FnOnce() -> String,
) -> Result<Option<T>, ConfigError> {
    let Some(item) = tbl.get(key) else {
        return Ok(None);
    };
    match convert(item) {
        Some(value) => Ok(Some(value)),
        None => Err(ConfigError::new(problem())),
    }
}

/// A whole number within `range`.
fn int<T: TryFrom<i64> + PartialOrd>(
    item: &Item,
    range: impl std::ops::RangeBounds<T>,
) -> Option<T> {
    let n = T::try_from(item.as_integer()?).ok()?;
    range.contains(&n).then_some(n)
}

/// A number written as an integer or a float.
fn number(item: &Item) -> Option<f64> {
    item.as_float()
        .or_else(|| item.as_integer().map(|n| n as f64))
}

fn positive_amount(item: &Item) -> Option<f64> {
    number(item).filter(|v| v.is_finite() && *v > 0.0)
}

/// A list with nothing but strings in it.
fn str_list(item: &Item) -> Option<Vec<String>> {
    item.as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn opt_path(tbl: &Table, key: &str) -> Result<Option<PathBuf>, ConfigError> {
    Ok(opt_str(tbl, key)?.map(PathBuf::from))
}

/// A string that `parse` turns into a value.
fn opt_with<T>(
    tbl: &Table,
    key: &str,
    parse: fn(&str) -> Result<T, ConfigError>,
) -> Result<Option<T>, ConfigError> {
    opt_str(tbl, key)?.map(|s| parse(&s)).transpose()
}

fn opt_str(tbl: &dyn TableLike, key: &str) -> Result<Option<String>, ConfigError> {
    let convert = |item: &Item| item.as_str().map(str::to_string);
    opt(tbl, key, convert, || {
        format!("expected '{key}' to be a string")
    })
}

fn opt_bool(tbl: &Table, key: &str) -> Result<Option<bool>, ConfigError> {
    opt(tbl, key, Item::as_bool, || {
        format!("expected '{key}' to be a boolean")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_reads_back_as_its_value() {
        fn check<T: Copy + PartialEq + fmt::Debug>(
            names: Names<T>,
            count: usize,
            parse: fn(&str) -> Result<T, ConfigError>,
        ) {
            assert_eq!(names.len(), count);
            for (value, all) in names {
                for name in *all {
                    let shouted = format!(" {} ", name.to_uppercase());
                    assert_eq!(parse(&shouted).unwrap(), *value, "{name}");
                }
            }
            assert!(parse("nope").unwrap_err().to_string().contains("'nope'"));
        }
        check(STATIONS, 5, Station::parse);
        check(HARNESSES, 5, Harness::parse);
        check(STYLES, 4, AgentStyle::parse);
        check(PROPS, 5, WorkProp::parse);
        check(STATUSES, 4, StageStatus::parse);
        assert_eq!(Station::parse("dev-desk").unwrap(), Station::DevDesk);
    }

    /// The matches here don't compile until a new variant is added to them, a reminder that
    /// it needs a line in its table too.
    #[test]
    fn every_value_has_a_name_and_a_prop_its_color() {
        for (station, _) in STATIONS {
            let name = match station {
                Station::Whiteboard => "Whiteboard",
                Station::DevDesk => "DevDesk",
                Station::ServerRack => "ServerRack",
                Station::ApprovalGate => "ApprovalGate",
                Station::Lounge => "Lounge",
            };
            assert_eq!(station.as_str(), name);
        }
        for (harness, _) in HARNESSES {
            let name = match harness {
                Harness::Claude => "claude",
                Harness::Gemini => "gemini",
                Harness::Antigravity => "antigravity",
                Harness::Codex => "codex",
                Harness::OpenCode => "opencode",
            };
            assert_eq!(harness.as_str(), name);
        }
        for (prop, _) in PROPS {
            let color = match prop {
                WorkProp::None => [0, 0, 0],
                WorkProp::Notebook => [245, 238, 220],
                WorkProp::Headphones => [68, 76, 96],
                WorkProp::Tablet => [96, 112, 136],
                WorkProp::Mug => [242, 236, 224],
            };
            assert_eq!(prop.color(), color);
        }
    }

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
        modes(
            "[studio]\npermission_mode = \"default\"\n[[agents]]\nid = \"a\"\nharness = \"codex\"\n",
        );
    }

    #[test]
    fn local_tickets_are_a_setting_that_leaves_github_the_default() {
        let read = |studio: &str| StudioConfig::parse_toml(&format!("[studio]\n{studio}\n"));
        let plans = |studio: &str| read(studio).unwrap().local_plans().map(Path::to_path_buf);
        assert_eq!(plans(""), None);
        assert_eq!(plans("tickets = \"github\"\nplans_dir = \"plans\""), None);
        assert_eq!(plans("tickets = \"local\""), Some(".scratch".into()));
        assert_eq!(
            plans("tickets = \"local\"\nplans_dir = \" docs/plans \""),
            Some("docs/plans".into())
        );
        for (studio, why) in [
            ("tickets = \"gitlab\"", "invalid studio.tickets 'gitlab'"),
            ("tickets = \"Local\"", "invalid studio.tickets 'Local'"),
            ("plans_dir = \"\"", "studio.plans_dir cannot be empty"),
            ("plans_dir = \"  \"", "studio.plans_dir cannot be empty"),
            (
                "plans_dir = \".\"",
                "studio.plans_dir '.' must be a folder of its own",
            ),
            (
                "plans_dir = \"/\"",
                "studio.plans_dir '/' must be a folder of its own",
            ),
            ("plans_dir = \"a/..\"", "without '..'"),
        ] {
            let e = read(studio).unwrap_err().to_string();
            assert!(e.contains(why), "{studio}: {e}");
        }
    }

    #[test]
    fn github_tickets_are_refused_on_a_gitlab_project_and_nothing_else_is() {
        let refused = "studio.tickets = \"github\" can't be used, as the project is on GitLab";
        let github: fn() -> Forge = || Forge::Github;
        let gitlab: fn() -> Forge = || Forge::Gitlab;
        for (studio, origin, why) in [
            ("tickets = \"github\"", gitlab, Some(refused)),
            (
                "tickets = \"github\"\nforge = \"gitlab\"",
                github,
                Some(refused),
            ),
            ("tickets = \"github\"\nforge = \"github\"", gitlab, None),
            ("tickets = \"github\"", github, None),
            ("", gitlab, None),
            ("forge = \"gitlab\"", github, None),
            ("tickets = \"local\"", gitlab, None),
        ] {
            let read = StudioConfig::parse_on(&format!("[studio]\n{studio}\n"), origin);
            let told = read.err().map(|e| e.to_string());
            let fits = match (&told, why) {
                (Some(told), Some(why)) => told.contains(why),
                (told, why) => told.is_none() && why.is_none(),
            };
            assert!(fits, "{studio}: {told:?}");
        }
    }

    #[test]
    fn a_forge_is_left_open_unless_set_and_an_unknown_one_is_an_error() {
        let forge = |studio: &str| {
            StudioConfig::parse_toml(&format!("[studio]\n{studio}\n")).map(|cfg| cfg.forge)
        };
        assert_eq!(forge("").unwrap(), None);
        assert_eq!(forge("forge = \"github\"").unwrap(), Some(Forge::Github));
        assert_eq!(forge("forge = \"gitlab\"").unwrap(), Some(Forge::Gitlab));
        for (studio, why) in [
            (
                "forge = \"gitea\"",
                "invalid studio.forge 'gitea' (expected \"github\" or \"gitlab\")",
            ),
            ("forge = \"\"", "invalid studio.forge ''"),
            ("forge = true", "expected 'forge' to be a string"),
        ] {
            let e = forge(studio).unwrap_err().to_string();
            assert!(e.contains(why), "{studio}: {e}");
        }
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

    /// The stage `x` with this `body`, or why it can't be read.
    fn stage_with(body: &str) -> Result<PipelineStageConfig, String> {
        StudioConfig::parse_toml(&format!("[[pipeline]]\nname = \"x\"\n{body}\n"))
            .map(|mut cfg| cfg.pipeline.remove(0))
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_stages_reviewers_can_mix_fixed_ones_and_slots() {
        let mixed = stage_with(
            r#"reviewers = ["@ren", { role = "dev" }, "Kai", { role = " @/security ", prompt = " Check paths. " }]"#,
        )
        .unwrap();
        assert_eq!(mixed.reviewers, ["ren", "Kai"]);
        let slot = |role: &str, prompt: Option<&str>| ReviewSlot {
            role: role.into(),
            prompt: prompt.map(String::from),
        };
        assert_eq!(
            mixed.review_slots,
            [slot("dev", None), slot("security", Some("Check paths."))]
        );

        // Slots alone make a reviewed stage too.
        let slots = "reviewers = [{ role = \"qa\" }]\nmax_fix_rounds = 1\nnit_round = true";
        let slots = stage_with(slots).unwrap();
        assert!(slots.reviewed() && slots.nit_round);
        assert_eq!(slots.max_fix_rounds, 1);
    }

    #[test]
    fn a_why_is_off_by_default_and_only_for_a_stage_that_ships() {
        let why = |body: &str| stage_with(body).map(|stage| stage.why);
        let ships = "per_ticket = true\nship = true\n";
        assert_eq!(why(ships), Ok(false));
        assert_eq!(why(&format!("{ships}why = true")), Ok(true));
        assert_eq!(why("why = false"), Ok(false), "it asks for nothing");
        for body in ["why = true", "per_ticket = true\nwhy = true"] {
            let refused = why(body).unwrap_err();
            let named = "pipeline[0].why needs ship = true: stage 'x' opens no pull request";
            assert!(refused.contains(named), "{refused}");
        }
        let typed = why(&format!("{ships}why = \"yes\"")).unwrap_err();
        assert!(typed.contains("'why' to be a boolean"), "{typed}");
    }

    #[test]
    fn a_mistake_about_shipping_is_told_in_the_words_of_the_forge() {
        let pool = "per_ticket = true\nmax_parallel = 2\nship = true\n[worktrees]";
        for (stage, on_gitlab) in [
            ("ship = true", "it opens a merge request per ticket"),
            (
                "why = true",
                "stage 'x' opens no merge request to show it in",
            ),
            (pool, "before any merge request opens"),
        ] {
            let told = |studio: &str, origin: fn() -> Forge| {
                let toml = format!(
                    "[studio]\n{studio}\n[[agents]]\nid = \"dev\"\n\
                     [[pipeline]]\nname = \"x\"\nrole = \"dev\"\n{stage}"
                );
                let refused = StudioConfig::parse_on(&toml, origin);
                refused.unwrap_err().to_string()
            };
            let (github, gitlab) = ("forge = \"github\"", "forge = \"gitlab\"");
            for on in [told("", || Forge::Gitlab), told(gitlab, || Forge::Github)] {
                assert!(on.contains(on_gitlab), "{on}");
                assert!(!on.contains("pull request"), "{on}");
            }
            let on_github = on_gitlab.replace("merge request", "pull request");
            for on in [told("", || Forge::Github), told(github, || Forge::Gitlab)] {
                assert!(on.contains(&on_github), "{on}");
            }
        }
    }

    #[test]
    fn a_mistake_in_a_review_slot_is_an_error() {
        let list = "pipeline[0].reviewers must be a list of agents, or of roles";
        for (reviewers, why) in [
            (
                r#"["ren", {}]"#,
                "missing required field 'pipeline[0].reviewers[1].role'",
            ),
            (
                r#"[{ role = " " }]"#,
                "'pipeline[0].reviewers[0].role' cannot be empty",
            ),
            (
                r#"[{ role = "/" }]"#,
                "'pipeline[0].reviewers[0].role' cannot be empty",
            ),
            (r#"[{ role = 1 }]"#, "'role' to be a string"),
            (
                r#"[{ role = "qa", prompt = " \n" }]"#,
                "pipeline[0].reviewers[0].prompt is empty; give a value or leave it out",
            ),
            (
                r#"[{ role = "qa", prompt = 1 }]"#,
                "'prompt' to be a string",
            ),
            (
                r#"[{ role = "qa", skill = "tdd" }]"#,
                "unknown key 'pipeline[0].reviewers[0].skill' (expected role or prompt)",
            ),
            (r#"["ren", 1]"#, list),
            (r#"{ role = "qa" }"#, list),
        ] {
            let said = stage_with(&format!("reviewers = {reviewers}")).unwrap_err();
            assert!(said.contains(why), "{reviewers}: {said}");
        }
    }

    #[test]
    fn a_slots_role_needs_a_name_after_its_spaces_ats_and_slashes() {
        let slot = |role: &str| stage_with(&format!("reviewers = [{{ role = \"{role}\" }}]"));
        for blank in ["@", "/", "@ /", "/ @", " / / ", "@/ @ /"] {
            let said = slot(blank).unwrap_err();
            let why = "'pipeline[0].reviewers[0].role' cannot be empty";
            assert!(said.contains(why), "{blank:?}: {said}");
        }
        for named in ["@ security", " / @security "] {
            let stage = slot(named).unwrap();
            assert_eq!(stage.review_slots[0].role, "security", "{named:?}");
        }
    }

    #[test]
    fn a_nit_round_is_off_by_default_and_only_for_a_stage_with_reviewers() {
        let stage = |body: &str| {
            StudioConfig::parse_toml(&format!("[[pipeline]]\nname = \"x\"\n{body}\n"))
                .map(|cfg| cfg.pipeline[0].nit_round)
                .map_err(|e| e.to_string())
        };
        assert_eq!(stage("reviewers = [\"kai\"]"), Ok(false));
        assert_eq!(stage("reviewers = [\"kai\"]\nnit_round = true"), Ok(true));
        assert_eq!(
            stage("nit_round = true"),
            Err("pipeline[0].nit_round is for a stage with reviewers; add reviewers or leave it out"
                .into())
        );
        let typed = stage("reviewers = [\"kai\"]\nnit_round = \"yes\"").unwrap_err();
        assert!(typed.contains("'nit_round' to be a boolean"), "{typed}");
    }

    #[test]
    fn an_agent_can_have_extra_roles() {
        let roles = |keys: &str| {
            let toml = format!("[[agents]]\nid = \"mina\"\n\n[[agents]]\nid = \"kai\"\n{keys}");
            StudioConfig::parse_toml(&toml).map(|cfg| cfg.agents[1].roles.clone())
        };
        let err = |keys: &str| roles(keys).unwrap_err().to_string();

        assert!(roles("role = \"dev\"").unwrap().is_empty());
        assert!(roles("roles = []").unwrap().is_empty());
        assert_eq!(
            roles("role = \"dev\"\nroles = [\"security\", \" @ qa \", \"/review\"]").unwrap(),
            ["security", "qa", "/review"],
            "written as in a command, but `/` is part of a role"
        );

        for blank in ["", "  ", "/", "@"] {
            let said = err(&format!("roles = [\"qa\", \"{blank}\"]"));
            assert!(said.contains("agents[1].roles has an empty role"), "{said}");
        }
        for (keys, twice) in [
            ("roles = [\"qa\", \"qa\"]", "qa"),
            ("roles = [\"qa\", \"/QA\"]", "/QA"),
            ("role = \"/tdd\"\nroles = [\"tdd\"]", "tdd"),
            // The order of the keys makes no difference.
            ("roles = [\"Dev\"]\nrole = \"dev\"", "Dev"),
            // An agent without a `role` has the role `/work`.
            ("roles = [\"work\"]", "work"),
        ] {
            let said = err(keys);
            let problem = format!("agents[1].roles gives '{twice}' twice");
            assert!(said.contains(&problem), "{keys}: {said}");
        }
        for wrong in ["\"qa\"", "[1]"] {
            let said = err(&format!("roles = {wrong}"));
            assert!(said.contains("agents[1].roles must be a list"), "{said}");
        }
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
        assert_eq!(pool.role, None);
        assert_eq!(pool.pool, ["mina", "kai"]);
        assert_eq!((pool.ticket_limit(3), pool.parallel()), (3, true));
        assert_eq!(one.max_parallel, Some(1));
        assert_eq!((one.ticket_limit(3), one.parallel()), (1, true));
        assert_eq!(plain.role.as_deref(), Some("mina"));
        assert!(!plain.parallel(), "a stage without either works as before");
        assert_eq!(StudioConfig::default().max_parallel_runs, None);
        assert!(default_run_cap() >= 1);

        let err = |rest: &str| parse(rest).unwrap_err().to_string();
        let stage = |extra: &str| format!("[worktrees]\n[[pipeline]]\nname = \"tdd\"\n{extra}\n");
        assert!(
            err(&stage("role = [\"mina\", \"kai\"]"))
                .contains("pipeline[0].role is a list: a pool needs per_ticket = true")
        );
        assert!(err(&stage("role = []\nper_ticket = true")).contains("pipeline[0].role must be"));
        assert!(
            err(&stage("role = [\"mina\", 3]\nper_ticket = true"))
                .contains("pipeline[0].role must be")
        );
        assert!(
            err(&stage("role = [\"mina\", \"Mina\"]\nper_ticket = true"))
                .contains("pipeline[0].role lists Mina twice")
        );
        assert!(
            err(&stage("role = \"mina\"\nmax_parallel = 2"))
                .contains("pipeline[0].max_parallel is for a per_ticket stage")
        );
        assert!(
            err(&stage(
                "role = \"mina\"\nper_ticket = true\nmax_parallel = 0"
            ))
            .contains("pipeline[0].max_parallel must be a number of tickets (1 or more)")
        );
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
        assert!(
            StudioConfig::parse_toml(
                "[worktrees.env]\nJ = '{{\"a\":1}}'\nH = '${{HOME}}/{ticket}'\n"
            )
            .is_ok()
        );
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

    /// `[pricing]` as `(model, [input, cached_input, output])`.
    fn prices(toml: &str) -> Vec<(String, [f64; 3])> {
        StudioConfig::parse_toml(toml)
            .unwrap()
            .pricing
            .into_iter()
            .map(|(model, p)| (model, [p.input.0, p.cached_input.0, p.output.0]))
            .collect()
    }

    #[test]
    fn pricing_loads_a_price_per_model() {
        assert_eq!(prices(""), []);
        assert_eq!(prices("[pricing]\n"), []);

        // No agent here uses either model, and a provider prefix makes a different one.
        let two = "[pricing.\"gpt-5.1-codex\"]\ninput = 1.25\ncached_input = 0.125\noutput = 10.0\n\
                   [pricing.\"openai/gpt-5.1-codex\"]\ninput = 2\ncached_input = 0\noutput = 8\n";
        assert_eq!(
            prices(two),
            [
                ("gpt-5.1-codex".to_string(), [1.25, 0.125, 10.0]),
                ("openai/gpt-5.1-codex".to_string(), [2.0, 0.0, 8.0]),
            ]
        );

        // Without `cached_input`, cached tokens cost as much as the rest of the input.
        let inline = "[pricing]\no3 = { input = 2.5, output = 10 }\n";
        assert_eq!(prices(inline), [("o3".to_string(), [2.5, 2.5, 10.0])]);
    }

    #[test]
    fn a_bad_price_names_the_model_and_the_key() {
        let entry = |body: &str| format!("[pricing.\"gpt-5.1-codex\"]\n{body}\n");
        let error = |toml: &str| StudioConfig::parse_toml(toml).unwrap_err().to_string();

        for key in ["input", "cached_input", "output"] {
            for bad in ["-1", "-0.5", "inf", "-inf", "nan", "\"1.25\"", "true"] {
                let others = ["input", "output"].into_iter().filter(|k| *k != key);
                let others: String = others.map(|k| format!("{k} = 1\n")).collect();
                let e = error(&entry(&format!("{others}{key} = {bad}")));
                let name = format!("'pricing.\"gpt-5.1-codex\".{key}'");
                assert!(e.contains(&name), "{key} = {bad}: {e}");
            }
        }
        for (body, key) in [
            ("output = 1", "input"),
            ("input = 1", "output"),
            ("input = 1\noutput = 1\nouput = 1", "ouput"),
            // Named as the typo it is, not as the `output` it leaves missing.
            ("input = 1\nouput = 1", "ouput"),
        ] {
            let e = error(&entry(body));
            let name = format!("'pricing.\"gpt-5.1-codex\".{key}'");
            assert!(e.contains(&name), "{body}: {e}");
        }

        let e = error("[pricing]\n\"gpt-5.1-codex\" = 1.25\n");
        assert!(e.contains("pricing.\"gpt-5.1-codex\" to be a table"), "{e}");
        assert!(error("pricing = 1.25\n").contains("[pricing] table"));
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
        // a block goes back to Mina. A slot, as only a slot can say what later rounds skip.
        assert_eq!(cfg.pipeline[2].review_slots[0].role, "qa");
        let is_qa = |a: &&AgentConfig| role_key(&a.role) == "qa";
        let qa_agents: Vec<_> = cfg.agents.iter().filter(is_qa).map(|a| &a.id).collect();
        assert_eq!(qa_agents, ["ren"]);
        assert_eq!(cfg.pipeline[2].max_fix_rounds, 2);
        assert!(cfg.pipeline[2].nit_round, "his nits go back to her once");
        assert!(cfg.pipeline[2].why, "git log says why");
        assert_eq!(cfg.agents[2].harness, Some(Harness::Antigravity));
        // Ren checks the work; without a prompt the QA stage would redo it.
        let qa = &cfg.pipeline[3];
        assert!(qa.gate, "you read the QA report before merging");
        assert_eq!(qa.role.as_deref(), Some("ren"));
        assert!(
            qa.prompt
                .as_deref()
                .is_some_and(|p| p.contains("Don't change the code"))
        );
    }

    fn example_toml_paths() -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = fs::read_dir("examples")
            .expect("examples/ directory should exist")
            .map(|entry| entry.expect("readable entry in examples/").path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("toml"))
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn example_configs_parse_cleanly() {
        let paths = example_toml_paths();
        assert!(
            !paths.is_empty(),
            "examples/ should contain at least one .toml config"
        );
        for path in &paths {
            let cfg = StudioConfig::load_file(path)
                .unwrap_or_else(|err| panic!("{} failed to parse: {err}", path.display()));
            assert!(
                !cfg.agents.is_empty(),
                "{} must define at least one agent",
                path.display()
            );
            let is_local = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("local-"));
            for stage in &cfg.pipeline {
                assert!(
                    !is_local || (!stage.per_ticket && !stage.ship),
                    "{}: local example stage '{}' must not require GitHub (per_ticket/ship)",
                    path.display(),
                    stage.name
                );
            }
            // What `/pipeline` checks before it starts. A watch-only example has no stages.
            if !cfg.pipeline.is_empty() {
                let ready = crate::app::App::from_config(&cfg).check_stages(0);
                assert_eq!(ready, Ok(()), "{} can't start", path.display());
            }
        }
        let watch_only = StudioConfig::load_file(Path::new("examples/local-watch-only.toml"))
            .expect("local-watch-only.toml parses");
        assert!(
            watch_only.pipeline.is_empty(),
            "watch-only example keeps the PIPELINE panel hidden"
        );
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
        assert!(
            StudioConfig::parse_toml(dup)
                .unwrap_err()
                .to_string()
                .contains("duplicate agent id")
        );

        // Invalid station
        let bad_station = r#"
            [[agents]]
            id = "mina"
            station = "RoofTop"
        "#;
        assert!(
            StudioConfig::parse_toml(bad_station)
                .unwrap_err()
                .to_string()
                .contains("invalid station")
        );

        // Invalid hex color
        let bad_hex = r##"
            [[agents]]
            id = "mina"
            outfit = "#12345"
        "##;
        assert!(
            StudioConfig::parse_toml(bad_hex)
                .unwrap_err()
                .to_string()
                .contains("invalid hex color")
        );
    }
}
