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
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
            u8::from_str_radix(&hex[range], 16).map_err(|e| {
                ConfigError::with_cause(format!("invalid hex color '{raw}'"), e)
            })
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
}

impl StageStatus {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" | "complete" | "completed" => Ok(Self::Done),
            "active" | "running" | "in_progress" | "in-progress" => Ok(Self::Active),
            "pending" | "todo" | "queued" => Ok(Self::Pending),
            _ => Err(ConfigError::new(format!(
                "invalid stage status '{raw}' (expected done, active, or pending)"
            ))),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PipelineStageConfig {
    pub name: String,
    pub status: StageStatus,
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
}

#[derive(Clone, Debug)]
pub struct StudioConfig {
    pub title: String,
    pub midnight_mode: bool,
    pub events_file: PathBuf,
    pub decisions_file: PathBuf,
    pub office_bg: PathBuf,
    pub agents: Vec<AgentConfig>,
    pub pipeline: Vec<PipelineStageConfig>,
}

impl Default for StudioConfig {
    fn default() -> Self {
        Self {
            title: "HAKONIWA".to_string(),
            midnight_mode: false,
            events_file: PathBuf::from(DEFAULT_EVENTS_PATH),
            decisions_file: PathBuf::from(DEFAULT_DECISIONS_PATH),
            office_bg: PathBuf::from("assets/office_bg.png"),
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
                },
            ],
            pipeline: vec![
                PipelineStageConfig {
                    name: "/to-spec".to_string(),
                    status: StageStatus::Done,
                },
                PipelineStageConfig {
                    name: "/tdd".to_string(),
                    status: StageStatus::Active,
                },
                PipelineStageConfig {
                    name: "/review".to_string(),
                    status: StageStatus::Pending,
                },
                PipelineStageConfig {
                    name: "/qa".to_string(),
                    status: StageStatus::Pending,
                },
            ],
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
        let doc = Document::parse(text)
            .map_err(|e| ConfigError::with_cause("TOML syntax error", e))?;
        let mut cfg = Self::default();

        if let Some(studio) = doc.get("studio").and_then(Item::as_table) {
            if let Some(title) = opt_str(studio, "title")? {
                if title.trim().is_empty() {
                    return Err(ConfigError::new("studio.title cannot be empty"));
                }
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
        }

        if let Some(agents_item) = doc.get("agents") {
            let arr = agents_item.as_array_of_tables().ok_or_else(|| {
                ConfigError::new("expected [[agents]] array of tables")
            })?;
            if arr.is_empty() {
                return Err(ConfigError::new("[[agents]] must contain at least one agent"));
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

        if let Some(pipe_item) = doc.get("pipeline") {
            let arr = pipe_item.as_array_of_tables().ok_or_else(|| {
                ConfigError::new("expected [[pipeline]] array of tables")
            })?;
            let mut stages = Vec::with_capacity(arr.len());
            for (idx, tbl) in arr.iter().enumerate() {
                let name = req_str(tbl, "name", &format!("pipeline[{idx}]"))?;
                let status = match opt_str(tbl, "status")? {
                    Some(s) => StageStatus::parse(&s)?,
                    None => StageStatus::Pending,
                };
                stages.push(PipelineStageConfig { name, status });
            }
            cfg.pipeline = stages;
        }

        Ok(cfg)
    }
}

fn parse_agent_table(idx: usize, tbl: &Table) -> Result<AgentConfig, ConfigError> {
    let scope = format!("agents[{idx}]");
    let id = req_str(tbl, "id", &scope)?;
    let name = opt_str(tbl, "name")?.unwrap_or_else(|| id.clone());
    let role = opt_str(tbl, "role")?.unwrap_or_else(|| "/work".to_string());
    let station = match opt_str(tbl, "station")? {
        Some(s) => Station::parse(&s)?,
        None => Station::DevDesk,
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

fn req_str(tbl: &Table, key: &str, scope: &str) -> Result<String, ConfigError> {
    let val = opt_str(tbl, key)?
        .ok_or_else(|| ConfigError::new(format!("missing required field '{scope}.{key}'")))?;
    if val.trim().is_empty() {
        return Err(ConfigError::new(format!("field '{scope}.{key}' cannot be empty")));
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
    fn repo_hakoniwa_toml_parses_cleanly() {
        let cfg = StudioConfig::load_file(Path::new("hakoniwa.toml")).unwrap();
        assert_eq!(cfg.title, "HAKONIWA");
        assert_eq!(cfg.agents.len(), 3);
        assert_eq!(cfg.agents[0].id, "sora");
        assert_eq!(cfg.agents[1].style, AgentStyle::Ponytail);
        assert_eq!(cfg.agents[2].station, Station::ServerRack);
        assert_eq!(cfg.pipeline.len(), 4);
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
