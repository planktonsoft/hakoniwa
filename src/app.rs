//! Pure studio state machine driven by keyboard commands and external `StudioEvent`s.

use crate::{
    config::{StageStatus, Station, StudioConfig},
    events::{StudioEvent, WireDecision, WIRE_VERSION},
    studio_renderer::{IsometricAgent, WALK_SPEED},
};

pub struct PipelineStage {
    pub name: String,
    pub status: StageStatus,
}

pub struct ApprovalRequest {
    pub summary: String,
    pub branch: String,
    pub agent_idx: Option<usize>,
}

pub struct App {
    pub title: String,
    pub tick: usize,
    pub should_quit: bool,
    pub agents: Vec<IsometricAgent>,
    pub pipeline: Vec<PipelineStage>,
    pub approval: Option<ApprovalRequest>,
    pub logs: Vec<String>,
    pub input: String,
    pub midnight_mode: bool,
    pub hide_sidebar: bool,
}

impl App {
    pub fn from_config(cfg: &StudioConfig) -> Self {
        let agents: Vec<IsometricAgent> = cfg
            .agents
            .iter()
            .enumerate()
            .map(|(idx, a)| IsometricAgent::from_config(a, idx))
            .collect();

        let logs: Vec<String> = agents
            .iter()
            .map(|a| format!("[{}] Ready at {} ({})", a.name, a.station.as_str(), a.role))
            .collect();

        let pipeline = cfg
            .pipeline
            .iter()
            .map(|p| PipelineStage {
                name: p.name.clone(),
                status: p.status,
            })
            .collect();

        Self {
            title: cfg.title.clone(),
            tick: 0,
            should_quit: false,
            agents,
            pipeline,
            approval: None,
            logs,
            input: String::new(),
            midnight_mode: cfg.midnight_mode,
            hide_sidebar: false,
        }
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for agent in &mut self.agents {
            agent.tick_walk(WALK_SPEED);
        }
    }

    pub fn find_agent_index(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        self.agents.iter().position(|a| {
            a.id.eq_ignore_ascii_case(q) || a.name.eq_ignore_ascii_case(q)
        })
    }

    pub fn push_log(&mut self, msg: String) {
        self.logs.push(msg);
        while self.logs.len() > 8 {
            self.logs.remove(0);
        }
    }

    pub fn send_agent_to(&mut self, agent_idx: usize, station: Station) {
        if let Some(agent) = self.agents.get_mut(agent_idx) {
            agent.is_alert = station == Station::ApprovalGate;
            agent.walk_to_station(station, agent_idx);
            let line = format!("[{}] Walking to {}", agent.name, station.as_str());
            self.push_log(line);
        }
    }

    /// Toggles an agent between their configured `hotkey_station` and `home_station` on hotkey press.
    pub fn trigger_hotkey(&mut self, key: char) -> bool {
        let Some(idx) = self.agents.iter().position(|a| a.hotkey == Some(key)) else {
            return false;
        };
        let dest = if self.agents[idx].station == self.agents[idx].hotkey_station {
            self.agents[idx].home_station
        } else {
            self.agents[idx].hotkey_station
        };
        self.send_agent_to(idx, dest);
        true
    }

    /// Pure transition applying a validated external `StudioEvent`.
    /// Returns a `WireDecision` when the event resolves a pending approval request.
    pub fn apply_event(&mut self, ev: StudioEvent) -> Option<WireDecision> {
        let agent_idx = ev.agent.as_deref().and_then(|q| self.find_agent_index(q));

        if let Some(ref query) = ev.agent {
            if agent_idx.is_none() {
                self.push_log(format!("[warn] Unknown agent '{query}' in event"));
            }
        }

        if let (Some(idx), Some(role)) = (agent_idx, ev.role) {
            self.agents[idx].role = role;
        }

        if let Some((stage_name, status)) = ev.stage_update {
            if let Some(stage) = self
                .pipeline
                .iter_mut()
                .find(|s| s.name.eq_ignore_ascii_case(&stage_name))
            {
                stage.status = status;
            } else {
                self.pipeline.push(PipelineStage {
                    name: stage_name,
                    status,
                });
            }
        }

        if let Some((summary, branch)) = ev.approval {
            if let Some(idx) = agent_idx {
                if ev.station.is_none() {
                    self.agents[idx].is_alert = true;
                    self.agents[idx].walk_to_station(Station::ApprovalGate, idx);
                }
            }
            self.push_log(format!("[GATE] {summary} ({branch})"));
            self.approval = Some(ApprovalRequest {
                summary,
                branch,
                agent_idx,
            });
        }

        if let (Some(idx), Some(station)) = (agent_idx, ev.station) {
            self.agents[idx].is_alert =
                ev.alert.unwrap_or(station == Station::ApprovalGate);
            self.agents[idx].walk_to_station(station, idx);
            if ev.log.is_none() {
                let name = self.agents[idx].name.clone();
                self.push_log(format!("[{name}] -> {}", station.as_str()));
            }
        } else if let (Some(idx), Some(alert)) = (agent_idx, ev.alert) {
            self.agents[idx].is_alert = alert;
        }

        if let Some(msg) = ev.log {
            let formatted = match agent_idx {
                Some(idx) => format!("[{}] {msg}", self.agents[idx].name),
                None => msg,
            };
            self.push_log(formatted);
        }

        if let Some(accepted) = ev.resolve {
            return self.approve(accepted);
        }
        None
    }

    pub fn submit_command(&mut self) {
        let cmd = self.input.trim().to_string();
        self.input.clear();
        if cmd.is_empty() {
            return;
        }

        // Check agent-specific configured slash command (e.g. /to-spec, /tdd, /qa, ...)
        if let Some(idx) = self
            .agents
            .iter()
            .position(|a| a.command.as_deref() == Some(cmd.as_str()))
        {
            let home = self.agents[idx].home_station;
            self.send_agent_to(idx, home);
            return;
        }

        // Built-in commands: /move <agent> <station>, /gate [agent], /coffee, /quit
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        match parts.as_slice() {
            ["/move", agent_q, station_q] => match (self.find_agent_index(agent_q), Station::parse(station_q)) {
                (Some(idx), Ok(st)) => self.send_agent_to(idx, st),
                (None, _) => self.push_log(format!("[warn] Unknown agent '{agent_q}'")),
                (_, Err(e)) => self.push_log(format!("[warn] {e}")),
            },
            ["/gate"] => {
                let idx = if self.agents.len() > 1 { 1 } else { 0 };
                self.send_agent_to(idx, Station::ApprovalGate);
            }
            ["/gate", agent_q] => match self.find_agent_index(agent_q) {
                Some(idx) => self.send_agent_to(idx, Station::ApprovalGate),
                None => self.push_log(format!("[warn] Unknown agent '{agent_q}'")),
            },
            ["/coffee"] => {
                for idx in 0..self.agents.len() {
                    self.send_agent_to(idx, Station::Lounge);
                }
            }
            ["/quit"] => self.should_quit = true,
            _ => self.push_log(format!("> {cmd}")),
        }
    }

    pub fn approve(&mut self, accepted: bool) -> Option<WireDecision> {
        let req = self.approval.take()?;
        let verb = if accepted { "APPROVED" } else { "REJECTED" };
        self.push_log(format!("[{verb}] {}", req.summary));

        let idx = req
            .agent_idx
            .unwrap_or_else(|| if self.agents.len() > 1 { 1 } else { 0 });
        if idx < self.agents.len() {
            let next_station = if accepted {
                Station::ServerRack
            } else {
                self.agents[idx].home_station
            };
            self.agents[idx].is_alert = false;
            self.send_agent_to(idx, next_station);
        }

        Some(WireDecision {
            v: WIRE_VERSION,
            accepted,
            summary: req.summary,
            branch: req.branch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::parse_jsonl_line;

    #[test]
    fn folding_event_sequence_drives_agent_lifecycle_and_gate() {
        let cfg = StudioConfig::default();
        let mut app = App::from_config(&cfg);

        // 1. Agent moves to DevDesk & activates /tdd stage
        let ev1 = parse_jsonl_line(
            r#"{"agent":"Mina","station":"DevDesk","stage":"/tdd","status":"active","log":"Writing red test"}"#,
        )
        .unwrap()
        .unwrap();
        assert!(app.apply_event(ev1).is_none());
        assert_eq!(app.agents[1].station, Station::DevDesk);
        assert!(app.logs.last().unwrap().contains("[Mina] Writing red test"));

        // 2. Agent requests human sign-off -> automatically walks to ApprovalGate with alert
        let ev2 = parse_jsonl_line(
            r#"{"agent":"mina","approval":"Apply patch (+12/-3)","branch":"feat/auth"}"#,
        )
        .unwrap()
        .unwrap();
        assert!(app.apply_event(ev2).is_none());
        assert_eq!(app.agents[1].station, Station::ApprovalGate);
        assert!(app.agents[1].is_alert);
        assert!(app.approval.is_some());

        // 3. Approval decision clears alert, emits WireDecision, and sends agent to ServerRack
        let decision = app.approve(true).unwrap();
        assert!(decision.accepted);
        assert_eq!(decision.branch, "feat/auth");
        assert!(app.approval.is_none());
        assert!(!app.agents[1].is_alert);
        assert_eq!(app.agents[1].station, Station::ServerRack);
    }
}
