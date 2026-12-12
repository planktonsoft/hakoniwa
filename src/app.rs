use crate::studio_renderer::IsometricAgent;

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
                PipelineStage { name: "/to-spec", status: StageStatus::Done },
                PipelineStage { name: "/tdd", status: StageStatus::Active },
                PipelineStage { name: "/review", status: StageStatus::Pending },
                PipelineStage { name: "/qa", status: StageStatus::Pending },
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
        }
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for agent in &mut self.agents {
            agent.tick_walk(4.5);
        }
    }

    pub fn send_agent_to(&mut self, agent_idx: usize, station: &str) {
        if let Some(agent) = self.agents.get_mut(agent_idx) {
            agent.is_alert = station == "ApprovalGate";
            agent.walk_to_station(station, agent_idx);
            self.logs.push(format!("[{}] Walking to {}", agent.name, station));
            if self.logs.len() > 8 {
                self.logs.remove(0);
            }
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
                self.logs.push(format!("> {cmd}"));
                if self.logs.len() > 8 {
                    self.logs.remove(0);
                }
            }
        }
    }

    pub fn approve(&mut self, accepted: bool) {
        if let Some(req) = self.approval.take() {
            let verb = if accepted { "APPROVED" } else { "REJECTED" };
            self.logs.push(format!("[{verb}] {}", req.summary));
            self.send_agent_to(1, if accepted { "ServerRack" } else { "DevDesk" });
        }
    }
}
