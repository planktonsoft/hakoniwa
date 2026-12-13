use crate::studio_renderer::{IsometricAgent, WALK_SPEED};

const MAX_LOGS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StageStatus {
    Done,
    Active,
    Pending,
}

pub struct PipelineStage {
    pub name: &'static str,
    pub status: StageStatus,
}

pub struct ApprovalRequest {
    pub summary: String,
    pub branch: String,
}

pub struct App {
    pub tick: usize,
    pub should_quit: bool,
    pub agents: Vec<IsometricAgent>,
    pub pipeline: Vec<PipelineStage>,
    pub approval: Option<ApprovalRequest>,
    pub logs: Vec<String>,
    pub input: String,
    pub midnight_mode: bool,
    /// Office zoom: the office takes the whole body and the panels hide.
    pub zoom: bool,
    /// Forced pixel detail: `None` = auto, `Some(1)` = native, `Some(2)` = HD.
    pub detail: Option<u32>,
}

impl App {
    pub fn new() -> Self {
        let mut sora = IsometricAgent::new("sora", "Sora", "/to-spec", "Whiteboard", 0);
        let mina = IsometricAgent::new("mina", "Mina", "/tdd", "DevDesk", 1);
        let ren = IsometricAgent::new("ren", "Ren", "/qa", "ServerRack", 2);
        sora.is_alert = true;

        Self {
            tick: 0,
            should_quit: false,
            agents: vec![sora, mina, ren],
            pipeline: vec![
                PipelineStage {
                    name: "/to-spec",
                    status: StageStatus::Done,
                },
                PipelineStage {
                    name: "/tdd",
                    status: StageStatus::Active,
                },
                PipelineStage {
                    name: "/review",
                    status: StageStatus::Pending,
                },
                PipelineStage {
                    name: "/qa",
                    status: StageStatus::Pending,
                },
            ],
            approval: Some(ApprovalRequest {
                summary: "Apply patch to src/webhook.rs (+4/-0)".to_string(),
                branch: ".worktrees/mina-impl".to_string(),
            }),
            logs: vec![
                "[Sora] Spec finalized at Whiteboard".to_string(),
                "[Mina] Writing failing test in .worktrees/mina-impl".to_string(),
                "[Ren] Watching CI runner at ServerRack".to_string(),
            ],
            input: String::new(),
            midnight_mode: false,
            zoom: false,
            detail: std::env::var("HAKONIWA_DETAIL")
                .ok()
                .and_then(|v| match v.as_str() {
                    "native" | "1" => Some(1),
                    "hd" | "2" => Some(2),
                    _ => None,
                }),
        }
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for agent in &mut self.agents {
            agent.tick_walk(WALK_SPEED);
        }
    }

    /// Cycles the pixel detail: auto -> native -> HD -> auto.
    pub fn cycle_detail(&mut self) {
        self.detail = match self.detail {
            None => Some(1),
            Some(1) => Some(2),
            _ => None,
        };
        let label = match self.detail {
            None => "auto",
            Some(1) => "native pixels",
            _ => "HD pixels",
        };
        self.log(format!("[Studio] Pixel detail: {label}"));
    }

    /// Appends to the activity log, keeping a bounded history.
    pub fn log(&mut self, line: String) {
        self.logs.push(line);
        if self.logs.len() > MAX_LOGS {
            self.logs.remove(0);
        }
    }

    pub fn send_agent_to(&mut self, agent_idx: usize, station: &str) {
        if let Some(agent) = self.agents.get_mut(agent_idx) {
            agent.is_alert = station == "ApprovalGate";
            agent.walk_to_station(station, agent_idx);
            let line = format!("[{}] Walking to {}", agent.name, station);
            self.log(line);
        }
    }

    pub fn submit_command(&mut self) {
        let cmd = self.input.trim().to_string();
        self.input.clear();
        if cmd.is_empty() {
            return;
        }

        match cmd.as_str() {
            "/to-spec" => self.send_agent_to(0, "Whiteboard"),
            "/tdd" => self.send_agent_to(1, "DevDesk"),
            "/qa" => self.send_agent_to(2, "ServerRack"),
            "/gate" => self.send_agent_to(1, "ApprovalGate"),
            "/coffee" => {
                self.send_agent_to(0, "Lounge");
                self.send_agent_to(1, "Lounge");
                self.send_agent_to(2, "Lounge");
            }
            "/quit" => self.should_quit = true,
            _ => {
                self.log(format!("> {cmd}"));
            }
        }
    }

    pub fn approve(&mut self, accepted: bool) {
        if let Some(req) = self.approval.take() {
            let verb = if accepted { "APPROVED" } else { "REJECTED" };
            self.log(format!("[{verb}] {}", req.summary));
            self.send_agent_to(1, if accepted { "ServerRack" } else { "DevDesk" });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene;

    #[test]
    fn agents_walk_to_their_station_and_settle() {
        let mut app = App::new();
        for (idx, station) in ["Lounge", "ApprovalGate", "DevDesk"].iter().enumerate() {
            app.send_agent_to(idx, station);
        }
        for _ in 0..1000 {
            app.on_tick();
        }
        for (idx, station) in ["Lounge", "ApprovalGate", "DevDesk"].iter().enumerate() {
            let a = &app.agents[idx];
            let ((i, j), facing) = scene::station_spot(station, idx);
            assert!(
                (a.pos.0 - i).abs() < 1e-3 && (a.pos.1 - j).abs() < 1e-3,
                "{} did not reach {station}",
                a.name
            );
            assert_eq!(a.facing, facing);
            assert!(a.waypoints.is_empty());
        }
    }
}
