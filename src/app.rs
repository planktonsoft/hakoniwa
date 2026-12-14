//! Pure studio state machine driven by keyboard commands and external `StudioEvent`s.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::{
    config::{AgentConfig, StageStatus, Station, StudioConfig},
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
    /// Set by `hakoniwa gate` / `hakoniwa hook --gate`, which wait for the decision.
    pub request_id: Option<String>,
    /// The run Hakoniwa started that asked, if any.
    pub run_id: Option<String>,
}

/// Work for the agent dispatcher, produced by commands such as `/run @dev <prompt>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunAction {
    /// Start `prompt` on the agent; `resume` continues its last session.
    Run {
        agent: String,
        prompt: String,
        resume: bool,
    },
    /// Stop the agent's run and drop its queued prompts.
    Cancel { agent: String },
}

pub struct App {
    pub title: String,
    pub tick: usize,
    pub should_quit: bool,
    pub agents: Vec<IsometricAgent>,
    pub pipeline: Vec<PipelineStage>,
    /// Approval requests waiting for Y/N, oldest first. Y/N answers the front one.
    approvals: VecDeque<ApprovalRequest>,
    pub logs: Vec<String>,
    pub input: String,
    pub midnight_mode: bool,
    pub hide_sidebar: bool,
    auto_spawn_agents: bool,
    /// `None` when `idle_lounge_secs = 0`.
    idle_timeout: Option<Duration>,
    /// The time of the latest tick.
    clock: Instant,
    /// When each agent (same order as `agents`) last had an event or command.
    last_active: Vec<Instant>,
    /// Runs asked for since the last [`App::take_run_actions`].
    run_actions: Vec<RunAction>,
    /// Per agent (same order as `agents`): whether it is running, and how many prompts wait.
    pub run_status: Vec<(bool, usize)>,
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

        let clock = Instant::now();
        let last_active = vec![clock; agents.len()];
        Self {
            title: cfg.title.clone(),
            tick: 0,
            should_quit: false,
            agents,
            pipeline,
            approvals: VecDeque::new(),
            logs,
            input: String::new(),
            midnight_mode: cfg.midnight_mode,
            hide_sidebar: false,
            auto_spawn_agents: cfg.auto_spawn_agents,
            idle_timeout: (cfg.idle_lounge_secs > 0)
                .then(|| Duration::from_secs(cfg.idle_lounge_secs)),
            clock,
            last_active,
            run_actions: Vec::new(),
            run_status: Vec::new(),
        }
    }

    pub fn on_tick(&mut self) {
        self.on_tick_at(Instant::now());
    }

    /// Advances one frame at time `now`: moves walking agents and sends agents that have
    /// been quiet for `idle_lounge_secs` to the Lounge.
    pub fn on_tick_at(&mut self, now: Instant) {
        self.clock = now;
        self.tick = self.tick.wrapping_add(1);
        for agent in &mut self.agents {
            agent.tick_walk(WALK_SPEED);
        }
        let Some(timeout) = self.idle_timeout else {
            return;
        };
        for idx in 0..self.agents.len() {
            let agent = &self.agents[idx];
            let quiet = now.saturating_duration_since(self.last_active[idx]) >= timeout;
            if quiet && !agent.is_alert && agent.station != Station::Lounge {
                let name = agent.name.clone();
                self.agents[idx].walk_to_station(Station::Lounge, idx);
                self.push_log(format!("[{name}] Idle, resting in the Lounge"));
            }
        }
    }

    /// Records activity for an agent so the idle timer starts again.
    fn touch(&mut self, idx: usize) {
        if let Some(t) = self.last_active.get_mut(idx) {
            *t = self.clock;
        }
    }

    /// Adds a character for an id that isn't in the roster, and returns its index.
    fn spawn_agent(&mut self, id: &str) -> usize {
        let idx = self.agents.len();
        let agent = IsometricAgent::from_config(&AgentConfig::spawned(id), idx);
        self.push_log(format!("[{}] joined the office", agent.name));
        self.agents.push(agent);
        self.last_active.push(self.clock);
        idx
    }

    pub fn find_agent_index(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        self.agents
            .iter()
            .position(|a| a.id.eq_ignore_ascii_case(q) || a.name.eq_ignore_ascii_case(q))
    }

    /// Finds the agent a command names: `@id`, `id`, a display name, or a role such as
    /// `@qa`. An id or name wins over a role. A role shared by several agents is an error,
    /// so a command never picks one of them by guesswork.
    pub fn resolve_agent(&self, query: &str) -> Result<usize, String> {
        let q = query.trim().trim_start_matches('@');
        if let Some(idx) = self.find_agent_index(q) {
            return Ok(idx);
        }
        let by_role: Vec<usize> = (0..self.agents.len())
            .filter(|&i| self.agents[i].role.eq_ignore_ascii_case(q))
            .collect();
        match by_role[..] {
            [idx] => Ok(idx),
            [] => Err(format!("[warn] Unknown agent '{query}'")),
            _ => {
                let names: Vec<&str> = by_role
                    .iter()
                    .map(|&i| self.agents[i].name.as_str())
                    .collect();
                Err(format!(
                    "[warn] '{query}' matches {}; name one of them",
                    names.join(", ")
                ))
            }
        }
    }

    pub fn push_log(&mut self, msg: String) {
        self.logs.push(msg);
        while self.logs.len() > 8 {
            self.logs.remove(0);
        }
    }

    pub fn send_agent_to(&mut self, agent_idx: usize, station: Station) {
        self.touch(agent_idx);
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
        let mut agent_idx = ev.agent.as_deref().and_then(|q| self.find_agent_index(q));

        if let Some(ref query) = ev.agent {
            if agent_idx.is_none() {
                if self.auto_spawn_agents && !query.trim().is_empty() {
                    agent_idx = Some(self.spawn_agent(query.trim()));
                } else {
                    self.push_log(format!("[warn] Unknown agent '{query}' in event"));
                }
            }
        }

        if let Some(idx) = agent_idx {
            self.touch(idx);
            // Back to work: an agent resting in the Lounge returns to its own station
            // when an event arrives that doesn't say where to go.
            let agent = &self.agents[idx];
            if agent.station == Station::Lounge
                && agent.home_station != Station::Lounge
                && ev.station.is_none()
                && ev.approval.is_none()
            {
                let home = agent.home_station;
                self.agents[idx].walk_to_station(home, idx);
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

        if ev.withdraw {
            if let Some(id) = ev.request_id.as_deref() {
                self.withdraw_approval(id);
            }
        }

        let already_queued = ev.request_id.as_deref().is_some_and(|id| {
            self.approvals
                .iter()
                .any(|r| r.request_id.as_deref() == Some(id))
        });
        if let (Some((summary, branch)), false) = (ev.approval, already_queued) {
            if let Some(idx) = agent_idx {
                if ev.station.is_none() {
                    self.agents[idx].is_alert = true;
                    self.agents[idx].walk_to_station(Station::ApprovalGate, idx);
                }
            }
            self.push_log(format!("[GATE] {summary} ({branch})"));
            self.approvals.push_back(ApprovalRequest {
                summary,
                branch,
                agent_idx,
                request_id: ev.request_id.clone(),
                run_id: ev.run_id.clone(),
            });
        }

        if let (Some(idx), Some(station)) = (agent_idx, ev.station) {
            self.agents[idx].is_alert = ev.alert.unwrap_or(station == Station::ApprovalGate);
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

        let parts: Vec<&str> = cmd.split_whitespace().collect();

        // An agent's own command (`/tdd #2`, `/tdd #2 @qa`): an agent with a harness gets it
        // as a prompt; one without walks to its station.
        if let Some(owner) = self
            .agents
            .iter()
            .position(|a| a.command.as_deref() == Some(parts[0]))
        {
            let mention = parts[1..].iter().find(|w| w.starts_with('@'));
            let target = match mention {
                Some(q) => match self.resolve_agent(q) {
                    Ok(idx) => idx,
                    Err(msg) => return self.push_log(msg),
                },
                None => owner,
            };
            if self.agents[target].harness.is_some() {
                let prompt: Vec<&str> = parts
                    .iter()
                    .copied()
                    .filter(|w| Some(w) != mention)
                    .collect();
                self.request_run(target, prompt.join(" "), false);
            } else {
                let home = self.agents[target].home_station;
                self.send_agent_to(target, home);
            }
            return;
        }

        // Built-in commands: /run, /resume, /cancel, /move, /gate, /coffee, /quit
        match parts.as_slice() {
            [verb @ ("/run" | "/resume"), rest @ ..] => {
                let resume = *verb == "/resume";
                match rest {
                    [agent_q, prompt @ ..] if !prompt.is_empty() => {
                        match self.resolve_agent(agent_q) {
                            Ok(idx) => self.request_run(idx, prompt.join(" "), resume),
                            Err(msg) => self.push_log(msg),
                        }
                    }
                    _ => self.push_log(format!("[warn] usage: {verb} @agent <prompt>")),
                }
            }
            ["/cancel", agent_q] => match self.resolve_agent(agent_q) {
                Ok(idx) => {
                    let agent = self.agents[idx].id.clone();
                    self.run_actions.push(RunAction::Cancel { agent });
                }
                Err(msg) => self.push_log(msg),
            },
            ["/move", agent_q, station_q] => {
                match (self.resolve_agent(agent_q), Station::parse(station_q)) {
                    (Ok(idx), Ok(st)) => self.send_agent_to(idx, st),
                    (Err(msg), _) => self.push_log(msg),
                    (_, Err(e)) => self.push_log(format!("[warn] {e}")),
                }
            }
            ["/gate"] => {
                let idx = if self.agents.len() > 1 { 1 } else { 0 };
                self.send_agent_to(idx, Station::ApprovalGate);
            }
            ["/gate", agent_q] => match self.resolve_agent(agent_q) {
                Ok(idx) => self.send_agent_to(idx, Station::ApprovalGate),
                Err(msg) => self.push_log(msg),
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

    fn request_run(&mut self, idx: usize, prompt: String, resume: bool) {
        self.touch(idx);
        let agent = self.agents[idx].id.clone();
        self.run_actions.push(RunAction::Run {
            agent,
            prompt,
            resume,
        });
    }

    /// Hands the runs asked for so far to the dispatcher.
    pub fn take_run_actions(&mut self) -> Vec<RunAction> {
        std::mem::take(&mut self.run_actions)
    }

    /// Logs what happened to a run.
    pub fn apply_run_update(&mut self, update: &crate::dispatch::RunUpdate) {
        use crate::dispatch::{RunRecord, RunUpdate};
        let agent = match update {
            RunUpdate::Queued { agent, .. }
            | RunUpdate::Started { agent, .. }
            | RunUpdate::Failed { agent, .. } => agent,
            RunUpdate::Finished(rec) => &rec.agent,
        };
        let idx = self.find_agent_index(agent);
        let name = idx.map_or(agent.as_str(), |i| self.agents[i].name.as_str());
        let line = match update {
            RunUpdate::Queued { waiting, .. } => format!("[{name}] queued ({waiting} waiting)"),
            RunUpdate::Started {
                prompt, resumed, ..
            } => {
                let again = if resumed.is_some() { " (resumed)" } else { "" };
                format!("[{name}] ▶ {}{again}", first_line(prompt))
            }
            RunUpdate::Failed { error, .. } => format!("[{name}] ✗ {}", first_line(error)),
            RunUpdate::Finished(rec) if rec.cancelled => format!("[{name}] ■ cancelled"),
            RunUpdate::Finished(rec) if rec.ok => format!(
                "[{name}] ✓ {}",
                rec.result.as_deref().map_or("done", first_line)
            ),
            RunUpdate::Finished(rec) => {
                let code = rec
                    .exit_code
                    .map_or(String::new(), |c| format!(" (exit {c})"));
                let why = rec.error.as_deref().or(rec.result.as_deref());
                match why {
                    Some(w) => format!("[{name}] ✗ failed{code}: {}", first_line(w)),
                    None => format!("[{name}] ✗ failed{code}"),
                }
            }
        };
        if let Some(i) = idx {
            self.touch(i);
        }
        self.push_log(line);

        // A run that ended can't be waiting for Y/N any more. Its hook was stopped along
        // with it (on /cancel or quit) before it could withdraw, so drop what it left.
        if let RunUpdate::Finished(RunRecord {
            run_id: Some(run), ..
        }) = update
        {
            let left: Vec<String> = self
                .approvals
                .iter()
                .filter(|r| r.run_id.as_deref() == Some(run.as_str()))
                .filter_map(|r| r.request_id.clone())
                .collect();
            for id in left {
                self.withdraw_approval(&id);
            }
        }
    }

    /// The request Y/N answers now.
    pub fn current_approval(&self) -> Option<&ApprovalRequest> {
        self.approvals.front()
    }

    /// How many requests are waiting, the current one included.
    pub fn approval_count(&self) -> usize {
        self.approvals.len()
    }

    /// Whether another queued request still needs this agent at the gate.
    fn waiting_at_gate(&self, idx: usize) -> bool {
        self.approvals.iter().any(|r| r.agent_idx == Some(idx))
    }

    /// Drops a request whose requester stopped waiting (it timed out, or the agent asked
    /// in its own terminal instead).
    fn withdraw_approval(&mut self, request_id: &str) {
        let Some(pos) = self
            .approvals
            .iter()
            .position(|r| r.request_id.as_deref() == Some(request_id))
        else {
            return;
        };
        let req = self.approvals.remove(pos).expect("position is in range");
        self.push_log(format!("[GATE] withdrawn: {}", req.summary));
        if let Some(idx) = req.agent_idx.filter(|&i| !self.waiting_at_gate(i)) {
            if idx < self.agents.len() {
                self.agents[idx].is_alert = false;
                let home = self.agents[idx].home_station;
                self.agents[idx].walk_to_station(home, idx);
            }
        }
    }

    pub fn approve(&mut self, accepted: bool) -> Option<WireDecision> {
        let req = self.approvals.pop_front()?;
        let verb = if accepted { "APPROVED" } else { "REJECTED" };
        self.push_log(format!("[{verb}] {}", req.summary));

        let idx = req
            .agent_idx
            .unwrap_or(if self.agents.len() > 1 { 1 } else { 0 });
        if idx < self.agents.len() && !self.waiting_at_gate(idx) {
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
            request_id: req.request_id,
        })
    }
}

/// The first line of `text`, cut to fit one activity-log line.
fn first_line(text: &str) -> &str {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    match line.char_indices().nth(72) {
        Some((cut, _)) => &line[..cut],
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;
    use crate::events::parse_jsonl_line;
    use crate::studio_renderer::AnimState;
    use std::time::{Duration, Instant};

    fn event(json: &str) -> StudioEvent {
        parse_jsonl_line(json).unwrap().unwrap()
    }

    /// Ticks long enough for any walk to finish, all at the moment `at`.
    fn settle(app: &mut App, at: Instant) {
        for _ in 0..600 {
            app.on_tick_at(at);
        }
    }

    fn secs(t0: Instant, s: u64) -> Instant {
        t0 + Duration::from_secs(s)
    }

    fn team() -> App {
        let cfg = StudioConfig::parse_toml(
            r#"
[[agents]]
id = "dev-claude"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "qa-gemini"
name = "Ren"
role = "qa"
harness = "gemini"

[[agents]]
id = "sec-claude"
name = "Kai"
role = "reviewer"

[[agents]]
id = "review-gemini"
name = "Aki"
role = "reviewer"
"#,
        )
        .unwrap();
        App::from_config(&cfg)
    }

    fn command(app: &mut App, text: &str) {
        app.input = text.to_string();
        app.submit_command();
    }

    fn run(agent: &str, prompt: &str, resume: bool) -> RunAction {
        RunAction::Run {
            agent: agent.into(),
            prompt: prompt.into(),
            resume,
        }
    }

    #[test]
    fn run_resume_and_cancel_commands_dispatch_to_the_named_agent() {
        let mut app = team();
        command(&mut app, "/run @dev fix   the build");
        command(&mut app, "/resume Mina now add a test");
        command(&mut app, "/cancel @dev");
        assert_eq!(
            app.take_run_actions(),
            [
                run("dev-claude", "fix the build", false),
                run("dev-claude", "now add a test", true),
                RunAction::Cancel {
                    agent: "dev-claude".into()
                },
            ]
        );
        assert!(app.take_run_actions().is_empty());

        command(&mut app, "/run @dev");
        assert!(app
            .logs
            .last()
            .unwrap()
            .contains("usage: /run @agent <prompt>"));
        command(&mut app, "/run @reviewer go");
        assert!(app.logs.last().unwrap().contains("@reviewer"));
        assert!(app.take_run_actions().is_empty());
    }

    #[test]
    fn an_agent_command_dispatches_when_the_agent_has_a_harness() {
        let cfg = StudioConfig::parse_toml(
            r#"
[[agents]]
id = "dev-claude"
name = "Mina"
role = "dev"
harness = "claude"
command = "/tdd"

[[agents]]
id = "spec"
name = "Sora"
role = "spec"
command = "/to-spec"
station = "Whiteboard"

[[agents]]
id = "qa-claude"
name = "Ren"
role = "qa"
harness = "claude"
"#,
        )
        .unwrap();
        let mut app = App::from_config(&cfg);
        command(&mut app, "/tdd #2");
        command(&mut app, "/tdd #2 @qa");
        assert_eq!(
            app.take_run_actions(),
            [
                run("dev-claude", "/tdd #2", false),
                run("qa-claude", "/tdd #2", false)
            ]
        );
        // No harness: the command only walks the agent to its station, as before.
        app.agents[1].station = Station::Lounge;
        command(&mut app, "/to-spec");
        assert!(app.take_run_actions().is_empty());
        assert_eq!(app.agents[1].station, Station::Whiteboard);
    }

    #[test]
    fn a_request_left_by_a_run_that_ended_is_dropped() {
        use crate::dispatch::{RunRecord, RunUpdate};
        let mut app = team();
        app.apply_event(event(
            r#"{"request_id":"req_a","agent":"dev-claude","approval":"Run rm","run_id":"dev-claude-1"}"#,
        ));
        app.apply_event(event(
            r#"{"request_id":"req_b","agent":"dev-claude","approval":"Push"}"#,
        ));
        assert_eq!(app.approval_count(), 2);
        app.apply_run_update(&RunUpdate::Finished(RunRecord {
            v: 1,
            agent: "dev-claude".into(),
            run_id: Some("dev-claude-1".into()),
            prompt: "p".into(),
            ok: false,
            cancelled: true,
            session_id: None,
            exit_code: None,
            result: None,
            cost_usd: None,
            error: None,
        }));
        assert_eq!(
            app.approval_count(),
            1,
            "only the cancelled run's request goes"
        );
        assert_eq!(app.current_approval().unwrap().summary, "Push");
    }

    #[test]
    fn run_updates_reach_the_activity_log() {
        use crate::dispatch::{RunRecord, RunUpdate};
        let mut app = team();
        let rec = |ok, cancelled, result: Option<&str>, error: Option<&str>| {
            RunUpdate::Finished(RunRecord {
                v: 1,
                agent: "dev-claude".into(),
                run_id: None,
                prompt: "p".into(),
                ok,
                cancelled,
                session_id: Some("s1".into()),
                exit_code: Some(if ok { 0 } else { 2 }),
                result: result.map(String::from),
                cost_usd: None,
                error: error.map(String::from),
            })
        };
        let mut log = |u: RunUpdate| {
            app.apply_run_update(&u);
            app.logs.last().unwrap().clone()
        };
        assert_eq!(
            log(RunUpdate::Started {
                agent: "dev-claude".into(),
                prompt: "fix the build".into(),
                resumed: None
            }),
            "[Mina] ▶ fix the build"
        );
        assert_eq!(
            log(RunUpdate::Queued {
                agent: "dev-claude".into(),
                waiting: 2
            }),
            "[Mina] queued (2 waiting)"
        );
        assert_eq!(
            log(rec(true, false, Some("Fixed it.\nDetails…"), None)),
            "[Mina] ✓ Fixed it."
        );
        assert_eq!(
            log(rec(false, false, None, Some("boom"))),
            "[Mina] ✗ failed (exit 2): boom"
        );
        assert_eq!(log(rec(false, true, None, None)), "[Mina] ■ cancelled");
        assert_eq!(
            log(RunUpdate::Failed {
                agent: "dev-claude".into(),
                prompt: "p".into(),
                error: "no harness".into()
            }),
            "[Mina] ✗ no harness"
        );
    }

    #[test]
    fn commands_find_agents_by_id_name_or_role() {
        let mut app = team();
        command(&mut app, "/move @qa Lounge");
        assert_eq!(app.agents[1].station, Station::Lounge);
        command(&mut app, "/move @dev-claude Whiteboard");
        assert_eq!(app.agents[0].station, Station::Whiteboard);
        command(&mut app, "/move Ren ServerRack");
        assert_eq!(app.agents[1].station, Station::ServerRack);
        command(&mut app, "/gate @qa");
        assert_eq!(app.agents[1].station, Station::ApprovalGate);
        assert_eq!(app.agents[1].harness, Some(crate::config::Harness::Gemini));
    }

    #[test]
    fn an_ambiguous_role_is_reported_not_guessed() {
        let mut app = team();
        command(&mut app, "/move @reviewer Lounge");
        let last = app.logs.last().unwrap();
        assert!(
            last.contains("@reviewer") && last.contains("Kai") && last.contains("Aki"),
            "{last}"
        );
        assert!(app.agents.iter().all(|a| a.station != Station::Lounge));

        command(&mut app, "/gate @nobody");
        assert!(app.logs.last().unwrap().contains("Unknown agent '@nobody'"));
    }

    #[test]
    fn approval_requests_queue_in_order_and_decisions_carry_their_id() {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(event(
            r#"{"request_id":"req_a","agent":"mina","approval":"Run cargo test","branch":"main"}"#,
        ));
        app.apply_event(event(
            r#"{"request_id":"req_b","agent":"ren","approval":"Push to main","branch":"main"}"#,
        ));
        // The same request again (a hook retried) is not queued twice.
        app.apply_event(event(
            r#"{"request_id":"req_a","agent":"mina","approval":"Run cargo test","branch":"main"}"#,
        ));
        assert_eq!(app.approval_count(), 2);
        assert_eq!(app.current_approval().unwrap().summary, "Run cargo test");
        assert!(app.agents[1].is_alert && app.agents[2].is_alert);

        let first = app.approve(true).unwrap();
        assert_eq!(first.request_id.as_deref(), Some("req_a"));
        assert!(first.accepted);
        assert_eq!(app.current_approval().unwrap().summary, "Push to main");
        assert!(app.agents[2].is_alert);

        let second = app.approve(false).unwrap();
        assert_eq!(second.request_id.as_deref(), Some("req_b"));
        assert!(!second.accepted);
        assert!(app.current_approval().is_none());
        assert!(app.approve(true).is_none());
    }

    #[test]
    fn a_withdrawn_request_leaves_the_queue() {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(event(
            r#"{"request_id":"req_a","agent":"mina","approval":"Run cargo test"}"#,
        ));
        app.apply_event(event(
            r#"{"request_id":"req_b","agent":"ren","approval":"Push"}"#,
        ));
        app.apply_event(event(r#"{"request_id":"req_a","withdraw":true}"#));
        assert_eq!(app.approval_count(), 1);
        assert_eq!(app.current_approval().unwrap().summary, "Push");
        assert!(!app.agents[1].is_alert);
        assert!(app.logs.last().unwrap().contains("withdrawn"));
        // Withdrawing an unknown request changes nothing.
        app.apply_event(event(r#"{"request_id":"req_zzz","withdraw":true}"#));
        assert_eq!(app.approval_count(), 1);
    }

    #[test]
    fn requests_without_an_id_still_work_and_decisions_keep_the_old_shape() {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(event(
            r#"{"agent":"mina","approval":"Old style","branch":"dev"}"#,
        ));
        let d = app.approve(true).unwrap();
        assert_eq!(d.request_id, None);
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("request_id"), "{json}");
        assert!(
            parse_jsonl_line(r#"{"withdraw":true}"#).is_err(),
            "withdraw needs an id"
        );
    }

    #[test]
    fn agents_rest_until_something_happens() {
        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        settle(&mut app, t0);
        assert!(app.agents.iter().all(|a| a.anim == AnimState::Idle));

        app.apply_event(event(
            r#"{"agent":"mina","station":"DevDesk","log":"Edited app.rs"}"#,
        ));
        settle(&mut app, secs(t0, 1));
        assert_eq!(app.agents[1].anim, AnimState::Work);
        assert_eq!(app.agents[0].anim, AnimState::Idle);
    }

    #[test]
    fn quiet_agents_walk_to_the_lounge_and_come_back_on_the_next_event() {
        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        app.on_tick_at(t0);
        app.apply_event(event(r#"{"agent":"mina","station":"DevDesk"}"#));

        settle(&mut app, secs(t0, 119));
        assert_eq!(app.agents[1].station, Station::DevDesk);

        settle(&mut app, secs(t0, 121));
        assert!(app.agents.iter().all(|a| a.station == Station::Lounge));
        assert!(app.agents.iter().all(|a| a.anim == AnimState::Idle));

        // An event without a station sends her back to her own desk.
        app.apply_event(event(r#"{"agent":"mina","log":"Back at it"}"#));
        settle(&mut app, secs(t0, 122));
        assert_eq!(app.agents[1].station, Station::DevDesk);
        assert_eq!(app.agents[1].anim, AnimState::Work);
        assert_eq!(app.agents[0].station, Station::Lounge);
    }

    #[test]
    fn an_agent_waiting_at_the_gate_is_not_sent_away() {
        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        app.on_tick_at(t0);
        app.apply_event(event(
            r#"{"agent":"ren","approval":"Run rm -rf target","branch":"main"}"#,
        ));
        settle(&mut app, secs(t0, 600));
        assert_eq!(app.agents[2].station, Station::ApprovalGate);
    }

    #[test]
    fn idle_lounge_secs_zero_turns_the_walk_off() {
        let cfg = StudioConfig::parse_toml("[studio]\nidle_lounge_secs = 0\n").unwrap();
        let mut app = App::from_config(&cfg);
        let t0 = Instant::now();
        app.on_tick_at(t0);
        settle(&mut app, secs(t0, 10_000));
        assert_eq!(app.agents[0].station, Station::Whiteboard);
    }

    #[test]
    fn an_unknown_agent_joins_the_office() {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(event(
            r#"{"agent":"claude-review","station":"DevDesk","log":"Read lib.rs"}"#,
        ));
        assert_eq!(app.agents.len(), 4);
        let new = &app.agents[3];
        assert_eq!(new.id, "claude-review");
        assert_eq!(new.name, "Claude-review");
        assert_eq!(new.station, Station::DevDesk);
        assert!(app
            .logs
            .iter()
            .any(|l| l.contains("[Claude-review] joined the office")));
        assert!(app
            .logs
            .last()
            .unwrap()
            .contains("[Claude-review] Read lib.rs"));
        assert!(!app.logs.iter().any(|l| l.contains("[warn]")));

        // Later events find the same agent instead of adding another.
        app.apply_event(event(r#"{"agent":"claude-review","station":"Lounge"}"#));
        assert_eq!(app.agents.len(), 4);
    }

    #[test]
    fn auto_spawn_can_be_turned_off() {
        let cfg = StudioConfig::parse_toml("[studio]\nauto_spawn_agents = false\n").unwrap();
        let mut app = App::from_config(&cfg);
        app.apply_event(event(r#"{"agent":"stranger","station":"DevDesk"}"#));
        assert_eq!(app.agents.len(), 3);
        assert!(app
            .logs
            .iter()
            .any(|l| l.contains("[warn] Unknown agent 'stranger'")));
    }

    #[test]
    fn a_spawned_agent_looks_the_same_every_time() {
        let ids = [
            "claude",
            "gemini",
            "claude-review",
            "x",
            "subagent-42",
            "Ünïcødé",
        ];
        for id in ids {
            let a = AgentConfig::spawned(id);
            let b = AgentConfig::spawned(id);
            assert_eq!(
                (a.outfit, a.hair, a.style, a.prop),
                (b.outfit, b.hair, b.style, b.prop),
                "{id}"
            );
            assert_eq!(a.id, id);
            assert_eq!(a.station, Station::Lounge);
        }
        let outfits: std::collections::HashSet<_> = ids
            .iter()
            .map(|id| AgentConfig::spawned(id).outfit)
            .collect();
        assert!(outfits.len() > 2, "ids should not all share one colour");
    }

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
        assert!(app.current_approval().is_some());

        // 3. Approval decision clears alert, emits WireDecision, and sends agent to ServerRack
        let decision = app.approve(true).unwrap();
        assert!(decision.accepted);
        assert_eq!(decision.branch, "feat/auth");
        assert!(app.current_approval().is_none());
        assert!(!app.agents[1].is_alert);
        assert_eq!(app.agents[1].station, Station::ServerRack);
    }
}
