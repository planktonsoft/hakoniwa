//! Pure studio state machine driven by keyboard commands and external `StudioEvent`s.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{
    allow::{AllowFile, AllowPattern, AllowRule},
    clock::DateTime,
    config::{
        AgentConfig, Harness, PipelineStageConfig, StageStatus, Station, StudioConfig,
        WorktreesConfig,
    },
    diff::{DiffLine, DiffResult},
    dispatch::{ExitedAfterReply, RunRecord, RunUpdate},
    events::{StudioEvent, WIRE_VERSION, WireDecision},
    forge::Forge,
    guards::{Decision, Skip},
    metrics::{Answered, Entry, Event, Given, Outcome, StageSetup},
    phrases::Hint,
    pipeline::{
        Exchange, NextStep, NoStart, Pending, Phase, PipelineState, RunKind, Speaker, StageThreads,
        Standing, Thread, Ticket, TicketRun, Verdict,
    },
    plain_lines::{Misfit, PlainLine},
    prompt::Prompt,
    ship::{Prepared, ShipAnswer, ShipError, ShipRequest, Shipped},
    short_paths::Folders,
    skills::{Skill, SkillIndex},
    studio_renderer::{IsometricAgent, WALK_SPEED},
    team::{self, Assigned, Member, ReviewSlot, Worker},
    tickets::TicketList,
    usage::{BudgetState, Cost, Tokens, UsageDelta, UsageTotal},
    why::Reason,
    worktrees::{Base, Cleaned, Failure, Integrated, Ready, WorktreeAnswer},
};

/// Maximum number of live stream output lines kept per agent.
const OUTPUT_HISTORY_LIMIT: usize = 500;
/// How long an active speech bubble stays visible above an agent.
const SPEECH_BUBBLE_TTL: Duration = Duration::from_secs(6);

pub struct PipelineStage {
    pub name: String,
    pub status: StageStatus,
    /// The agent whose event last set the status.
    pub by: Option<usize>,
}

/// Who asks a request, which decides what your answer does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestKind {
    /// Something outside Hakoniwa. It gets your answer through the decisions file.
    Outside,
    /// The `/pipeline` chain, at a gate or about held work. Answered inside Hakoniwa.
    Pipeline,
    /// A plain phrase that stops or deletes something, or starts a pipeline: `Y` runs this
    /// command.
    Phrase(String),
}

pub struct ApprovalRequest {
    pub summary: String,
    pub branch: String,
    pub agent_idx: Option<usize>,
    /// Set by `hakoniwa gate` / `hakoniwa hook --gate`, which wait for the decision.
    pub request_id: Option<String>,
    /// The run Hakoniwa started that asked, if any.
    pub run_id: Option<String>,
    /// Tool name that triggered this permission request, used by `[A]` Always Allow.
    pub tool: Option<String>,
    /// For a shell tool: the whole command.
    pub command: Option<String>,
    /// An edit no `[A]` rule covers: a protected file, or one outside the workspace.
    pub protected_or_outside: bool,
    /// When the asker stops waiting, if it said so.
    pub expires: Option<Instant>,
    pub kind: RequestKind,
    /// Which of the rules it can make `[A]` makes, as chosen with `[S]`.
    pub scope: usize,
}

impl ApprovalRequest {
    fn gated_tool(&self) -> crate::gate::GatedTool<'_> {
        crate::gate::GatedTool {
            name: self.tool.as_deref(),
            command: self.command.as_deref(),
            protected_or_outside: Some(self.protected_or_outside),
        }
    }

    fn decision(self, accepted: bool, rule: Option<AllowPattern>) -> WireDecision {
        WireDecision {
            v: WIRE_VERSION,
            accepted,
            summary: self.summary,
            branch: self.branch,
            request_id: self.request_id,
            always: rule.as_ref().map(|_| true),
            rule,
        }
    }
}

/// A short transient speech bubble shown for an active agent.
#[derive(Clone, Debug)]
pub struct SpeechBubble {
    pub text: String,
    pub expires_at: Instant,
    /// A digest of a review, fix or nit round reply: it outlasts its agent's walk to the
    /// Lounge, which can come just before or after the run ends.
    pub keep_in_lounge: bool,
}

/// Interactive full-screen modal overlay.
#[derive(Clone, Debug, Default)]
pub enum Overlay {
    #[default]
    None,
    Output {
        agent_idx: usize,
        /// Lines scrolled up from the bottom; 0 follows live output.
        scroll: usize,
        follow: bool,
    },
    Diff {
        title: String,
        worktree: PathBuf,
        loading: bool,
        branch: String,
        lines: Vec<DiffLine>,
        /// First visible line index from the top.
        scroll: usize,
        error: Option<String>,
    },
    List {
        list: List,
        /// First visible row from the top. `None` until it is drawn, as only then it is known
        /// where the list starts: see [`Self::place_list`].
        scroll: Option<usize>,
    },
}

/// The panel that fills the window, the others hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zoom {
    Office,
    Log,
}

/// What a [`Overlay::List`] shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// Everything about the waiting requests, the first one first.
    Requests,
    /// Every key and command.
    Help,
    /// The pipeline's reviews and fix rounds: the inspected agent's, or everyone's.
    Reviews,
}

/// A reviewed piece of a pipeline's work, with what the REVIEWS window says about it.
#[derive(Clone, Debug)]
pub struct ReviewThread {
    /// The name of its stage.
    pub stage: String,
    /// The most fix rounds it can get; `None` when its stage isn't configured any more.
    pub max_rounds: Option<u32>,
    pub standing: Standing,
    pub worker: Option<Speaker>,
    /// Who reviews it, fixes it or answers its nits now.
    pub busy: Vec<Speaker>,
    pub thread: Thread,
}

impl ReviewThread {
    /// Whether the agent worked on it, reviewed it, or is about to have.
    fn involves(&self, id: &str, name: &str) -> bool {
        let others = self.worker.iter().chain(&self.busy);
        self.thread
            .speakers()
            .chain(others)
            .any(|who| who.is(id, name))
    }
}

/// Work for the shell, produced by commands such as `/run @dev <prompt>`, by who does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunAction {
    Agent(AgentAction),
    Ticket(TicketAction),
    Worktree(WorktreeAction),
    /// Don't get the worktree asked for with `tag` ready, if that hasn't started.
    CancelWorktree {
        tag: String,
    },
}

/// Work for the agent dispatcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentAction {
    /// Start `prompt` on the agent; `resume` continues its last session.
    Run {
        agent: String,
        prompt: String,
        resume: bool,
        /// Comes back with the run's result (see [`crate::dispatch::RunSpec::tag`]).
        tag: Option<String>,
        /// Folder to run in instead of the agent's own (see [`crate::dispatch::RunSpec::folder`]).
        folder: Option<std::path::PathBuf>,
        /// Extra environment for the run (see [`crate::dispatch::RunSpec::env`]).
        env: Vec<(String, String)>,
    },
    /// Stop the agent's run and drop its queued prompts.
    Cancel { agent: String },
    /// Stop the chain's run tagged `tag`, running or queued, and nothing else.
    CancelRun { tag: String },
}

/// Work with a stage's tickets and their pull requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TicketAction {
    /// List the open `ready-for-agent` issues on `forge` for a `per_ticket` stage, with what
    /// became of the `named` issues none of them covers, and hand the list back with
    /// [`App::apply_ticket_list`] and this tag. With `local`, list the ticket files it asks
    /// about instead.
    List {
        tag: String,
        forge: Forge,
        named: BTreeSet<u64>,
        local: Option<crate::plans::Query>,
    },
    /// Get the folder of local tickets ready (see [`crate::plans::get_ready`]) before a
    /// pipeline starts. The answer comes back with [`App::apply_plans_ready`] and this tag.
    ReadyPlans {
        tag: String,
        project: PathBuf,
        dir: PathBuf,
    },
    /// Get `agent`'s folder ready for a `ship` stage's first ticket. The answer comes back
    /// with [`App::apply_ship_answer`] and this tag.
    Prepare { tag: String, agent: String },
    /// Commit, push and open the pull request for a `ship` stage's ticket, in `agent`'s
    /// folder. The answer comes back with [`App::apply_ship_answer`] and this tag.
    Ship {
        tag: String,
        agent: String,
        request: ShipRequest,
        /// The ticket's own worktree, when it has one, in place of `agent`'s folder.
        folder: Option<PathBuf>,
    },
}

/// Work with the tickets' worktrees (`[worktrees]`). Every answer comes back with
/// [`App::apply_worktree_answer`] and the action's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeAction {
    /// Get a ticket's worktree ready.
    Prepare {
        tag: String,
        request: crate::worktrees::WorktreeRequest,
    },
    /// Merge a parallel stage's tickets in order and run the suite.
    Integrate {
        tag: String,
        request: crate::worktrees::IntegrateRequest,
    },
    /// Remove a shipped ticket's worktree.
    Remove {
        tag: String,
        removal: crate::worktrees::Removal,
    },
    /// `/pipeline clean`: remove every Hakoniwa worktree.
    Clean {
        tag: String,
        request: crate::worktrees::CleanRequest,
    },
}

/// The request id of a `/pipeline` gate in the approval queue.
const PIPELINE_GATE: &str = "pipeline-gate";

/// The question of a phase that asks you something, and what your Y and N do there.
struct GateAnswers {
    phase: Phase,
    /// Puts the question in the approval bar, also after a restart.
    ask: fn(&mut App),
    yes: fn(&mut App),
    no: fn(&mut App),
}

/// Each phase that asks you, its question, and what your answer does there. `[A]` answers Y once.
const GATE_ANSWERS: [GateAnswers; 6] = [
    GateAnswers {
        phase: Phase::Gate,
        ask: App::open_gate,
        yes: App::advance,
        no: |app| app.rejected(Phase::Gate),
    },
    GateAnswers {
        phase: Phase::Hold,
        ask: App::open_hold,
        yes: App::go_on_anyway,
        no: |app| app.rejected(Phase::Hold),
    },
    GateAnswers {
        phase: Phase::Unlisted,
        ask: App::ask_to_list_again,
        yes: App::begin_stage,
        no: App::give_up_listing,
    },
    GateAnswers {
        phase: Phase::Unlabelled,
        ask: App::ask_to_work_unlabelled,
        yes: App::work_unlabelled_anyway,
        no: App::leave_out_unlabelled,
    },
    GateAnswers {
        phase: Phase::Unshipped,
        ask: App::ask_to_ship_again,
        yes: App::ship_again,
        no: App::give_up_shipping,
    },
    GateAnswers {
        phase: Phase::Exited,
        ask: App::ask_about_exited_run,
        yes: App::take_reply_anyway,
        no: App::give_up_exited_run,
    },
];

/// A pipeline that was asked for and waits for the plans' folder.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Starting {
    tag: String,
    /// The stage it starts at.
    first: usize,
    input: String,
}

/// One line of the activity log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// Local wall-clock time, `HH:MM:SS`.
    pub at: String,
    /// The agent the line is about (same order as `agents`), for the focused view.
    pub agent: Option<usize>,
    pub text: String,
}

/// What the inspector card shows about an agent, beyond its character.
#[derive(Clone, Debug, Default)]
pub struct AgentInfo {
    /// The station the agent is at or walking to, and since when.
    pub station_since: Option<(Station, Instant)>,
    /// The latest branch an event named (an approval) or the agent's worktree is on.
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
    /// The agent's last finished run (`/run`).
    pub last_run: Option<crate::dispatch::RunRecord>,
    /// Cumulative token and cost telemetry for this agent in the current session.
    pub usage: UsageTotal,
    /// Whether the run going on has reported a cost in its stream. Each run starts without.
    cost_streamed: bool,
    /// Bounded ring buffer of live stream output lines for `[o]` / `/output`.
    pub output: VecDeque<String>,
    /// Transient speech bubble shown in the office while working.
    pub bubble: Option<SpeechBubble>,
}

impl AgentInfo {
    /// The agent went to rest: what it was saying goes, unless it is a digest.
    fn rest_bubble(&mut self) {
        if !self.bubble.as_ref().is_some_and(|b| b.keep_in_lounge) {
            self.bubble = None;
        }
    }

    fn on_tick(&mut self, station: Station, now: Instant) {
        if self.station_since.is_none_or(|(st, _)| st != station) {
            self.station_since = Some((station, now));
        }
        if self.bubble.as_ref().is_some_and(|b| now >= b.expires_at) {
            self.bubble = None;
        }
    }

    /// Adds a line to the live output, dropping the oldest past the limit.
    fn push_output(&mut self, line: String) {
        self.output.push_back(line);
        while self.output.len() > OUTPUT_HISTORY_LIMIT {
            self.output.pop_front();
        }
    }

    /// Counts what a run of `harness` says it used as it goes.
    fn used(&mut self, delta: UsageDelta, harness: Option<Harness>) {
        self.cost_streamed |= delta.cost != Cost::Unpriced;
        self.usage.add(UsageTotal::of(delta, harness));
    }

    /// The end of a run of `harness`. Its record's cost counts only if no cost came in live,
    /// not even $0, or it would count twice. Without a cost, the run is unpriced.
    fn run_finished(&mut self, rec: &RunRecord, harness: Option<Harness>) {
        self.last_run = Some(rec.clone());
        let cost = rec.cost();
        let streamed = std::mem::take(&mut self.cost_streamed);
        if cost == Cost::Unpriced || !streamed {
            let tokens = Tokens::default();
            self.usage
                .add(UsageTotal::of(UsageDelta { tokens, cost }, harness));
        }
    }
}

pub struct App {
    pub title: String,
    pub tick: usize,
    pub should_quit: bool,
    pub agents: Vec<IsometricAgent>,
    pub pipeline: Vec<PipelineStage>,
    /// Approval requests waiting for Y/N/A, oldest first.
    approvals: VecDeque<ApprovalRequest>,
    /// Activity log, oldest first, at most `log_limit` entries.
    pub logs: VecDeque<LogEntry>,
    log_limit: usize,
    /// How far the log view is scrolled up, in entries; 0 follows new entries.
    pub log_scroll: usize,
    /// The agent being inspected (`Tab`); `None` shows all agents.
    pub focus: Option<usize>,
    /// Per agent (same order as `agents`): what the inspector card shows.
    pub info: Vec<AgentInfo>,
    pub input: Prompt,
    /// Keys go into the prompt. If not, they are shortcuts, and what was typed waits.
    pub typing: bool,
    /// `q` was pressed while there is work, and quits if it is pressed again.
    pub quit_asked: bool,
    pub midnight_mode: bool,
    pub zoom: Option<Zoom>,
    /// Optional studio session cost budget in USD (warns in header at 80% / 100%).
    pub budget_usd: Option<f64>,
    /// Whether to emit terminal notifications (OSC 9 / BEL) on gates & pipeline events.
    pub notify: bool,
    /// Rules made with `[A]` Always Allow, now or in an earlier session.
    pub allow_rules: Vec<AllowRule>,
    /// Where new ones are saved.
    allow_file: Option<AllowFile>,
    /// Terminal notification messages queued since the last `take_notifications`.
    pending_notifications: Vec<String>,
    /// Active modal overlay (`[o]` Output drawer or `[d]` Diff inspector).
    pub overlay: Overlay,
    /// Worktree diff paths requested since the last `take_diff_requests`.
    diff_requests: Vec<PathBuf>,
    /// Project root used to resolve relative worktree paths.
    project_dir: PathBuf,
    /// Your home folder, whose path no pull request shows.
    pub home_dir: Option<PathBuf>,
    /// `[worktrees]`: `per_ticket` tickets get worktrees of their own.
    worktrees: Option<WorktreesConfig>,
    /// Where the project is hosted.
    forge: Forge,
    /// `[studio] plans_dir`, when tickets are local.
    plans: Option<PathBuf>,
    /// The pipeline that starts once the plans' folder is ready.
    starting: Option<Starting>,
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
    /// Skills found on disk, for `/name` commands and completion.
    pub skills: SkillIndex,
    /// The highlighted entry in the prompt bar's completion list.
    completion_sel: usize,
    /// The configured pipeline stages (the first entries of `pipeline`).
    stages: Vec<PipelineStageConfig>,
    /// The running `/pipeline` chain.
    pub chain: Option<PipelineState>,
    /// The chain changed since [`App::take_chain_change`].
    chain_changed: bool,
    /// The time the shell last passed in, in Unix milliseconds.
    unix_time: u64,
    /// The id of the last pipeline started or picked up; 0 before the first.
    last_pipeline: u64,
    /// What happened in pipelines since [`App::take_pipeline_events`].
    pipeline_events: Vec<Entry>,
    /// Plain lines typed since [`App::take_plain_lines`].
    plain_lines: Vec<PlainLine>,
    /// The last chain's review threads, once it ended, until the next starts.
    ended_threads: Vec<StageThreads>,
}

/// Reads the role an agent goes by: its label now, or the one in the config.
type RoleOf = fn(&IsometricAgent) -> &String;

/// What a query names, without the spaces around it or its leading `@`.
fn bare(query: &str) -> &str {
    query.trim().trim_start_matches('@')
}

/// Does a typed command, given as its words. `false`: it isn't one this can do.
type Command = fn(&mut App, &[&str]) -> bool;

/// What a typed line can be, the first that knows it. Any other line is a plain one.
const COMMANDS: [Command; 5] = [
    App::agent_command,
    App::hk_command,
    App::skill_command,
    App::run_builtin,
    App::harness_command,
];

/// One of Hakoniwa's own commands. Each also works as `/hk:name`, which is the only way to
/// reach it when a skill has the same name.
struct Builtin {
    name: &'static str,
    args: &'static str,
    what: &'static str,
    /// Gets the words after the name.
    run: Command,
}

const BUILTINS: [Builtin; 11] = [
    Builtin {
        name: "run",
        args: "@agent <prompt>",
        what: "start an agent's work",
        run: |app, words| app.run_command("/run", words),
    },
    Builtin {
        name: "resume",
        args: "@agent <prompt>",
        what: "continue its last session",
        run: |app, words| app.run_command("/resume", words),
    },
    Builtin {
        name: "cancel",
        args: "@agent",
        what: "stop its run",
        run: App::cancel_command,
    },
    Builtin {
        name: "pipeline",
        args: "[--from <stage>] <input> | stop",
        what: "run the pipeline's stages in turn",
        run: App::pipeline_command,
    },
    Builtin {
        name: "diff",
        args: "[@agent]",
        what: "inspect git diff in the agent's worktree",
        run: App::diff_command,
    },
    Builtin {
        name: "output",
        args: "[@agent]",
        what: "open the agent's live output stream",
        run: App::output_command,
    },
    Builtin {
        name: "reviews",
        args: "[@agent]",
        what: "show reviewer feedback and fix-round replies",
        run: App::reviews_command,
    },
    Builtin {
        name: "move",
        args: "<agent> <station>",
        what: "walk an agent to a station",
        run: App::move_command,
    },
    Builtin {
        name: "gate",
        args: "[agent]",
        what: "send an agent to the approval gate",
        run: App::gate_command,
    },
    Builtin {
        name: "coffee",
        args: "",
        what: "send everyone to the lounge",
        run: App::coffee_command,
    },
    Builtin {
        name: "quit",
        args: "",
        what: "leave Hakoniwa",
        run: App::quit_command,
    },
];

const PIPELINE_USAGE: &str =
    "usage: /pipeline [--from <stage>] <what to do> · /pipeline stop · /pipeline clean [--force]";

/// `/pipeline clean` as it can be typed, and whether that is by force.
const CLEAN: [(&[&str], bool); 3] = [
    (&["clean"], false),
    (&["clean", "--force"], true),
    (&["clean", "-f"], true),
];

/// How stage `i` stands in a chain that started at `first` and is now at `current`. A stage
/// skipped before `first` is shown like one still to do: it wasn't done.
fn status_in_chain(i: usize, first: usize, current: usize) -> StageStatus {
    match i.cmp(&current) {
        Ordering::Less if i < first => StageStatus::Pending,
        Ordering::Less => StageStatus::Done,
        Ordering::Equal => StageStatus::Active,
        Ordering::Greater => StageStatus::Pending,
    }
}

/// One entry in the prompt bar's completion list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// Replaces the word being typed.
    pub text: String,
    pub detail: String,
}

impl App {
    pub fn from_config(cfg: &StudioConfig) -> Self {
        let mut agents: Vec<IsometricAgent> = Vec::with_capacity(cfg.agents.len());
        for a in &cfg.agents {
            // Each agent starts at the first free spot of its home station.
            let slot = crate::studio_renderer::free_slot(&agents, a.station);
            agents.push(IsometricAgent::from_config(a, slot));
        }

        let ready: Vec<String> = agents
            .iter()
            .map(|a| format!("[{}] Ready at {} ({})", a.name, a.station.as_str(), a.role))
            .collect();

        let pipeline = cfg
            .pipeline
            .iter()
            .map(|p| PipelineStage {
                name: p.name.clone(),
                status: p.status,
                by: None,
            })
            .collect();

        let clock = Instant::now();
        let last_active = vec![clock; agents.len()];
        let info = cfg
            .agents
            .iter()
            .zip(&agents)
            .map(|(c, a)| AgentInfo {
                station_since: Some((a.station, clock)),
                worktree: c.worktree.clone(),
                branch: c.worktree.as_deref().and_then(crate::gate::git_branch),
                ..AgentInfo::default()
            })
            .collect();
        let mut app = Self {
            title: cfg.title.clone(),
            tick: 0,
            should_quit: false,
            agents,
            pipeline,
            approvals: VecDeque::new(),
            logs: VecDeque::new(),
            log_limit: cfg.log_history.max(1),
            log_scroll: 0,
            focus: None,
            info,
            input: Prompt::default(),
            typing: false,
            quit_asked: false,
            midnight_mode: cfg.midnight_mode,
            zoom: None,
            budget_usd: cfg.budget_usd,
            notify: cfg.notify,
            allow_rules: Vec::new(),
            allow_file: None,
            pending_notifications: Vec::new(),
            overlay: Overlay::None,
            diff_requests: Vec::new(),
            project_dir: PathBuf::from("."),
            home_dir: None,
            worktrees: cfg.worktrees.clone(),
            forge: cfg.forge.unwrap_or_default(),
            plans: cfg.local_plans().map(Path::to_path_buf),
            starting: None,
            auto_spawn_agents: cfg.auto_spawn_agents,
            idle_timeout: (cfg.idle_lounge_secs > 0)
                .then(|| Duration::from_secs(cfg.idle_lounge_secs)),
            clock,
            last_active,
            run_actions: Vec::new(),
            skills: SkillIndex::default(),
            completion_sel: 0,
            stages: cfg.pipeline.clone(),
            chain: None,
            ended_threads: Vec::new(),
            chain_changed: false,
            unix_time: 0,
            last_pipeline: 0,
            pipeline_events: Vec::new(),
            plain_lines: Vec::new(),
            run_status: Vec::new(),
        };
        for line in ready {
            app.push_log(line);
        }
        app
    }

    pub fn set_project_dir(&mut self, dir: PathBuf) {
        self.project_dir = dir;
    }

    /// Tells the app where the project is hosted, when the config doesn't say.
    pub fn set_forge(&mut self, forge: Forge) {
        self.forge = forge;
    }

    /// Tells the app the time, in Unix milliseconds: a pipeline's id is when it started.
    pub fn set_unix_time(&mut self, now: u64) {
        self.unix_time = now;
    }

    pub fn on_tick(&mut self) {
        self.on_tick_at(Instant::now());
    }

    /// Advances one frame at time `now`: moves walking agents, expires speech bubbles, and
    /// sends agents that aren't running and have been quiet for `idle_lounge_secs` to the Lounge.
    pub fn on_tick_at(&mut self, now: Instant) {
        self.clock = now;
        self.tick = self.tick.wrapping_add(1);
        for agent in &mut self.agents {
            agent.tick_walk(WALK_SPEED);
        }
        for (agent, info) in self.agents.iter().zip(&mut self.info) {
            info.on_tick(agent.station, now);
        }
        if let Some(timeout) = self.idle_timeout {
            self.rest_idle_agents(timeout);
        }
    }

    fn rest_idle_agents(&mut self, timeout: Duration) {
        for idx in 0..self.agents.len() {
            if self.is_idle(idx, timeout) {
                let name = self.agents[idx].name.clone();
                self.walk_agent(idx, Station::Lounge);
                self.info[idx].rest_bubble();
                self.push_log(format!("[{name}] Idle, resting in the Lounge"));
            }
        }
    }

    /// Whether the agent has been quiet for `timeout`, and has nothing to wait for where it is.
    /// A running agent never is: a long command can say nothing for minutes. One whose prompts
    /// only wait for their turn isn't running.
    fn is_idle(&self, idx: usize, timeout: Duration) -> bool {
        let agent = &self.agents[idx];
        let quiet = self.clock.saturating_duration_since(self.last_active[idx]) >= timeout;
        let running = self
            .run_status
            .get(idx)
            .is_some_and(|&(running, _)| running);
        quiet && !running && !agent.is_alert && agent.station != Station::Lounge
    }

    /// What all agents used since Hakoniwa started: their tokens, their reported and estimated
    /// cost in USD (not rounded; the header shows cents), and which harnesses that leaves out.
    /// A harness is left out once one of its runs ends, or says what it used, without a cost.
    pub fn total_usage(&self) -> UsageTotal {
        let mut total = UsageTotal::default();
        for info in &self.info {
            total.add(info.usage);
        }
        total
    }

    /// Drains queued terminal notification strings (emitted as OSC 9 / BEL by the TUI loop).
    pub fn take_notifications(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_notifications)
    }

    fn push_notification(&mut self, msg: String) {
        if self.notify && !msg.trim().is_empty() {
            self.pending_notifications
                .push(crate::sanitize::display(&msg));
        }
    }

    fn set_bubble(&mut self, idx: usize, raw: &str) {
        self.put_bubble(idx, raw, false);
    }

    fn put_bubble(&mut self, idx: usize, raw: &str, keep_in_lounge: bool) {
        let snippet = crate::sanitize::display(&short_bubble_text(raw));
        if snippet.is_empty() {
            return;
        }
        if let Some(info) = self.info.get_mut(idx) {
            info.bubble = Some(SpeechBubble {
                text: snippet,
                expires_at: self.clock + SPEECH_BUBBLE_TTL,
                keep_in_lounge,
            });
        }
    }

    /// The bubbles the office shows, by agent, at most two: digests first, then in roster
    /// order. An agent in the Lounge shows only a digest.
    pub fn shown_bubbles(&self) -> Vec<(usize, &str)> {
        let shows = |(a, b): (&IsometricAgent, &SpeechBubble)| {
            b.keep_in_lounge || a.station != Station::Lounge
        };
        let bubbles = self.agents.iter().zip(&self.info).enumerate();
        let mut shown: Vec<(usize, &SpeechBubble)> = bubbles
            .filter_map(|(i, (a, info))| Some((i, (a, info.bubble.as_ref()?))))
            .filter(|&(_, ab)| shows(ab))
            .map(|(i, (_, b))| (i, b))
            .collect();
        // Stable: the roster order stays within each kind.
        shown.sort_by_key(|(_, b)| !b.keep_in_lounge);
        shown.truncate(2);
        shown
            .into_iter()
            .map(|(i, b)| (i, b.text.as_str()))
            .collect()
    }

    pub fn has_overlay(&self) -> bool {
        !matches!(self.overlay, Overlay::None)
    }

    pub fn close_overlay(&mut self) {
        self.overlay = Overlay::None;
    }

    /// Picks the best agent to inspect for `[d]` / `[o]`: the agent currently waiting at the
    /// approval gate, else the focused agent, else the first agent.
    pub fn default_inspect_agent(&self) -> Option<usize> {
        self.current_approval()
            .and_then(|r| r.agent_idx)
            .or(self.focus)
            .or_else(|| (!self.agents.is_empty()).then_some(0))
    }

    pub fn open_output_for(&mut self, agent_idx: usize) {
        if agent_idx < self.agents.len() {
            self.overlay = Overlay::Output {
                agent_idx,
                scroll: 0,
                follow: true,
            };
        }
    }

    pub fn open_diff_for(&mut self, agent_idx: Option<usize>) {
        let (title, path) = match agent_idx.filter(|&i| i < self.agents.len()) {
            Some(i) => (format!("DIFF · {}", self.agents[i].name), self.agent_dir(i)),
            None => ("DIFF · project".to_string(), self.project_dir.clone()),
        };
        self.overlay = Overlay::Diff {
            title,
            worktree: path.clone(),
            loading: true,
            branch: String::new(),
            lines: Vec::new(),
            scroll: 0,
            error: None,
        };
        self.diff_requests.push(path);
    }

    pub fn refresh_diff(&mut self) {
        if let Overlay::Diff {
            worktree, loading, ..
        } = &mut self.overlay
        {
            *loading = true;
            self.diff_requests.push(worktree.clone());
        }
    }

    pub fn take_diff_requests(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.diff_requests)
    }

    pub fn apply_diff_result(&mut self, res: DiffResult) {
        if let Overlay::Diff {
            worktree,
            loading,
            branch,
            lines,
            scroll,
            error,
            ..
        } = &mut self.overlay
            && *worktree == res.worktree
        {
            *loading = false;
            *branch = res.branch;
            *lines = res.lines;
            *error = res.error;
            *scroll = (*scroll).min(lines.len().saturating_sub(1));
        }
    }

    /// Scrolls the active overlay. `delta > 0` means "up / earlier lines"; `delta < 0` means
    /// "down / later lines", and `isize::MIN` goes to the newest line.
    pub fn scroll_overlay(&mut self, delta: isize) {
        match &mut self.overlay {
            Overlay::None => {}
            // Counted from the bottom, where new lines come in.
            Overlay::Output {
                agent_idx,
                scroll,
                follow,
            } => {
                let lines = self.info.get(*agent_idx).map_or(0, |i| i.output.len());
                *scroll = scrolled(*scroll, delta, lines);
                *follow = *scroll == 0;
            }
            // Counted from the top.
            Overlay::Diff { lines, scroll, .. } => {
                *scroll = scrolled(*scroll, delta.saturating_neg(), lines.len());
            }
            // How many rows there are is known once they are drawn: see
            // [`Self::place_list`].
            Overlay::List { scroll, .. } => {
                let row = scroll.unwrap_or(0);
                *scroll = Some(row.saturating_add_signed(delta.saturating_neg()));
            }
        }
    }

    /// Fixes where the open list is, once it was drawn: at its row `start` when it was just
    /// opened, so that what comes in later doesn't move it, and never past `end`, the last
    /// place it scrolls to.
    pub fn place_list(&mut self, start: usize, end: usize) {
        if let Overlay::List { scroll, .. } = &mut self.overlay {
            *scroll = Some(scroll.unwrap_or(start).min(end));
        }
    }

    /// Scrolls the list of requests, if it is open, to the one that Y and N answer now.
    fn show_first_request(&mut self) {
        if let Overlay::List {
            list: List::Requests,
            scroll,
        } = &mut self.overlay
        {
            *scroll = Some(0);
        }
    }

    /// Shows the waiting requests in full, if there are any.
    pub fn open_requests(&mut self) {
        if !self.approvals.is_empty() {
            self.open_list(List::Requests);
        }
    }

    pub fn open_list(&mut self, list: List) {
        self.overlay = Overlay::List { list, scroll: None };
    }

    /// Hakoniwa's own commands and the agents', and what they do.
    pub fn command_help(&self) -> Vec<Completion> {
        let skill = Completion {
            text: "/<skill>".to_string(),
            detail: "[@agent] <prompt> · run a skill".to_string(),
        };
        let builtins = BUILTINS.iter().map(|b| self.builtin_completion(b, ""));
        builtins
            .chain([skill])
            .chain(self.agent_commands())
            .collect()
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
        let cfg = AgentConfig::spawned(id);
        let slot = crate::studio_renderer::free_slot(&self.agents, cfg.station);
        let agent = IsometricAgent::from_config(&cfg, slot);
        let line = format!("[{}] joined the office", agent.name);
        self.info.push(AgentInfo {
            station_since: Some((agent.station, self.clock)),
            ..AgentInfo::default()
        });
        self.agents.push(agent);
        self.last_active.push(self.clock);
        self.push_log(line);
        idx
    }

    pub fn find_agent_index(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        self.agents
            .iter()
            .position(|a| a.id.eq_ignore_ascii_case(q) || a.name.eq_ignore_ascii_case(q))
    }

    /// Finds the agent a command names: `@id`, `id`, a display name, or a role such as
    /// `@qa`. An id or name wins over a role, and a `role` over an extra role, so giving an
    /// agent extra roles never changes who a command means. A role shared by several agents
    /// is an error, so a command never picks one of them by guesswork. Case makes no
    /// difference, but a leading `/` does: `@tdd` is not `@/tdd`, though the config lets one
    /// agent have only one of the two.
    pub fn resolve_agent(&self, query: &str) -> Result<usize, String> {
        self.resolve_by(query, |a| &a.role)
    }

    /// [`App::resolve_agent`], with `role_of` saying what an agent's `role` is.
    fn resolve_by(&self, query: &str, role_of: RoleOf) -> Result<usize, String> {
        let q = bare(query);
        if let Some(idx) = self.find_agent_index(q) {
            return Ok(idx);
        }
        let by_role = self.agents_with_role(q, role_of);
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

    /// Whether [`App::resolve_agent`] finds no agent at all, rather than several.
    fn names_nobody(&self, query: &str) -> bool {
        let q = bare(query);
        self.find_agent_index(q).is_none() && self.agents_with_role(q, |a| &a.role).is_empty()
    }

    /// The agents whose `role` this is, or, when it is nobody's, those with it as an extra role.
    fn agents_with_role(&self, role: &str, role_of: RoleOf) -> Vec<usize> {
        let same = |r: &String| r.eq_ignore_ascii_case(role);
        let by_role = self.agents_where(|a| same(role_of(a)));
        if !by_role.is_empty() {
            return by_role;
        }
        self.agents_where(|a| a.roles.iter().any(same))
    }

    fn agents_where(&self, fits: impl Fn(&IsometricAgent) -> bool) -> Vec<usize> {
        let agents = self.agents.iter().enumerate();
        agents.filter(|(_, a)| fits(a)).map(|(i, _)| i).collect()
    }

    /// Whether an agent has this id, name, role or extra role; several may share the role.
    fn is_agent(&self, name: &str) -> bool {
        let named = |a: &IsometricAgent| {
            let mut names = [&a.id, &a.name].into_iter().chain(a.all_roles());
            names.any(|n| n.eq_ignore_ascii_case(name))
        };
        self.agents.iter().any(named)
    }

    /// Adds a log line. A line that starts with `[Name]` (an agent's name or id) belongs
    /// to that agent, so it shows when the agent is focused.
    pub fn push_log(&mut self, msg: String) {
        let agent = msg
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .and_then(|(tag, _)| self.find_agent_index(tag));
        self.push_log_for(agent, msg);
    }

    /// Adds a log line about `agent`.
    pub fn push_log_for(&mut self, agent: Option<usize>, msg: String) {
        let entry = LogEntry {
            at: wall_clock(),
            agent,
            // Every log line, whatever built it, is drawn clean (see `sanitize`).
            text: crate::sanitize::display(&msg),
        };
        // Scrolled up: keep the same lines in view as new ones arrive below.
        if self.log_scroll > 0 && self.shows(&entry) {
            self.log_scroll += 1;
        }
        self.logs.push_back(entry);
        while self.logs.len() > self.log_limit {
            self.logs.pop_front();
        }
        self.log_scroll = self
            .log_scroll
            .min(self.visible_logs().len().saturating_sub(1));
    }

    fn shows(&self, entry: &LogEntry) -> bool {
        self.focus.is_none() || entry.agent == self.focus
    }

    /// The log entries in view: all of them, or the focused agent's.
    pub fn visible_logs(&self) -> Vec<&LogEntry> {
        self.logs.iter().filter(|e| self.shows(e)).collect()
    }

    /// The newest log line's text.
    #[cfg(test)]
    pub fn last_log(&self) -> &str {
        self.logs.back().map_or("", |e| e.text.as_str())
    }

    /// Lets `panel` fill the window, or brings the others back when it does.
    pub fn toggle_zoom(&mut self, panel: Zoom) {
        self.zoom = (self.zoom != Some(panel)).then_some(panel);
    }

    /// Scrolls the log up (positive) or down (negative) by `lines`; it stops at the oldest
    /// entry, and at the newest it follows new entries again.
    pub fn scroll_log(&mut self, lines: isize) {
        let max = self.visible_logs().len().saturating_sub(1);
        self.log_scroll = self.log_scroll.saturating_add_signed(lines).min(max);
    }

    /// How long agent `i` has been at (or walking to) its current station.
    pub fn station_duration(&self, i: usize) -> Option<Duration> {
        let (_, since) = self.info.get(i)?.station_since?;
        Some(self.clock.saturating_duration_since(since))
    }

    /// Inspects the next agent: none → first → … → last → none. `back` goes the other way.
    pub fn cycle_focus(&mut self, back: bool) {
        // A ring of the agents and, after the last, "none", which `set_focus` makes of it.
        let none = self.agents.len();
        let step = if back { none } else { 1 };
        let next = (self.focus.unwrap_or(none) + step) % (none + 1);
        self.set_focus(Some(next));
    }

    pub fn set_focus(&mut self, focus: Option<usize>) {
        self.focus = focus.filter(|&i| i < self.agents.len());
        for (i, a) in self.agents.iter_mut().enumerate() {
            a.focused = Some(i) == self.focus;
        }
        self.log_scroll = 0;
    }

    pub fn send_agent_to(&mut self, agent_idx: usize, station: Station) {
        self.touch(agent_idx);
        if let Some(agent) = self.agents.get_mut(agent_idx) {
            agent.is_alert = station == Station::ApprovalGate;
            let line = format!("[{}] Walking to {}", agent.name, station.as_str());
            self.walk_agent(agent_idx, station);
            self.push_log(line);
        }
    }

    /// Sends an agent to a station. An agent already there keeps its spot; one arriving
    /// takes the first spot nobody else there holds, so nobody already there moves.
    pub fn walk_agent(&mut self, idx: usize, station: Station) {
        let agent = &self.agents[idx];
        let slot = if agent.station == station {
            agent.slot
        } else {
            let others: Vec<&IsometricAgent> = self
                .agents
                .iter()
                .enumerate()
                .filter(|&(k, _)| k != idx)
                .map(|(_, a)| a)
                .collect();
            crate::studio_renderer::free_slot(others, station)
        };
        self.agents[idx].walk_to_station(station, slot);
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
    pub fn apply_event(&mut self, mut ev: StudioEvent) -> Option<WireDecision> {
        let agent = self.event_agent(ev.agent.as_deref());
        self.apply_event_state(agent, &mut ev);
        let allowed = self.take_request(agent, &mut ev);
        if let Some(idx) = agent {
            self.apply_event_station(idx, &ev, allowed.is_some());
        }
        if let Some(msg) = ev.log {
            self.log_event(agent, msg);
        }
        if allowed.is_some() {
            return allowed;
        }
        self.resolve(ev.resolve?)
    }

    /// Answers the oldest request for an event. A phrase's question is passed over: only you
    /// answer it.
    fn resolve(&mut self, accepted: bool) -> Option<WireDecision> {
        let others = |r: &ApprovalRequest| !matches!(r.kind, RequestKind::Phrase(_));
        let pos = self.approvals.iter().position(others)?;
        self.answer_at(pos, accepted)
    }

    /// The agent an event is about. An id not in the roster joins the office, when it may.
    fn event_agent(&mut self, query: Option<&str>) -> Option<usize> {
        let query = query?;
        let found = self.find_agent_index(query);
        if found.is_some() {
            return found;
        }
        if self.auto_spawn_agents && !query.trim().is_empty() {
            return Some(self.spawn_agent(query.trim()));
        }
        self.push_log(format!("[warn] Unknown agent '{query}' in event"));
        None
    }

    /// What an event says besides where its agent is: its role, a stage, a withdrawn request.
    fn apply_event_state(&mut self, agent: Option<usize>, ev: &mut StudioEvent) {
        if let Some(idx) = agent {
            self.wake(idx, ev);
        }
        if let (Some(idx), Some(role)) = (agent, ev.role.take()) {
            self.agents[idx].role = role;
        }
        if let Some((name, status)) = ev.stage_update.take() {
            self.update_stage(name, status, agent);
        }
        if let Some(id) = ev.request_id.as_deref().filter(|_| ev.withdraw) {
            self.withdraw_approval(id);
        }
    }

    /// Back to work: an agent resting in the Lounge returns to its own station when an event
    /// arrives that doesn't say where to go.
    fn wake(&mut self, idx: usize, ev: &StudioEvent) {
        self.touch(idx);
        let agent = &self.agents[idx];
        let home = agent.home_station;
        let resting = agent.station == Station::Lounge && home != Station::Lounge;
        if resting && ev.station.is_none() && ev.approval.is_none() {
            self.walk_agent(idx, home);
        }
    }

    fn update_stage(&mut self, name: String, status: StageStatus, by: Option<usize>) {
        let known = self
            .pipeline
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(&name));
        match known {
            Some(stage) => {
                stage.status = status;
                stage.by = by.or(stage.by);
            }
            None => self.pipeline.push(PipelineStage { name, status, by }),
        }
    }

    /// Takes an event's approval request in, unless it is waiting already. Returns the
    /// decision when a rule allows it.
    fn take_request(&mut self, agent: Option<usize>, ev: &mut StudioEvent) -> Option<WireDecision> {
        let (summary, branch) = ev.approval.take()?;
        if self.is_queued(ev.request_id.as_deref()) {
            return None;
        }
        if let Some(idx) = agent.filter(|_| branch != "-") {
            self.info[idx].branch = Some(branch.clone());
        }
        let req = ApprovalRequest {
            summary,
            branch,
            agent_idx: agent,
            request_id: ev.request_id.clone(),
            run_id: ev.run_id.clone(),
            // Only a tool the event names: a summary says nothing reliable about it.
            tool: ev.tool.clone(),
            command: ev.command.clone(),
            protected_or_outside: ev.protected_or_outside,
            expires: ev.expires,
            kind: RequestKind::Outside,
            scope: 0,
        };
        self.allow_or_queue(req, ev.station.is_none())
    }

    fn is_queued(&self, request_id: Option<&str>) -> bool {
        let same = |r: &ApprovalRequest| r.request_id.as_deref() == request_id;
        request_id.is_some() && self.approvals.iter().any(same)
    }

    /// Sends an event's agent where the event says. An agent whose request a rule just
    /// `allowed` has nothing to wait for at the gate.
    fn apply_event_station(&mut self, idx: usize, ev: &StudioEvent, allowed: bool) {
        let Some(station) = ev.station else {
            if !allowed {
                let agent = &mut self.agents[idx];
                agent.is_alert = ev.alert.unwrap_or(agent.is_alert);
            }
            return;
        };
        if !(allowed && station == Station::ApprovalGate) {
            self.arrive(idx, station, ev.alert);
        }
        self.log_arrival(idx, station, ev.log.is_none());
    }

    fn arrive(&mut self, idx: usize, station: Station, alert: Option<bool>) {
        self.agents[idx].is_alert = alert.unwrap_or(station == Station::ApprovalGate);
        self.walk_agent(idx, station);
        if station == Station::Lounge {
            self.info[idx].rest_bubble();
        }
    }

    /// `alone`: the event has no log line of its own to say it with.
    fn log_arrival(&mut self, idx: usize, station: Station, alone: bool) {
        if alone {
            let name = &self.agents[idx].name;
            self.push_log(format!("[{name}] -> {}", station.as_str()));
        }
    }

    fn log_event(&mut self, agent: Option<usize>, msg: String) {
        let Some(idx) = agent else {
            return self.push_log(msg);
        };
        if self.agents[idx].station != Station::Lounge {
            self.set_bubble(idx, &msg);
        }
        self.push_log(format!("[{}] {msg}", self.agents[idx].name));
    }

    /// Does what the prompt says, and goes back to the shortcuts. A line that says nothing
    /// Hakoniwa knows runs nothing: it is logged with a hint.
    pub fn submit_command(&mut self) {
        self.typing = false;
        let cmd = self.input.send();
        if cmd.is_empty() {
            return;
        }
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if !COMMANDS.iter().any(|run| run(self, &parts)) {
            self.plain_line(&cmd);
        }
    }

    /// Runs the command a plain line stands for, or logs a hint. Each line is saved once: as
    /// matched when it is a phrase that names no unknown agent, and else as unmatched. That is
    /// settled before anything runs, so neither your answer nor a refusal changes it.
    fn plain_line(&mut self, line: &str) {
        let is_agent = |name: &str| self.is_agent(name);
        match crate::phrases::command_for(line, self.ticket_stage(), is_agent) {
            Some(command) => {
                self.plain_lines.push(self.phrase_to_save(line, &command));
                self.run_phrase(line, command);
            }
            None => {
                let hint = crate::phrases::hint_for(line, self.ticket_stage(), is_agent);
                self.plain_lines.push(PlainLine::no_phrase(line, &hint));
                self.push_log(format!("> {line}"));
                self.push_log(self.say_hint(&hint));
            }
        }
    }

    /// How to save `line`, a phrase that stands for `command`. An agent whose role others
    /// share isn't unknown: the line was understood, and the command asks which one.
    fn phrase_to_save(&self, line: &str, command: &crate::phrases::Command) -> PlainLine {
        let agent = command.agent.as_deref();
        if agent.is_some_and(|name| self.names_nobody(name)) {
            return PlainLine::Unmatched {
                line: line.to_string(),
                reason: Misfit::UnknownAgent,
                commands: Vec::new(),
            };
        }
        PlainLine::Matched {
            phrase: command.phrase.clone(),
        }
    }

    /// What to say about a line that ran nothing.
    fn say_hint(&self, hint: &Hint) -> String {
        match hint {
            Hint::DidYouMean(commands) => format!("Did you mean {}?", commands.join(" or ")),
            Hint::NoText(name) => self.ask_for_text(name),
            Hint::NotUnderstood => {
                "Not understood. Start with @agent to give someone work, or press / for commands."
                    .into()
            }
        }
    }

    /// Asks what the agent `name` should do, or says why there is no such agent.
    fn ask_for_text(&self, name: &str) -> String {
        let ask = |idx: usize| {
            let agent = &self.agents[idx].name;
            format!("What should {agent} do? Add it after @{name}")
        };
        let found = self.resolve_agent(&format!("@{name}"));
        found.map_or_else(|why| why, ask)
    }

    /// An agent's own command (`/tdd #2`, `/tdd #2 @qa`): an agent with a harness gets it as
    /// a prompt; one without walks to its station.
    fn agent_command(&mut self, parts: &[&str]) -> bool {
        let owns = |a: &IsometricAgent| a.command.as_deref() == Some(parts[0]);
        let Some(owner) = self.agents.iter().position(owns) else {
            return false;
        };
        let mention = parts[1..].iter().find(|w| w.starts_with('@'));
        let target = mention.map_or(Ok(owner), |q| self.resolve_agent(q));
        match target {
            Err(msg) => self.push_log(msg),
            Ok(idx) if self.agents[idx].harness.is_some() => {
                let words = parts.iter().filter(|w| Some(*w) != mention);
                let prompt: Vec<&str> = words.copied().collect();
                self.request_run(idx, prompt.join(" "), false);
            }
            Ok(idx) => self.send_agent_to(idx, self.agents[idx].home_station),
        }
        true
    }

    /// `/hk:name` is always Hakoniwa's own command, even when a skill has the same name.
    fn hk_command(&mut self, parts: &[&str]) -> bool {
        let Some(name) = parts[0].strip_prefix("/hk:") else {
            return false;
        };
        let verb = format!("/{name}");
        let mut words = parts.to_vec();
        words[0] = &verb;
        if !self.run_builtin(&words) {
            self.push_log(format!("[warn] {} isn't a Hakoniwa command", parts[0]));
        }
        true
    }

    /// A skill (`/tdd add a parser @dev`) goes to the agent named with `@`, or the one being
    /// inspected. It wins over a built-in of the same name.
    fn skill_command(&mut self, parts: &[&str]) -> bool {
        let name = parts[0].strip_prefix('/');
        let Some(skill) = name.and_then(|n| self.skills.find(n)).cloned() else {
            return false;
        };
        if let Some((target, args)) = self.command_target(parts) {
            self.send_skill(&skill, &args.join(" "), target);
        }
        true
    }

    /// Any other `/x` is the agent's business (a skill Hakoniwa didn't find, or one of the
    /// harness's own commands): send it as typed.
    fn harness_command(&mut self, parts: &[&str]) -> bool {
        if !parts[0].starts_with('/') {
            return false;
        }
        let Some((target, args)) = self.command_target(parts) else {
            return true;
        };
        if self.agents[target].harness.is_some() {
            let prompt = [&parts[..1], &args[..]].concat().join(" ");
            self.request_run(target, prompt, false);
        } else {
            let name = &self.agents[target].name;
            self.push_log(format!(
                "[warn] {name} has no harness to send {} to",
                parts[0]
            ));
        }
        true
    }

    /// A plain phrase (`show mina's diff`) runs the command it stands for, as Hakoniwa's own:
    /// a skill of the same name doesn't get it. One that stops or deletes something, or
    /// starts a pipeline, asks you first. The log teaches the command.
    fn run_phrase(&mut self, line: &str, command: crate::phrases::Command) {
        let words: Vec<&str> = line.split_whitespace().collect();
        self.push_log(format!("> {} → {}", words.join(" "), command.line));
        if command.asks {
            self.ask_to_run(command.line);
        } else {
            self.run_line(&command.line);
        }
    }

    /// The stage that works tickets: the first `per_ticket` one.
    fn ticket_stage(&self) -> Option<&str> {
        let stage = self.stages.iter().find(|stage| stage.per_ticket)?;
        Some(&stage.name)
    }

    /// Runs a line that is one of Hakoniwa's own commands; `false` if it isn't one.
    fn run_line(&mut self, line: &str) -> bool {
        let words: Vec<&str> = line.split_whitespace().collect();
        self.run_builtin(&words)
    }

    /// Asks in the approval bar whether to run `command`, behind the requests that wait
    /// already. There is one such question at a time: a new one replaces the old. A command
    /// about an agent there isn't only gets its warning.
    fn ask_to_run(&mut self, command: String) {
        let mention = command.split(' ').find(|word| word.starts_with('@'));
        if let Some(Err(why)) = mention.map(|name| self.resolve_agent(name)) {
            return self.push_log(why);
        }
        self.withdraw_first(|r| matches!(r.kind, RequestKind::Phrase(_)));
        let summary = format!("Run {command}?");
        let before = match self.approvals.len() {
            0 => String::new(),
            1 => " (1 request comes before it)".into(),
            n => format!(" ({n} requests come before it)"),
        };
        self.push_log_for(None, format!("[GATE] {summary}{before}"));
        self.approvals.push_back(ApprovalRequest {
            summary,
            branch: "-".into(),
            agent_idx: None,
            request_id: None,
            run_id: None,
            tool: None,
            command: None,
            protected_or_outside: false,
            expires: None,
            kind: RequestKind::Phrase(command),
            scope: 0,
        });
    }

    /// Takes back a phrase's question about stopping the pipeline, as that pipeline ended: a
    /// late `Y` must not stop the next one.
    fn withdraw_stop_question(&mut self) {
        let stop = RequestKind::Phrase("/pipeline stop".into());
        self.withdraw_first(|r| r.kind == stop);
    }

    /// The value, or logs why there is none.
    fn or_log<T>(&mut self, found: Result<T, String>) -> Option<T> {
        match found {
            Ok(value) => Some(value),
            Err(msg) => {
                self.push_log(msg);
                None
            }
        }
    }

    /// The agent `query` names (see [`App::resolve_agent`]), or logs why there is none.
    fn named_agent(&mut self, query: &str) -> Option<usize> {
        let found = self.resolve_agent(query);
        self.or_log(found)
    }

    /// Runs a built-in command (`/run`, `/gate`, …); `false` if `parts` isn't one.
    fn run_builtin(&mut self, parts: &[&str]) -> bool {
        let name = parts[0].strip_prefix('/');
        let builtin = BUILTINS.iter().find(|b| Some(b.name) == name);
        builtin.is_some_and(|b| (b.run)(self, &parts[1..]))
    }

    /// `/run` and `/resume`, which continues the agent's last session.
    fn run_command(&mut self, verb: &str, words: &[&str]) -> bool {
        match words {
            [agent_q, prompt @ ..] if !prompt.is_empty() => {
                if let Some(idx) = self.named_agent(agent_q) {
                    self.request_run(idx, prompt.join(" "), verb == "/resume");
                }
            }
            _ => self.push_log(format!("[warn] usage: {verb} @agent <prompt>")),
        }
        true
    }

    fn cancel_command(&mut self, words: &[&str]) -> bool {
        let [agent_q] = words else { return false };
        if let Some(idx) = self.named_agent(agent_q) {
            let agent = self.agents[idx].id.clone();
            self.run_actions
                .push(RunAction::Agent(AgentAction::Cancel { agent }));
        }
        true
    }

    fn move_command(&mut self, words: &[&str]) -> bool {
        let [agent_q, station_q] = words else {
            return false;
        };
        match (self.resolve_agent(agent_q), Station::parse(station_q)) {
            (Ok(idx), Ok(st)) => self.send_agent_to(idx, st),
            (Err(msg), _) => self.push_log(msg),
            (_, Err(e)) => self.push_log(format!("[warn] {e}")),
        }
        true
    }

    fn gate_command(&mut self, words: &[&str]) -> bool {
        let idx = match words {
            [] => Some(self.default_gate_agent()),
            [agent_q] => self.named_agent(agent_q),
            _ => return false,
        };
        if let Some(idx) = idx {
            self.send_agent_to(idx, Station::ApprovalGate);
        }
        true
    }

    /// Who goes to the gate when nobody is named: the second agent, if there is one.
    pub fn default_gate_agent(&self) -> usize {
        usize::from(self.agents.len() > 1)
    }

    fn coffee_command(&mut self, words: &[&str]) -> bool {
        if words.is_empty() {
            self.send_all_to_lounge();
        }
        words.is_empty()
    }

    pub fn send_all_to_lounge(&mut self) {
        for idx in 0..self.agents.len() {
            self.send_agent_to(idx, Station::Lounge);
        }
    }

    fn diff_command(&mut self, words: &[&str]) -> bool {
        match words {
            [] => self.open_diff_for(self.default_inspect_agent()),
            [agent_q] => {
                if let Some(idx) = self.named_agent(agent_q) {
                    self.open_diff_for(Some(idx));
                }
            }
            _ => return false,
        }
        true
    }

    fn output_command(&mut self, words: &[&str]) -> bool {
        let found = match words {
            [] => self
                .default_inspect_agent()
                .ok_or("[warn] No agent to inspect".to_string()),
            [agent_q] => self.resolve_agent(agent_q),
            _ => return false,
        };
        if let Some(idx) = self.or_log(found) {
            self.open_output_for(idx);
        }
        true
    }

    /// Shows the reviews; with an agent named, inspects it first, as the window follows that.
    fn reviews_command(&mut self, words: &[&str]) -> bool {
        match words {
            [] => self.open_list(List::Reviews),
            [agent_q] => {
                if let Some(idx) = self.named_agent(agent_q) {
                    self.set_focus(Some(idx));
                    self.open_list(List::Reviews);
                }
            }
            _ => return false,
        }
        true
    }

    /// Quits, but asks for a second time if that would stop work.
    pub fn ask_to_quit(&mut self) {
        self.should_quit = self.quit_asked || self.work_to_stop().is_none();
        self.quit_asked = true;
    }

    /// What quitting now would stop.
    pub fn work_to_stop(&self) -> Option<String> {
        let busy = |&&(running, queued): &&(bool, usize)| running || queued > 0;
        match (self.run_status.iter().filter(busy).count(), &self.chain) {
            (0, None) => None,
            (0, Some(_)) => Some("the pipeline waits until you start Hakoniwa again".into()),
            (1, _) => Some("an agent is working and will be stopped".into()),
            (n, _) => Some(format!("{n} agents are working and will be stopped")),
        }
    }

    fn quit_command(&mut self, words: &[&str]) -> bool {
        self.should_quit |= words.is_empty();
        words.is_empty()
    }

    fn pipeline_command(&mut self, words: &[&str]) -> bool {
        match words {
            [] => self.pipeline_status(),
            ["stop"] => self.stop_pipeline(),
            ["clean", ..] => self.clean_command(words),
            words => self.start_command(words),
        }
        true
    }

    fn start_command(&mut self, words: &[&str]) {
        match words {
            ["--from", from @ ..] => self.start_from(from),
            // A mistyped flag must not start a chain at its first stage.
            [flag, ..] if flag.starts_with("--") => self.pipeline_log(None, PIPELINE_USAGE.into()),
            input => self.start_pipeline(&input.join(" ")),
        }
    }

    fn clean_command(&mut self, words: &[&str]) {
        let known = CLEAN.iter().find(|(command, _)| *command == words);
        if let Some(&(_, force)) = known {
            return self.clean_worktrees(force);
        }
        // A mistyped flag must not start a chain; `/pipeline clean up the parser` may.
        if words[1].starts_with('-') {
            self.pipeline_log(None, "usage: /pipeline clean [--force]".into())
        } else {
            self.start_pipeline(&words.join(" "));
        }
    }

    /// Who a `/command` goes to: the agent named by its first `@word`, else the inspected
    /// agent. Returns the target and the other words. Logs a warning when there is none.
    fn command_target<'a>(&mut self, parts: &[&'a str]) -> Option<(usize, Vec<&'a str>)> {
        let mut args = parts[1..].to_vec();
        let target = match args.iter().position(|w| w.starts_with('@')) {
            Some(i) => self.resolve_agent(args.remove(i)),
            None => self.focus.ok_or_else(|| {
                format!(
                    "[warn] Who should do {0}? Add @agent ({0} … @dev) or inspect one with Tab",
                    parts[0]
                )
            }),
        };
        Some((self.or_log(target)?, args))
    }

    /// Asks agent `target` to run `skill`, worded the way its harness runs skills.
    fn send_skill(&mut self, skill: &Skill, args: &str, target: usize) {
        let agent = &self.agents[target];
        let name = agent.name.clone();
        let Some(harness) = agent.harness else {
            return self.push_log(format!(
                "[warn] {name} has no harness to run /{}",
                skill.name
            ));
        };
        if !skill.usable_by(harness) {
            return self.push_log(format!(
                "[warn] {name} ({}) can't see /{}; `hakoniwa skills add` installs a skill for Claude, Gemini and Antigravity",
                harness.as_str(),
                skill.name
            ));
        }
        self.request_run(target, skill.prompt_for(harness, args), false);
    }

    /// What the word being typed in the prompt bar could become: a command or skill for the
    /// first word after `/`, an agent or role after `@`. Empty when nothing fits.
    pub fn completions(&self) -> Vec<Completion> {
        let Some((earlier, word)) = self.typed_word() else {
            return Vec::new();
        };
        let first = earlier.trim().is_empty();
        let mut out = self.completions_of(word, first);
        let mut seen = HashSet::new();
        out.retain(|c| seen.insert(c.text.clone()));
        // What is typed already comes first, so that `Tab` keeps `/review` as it is and doesn't
        // make it `/reviews`.
        out.sort_by_key(|c| c.text != word);
        // `/` or `@` alone lists everything; a finished word lists nothing more.
        if matches!(&out[..], [only] if only.text == word) {
            out.clear();
        }
        out
    }

    /// The word that ends at the cursor, after what comes before it. None in a line from the
    /// history, where a list would take over the keys that go through it.
    fn typed_word(&self) -> Option<(&str, &str)> {
        let (before, after) = self.input.around_cursor();
        let ends = after.is_empty() || after.starts_with(char::is_whitespace);
        let word = before.rsplit(char::is_whitespace).next()?;
        let typed = ends && !word.is_empty() && !self.input.is_recalled();
        typed.then(|| (before.strip_suffix(word).unwrap_or(""), word))
    }

    fn completions_of(&self, word: &str, first: bool) -> Vec<Completion> {
        match word.chars().next() {
            Some('/') if first => self.command_completions(word),
            Some('@') => self.agent_completions(word),
            _ => Vec::new(),
        }
    }

    fn command_completions(&self, word: &str) -> Vec<Completion> {
        let builtins = BUILTINS.iter().map(|b| self.builtin_completion(b, word));
        let skills = self.skills.skills.iter().filter(|s| skill_fits(s, word));
        builtins
            .chain(self.agent_commands())
            .filter(|c| starts_with_word(&c.text, word))
            .chain(skills.map(|skill| Completion {
                text: format!("/{}", skill.name),
                detail: skill.description.clone(),
            }))
            .collect()
    }

    fn agent_commands(&self) -> impl Iterator<Item = Completion> {
        self.agents.iter().filter_map(|a| {
            Some(Completion {
                text: a.command.clone()?,
                detail: format!("{}'s command", a.name),
            })
        })
    }

    /// A built-in as `/name`, or as `/hk:name` where that is typed or a skill has its name.
    fn builtin_completion(&self, builtin: &Builtin, word: &str) -> Completion {
        let Builtin {
            name, args, what, ..
        } = builtin;
        let shadowed = self.skills.find(name).is_some();
        let prefix = if shadowed || starts_with_word(word, "/hk:") {
            "/hk:"
        } else {
            "/"
        };
        let detail = if args.is_empty() {
            what.to_string()
        } else {
            format!("{args} · {what}")
        };
        Completion {
            text: format!("{prefix}{name}"),
            detail,
        }
    }

    fn agent_completions(&self, word: &str) -> Vec<Completion> {
        let fits = |name: &str| starts_with_word(&format!("@{name}"), word);
        let ids = self.agents.iter().filter(|a| fits(&a.id) || fits(&a.name));
        let agents = self.agents.iter().enumerate();
        let roles = agents.flat_map(|(i, a)| a.all_roles().map(move |role| (i, role)));
        ids.map(|a| Completion {
            text: format!("@{}", a.id),
            detail: format!("{} · {}", a.name, a.role),
        })
        .chain(
            roles
                .filter(|&(i, role)| fits(role) && self.role_names_one(role, i))
                .map(|(i, role)| Completion {
                    text: format!("@{role}"),
                    detail: format!("role · {}", self.agents[i].name),
                }),
        )
        .collect()
    }

    /// Whether `@role` can be typed and names just agent `idx`: nobody else has it as an id,
    /// a name or a role that a command looks for first.
    fn role_names_one(&self, role: &str, idx: usize) -> bool {
        let plain = |c: char| c.is_alphanumeric() || "-_".contains(c);
        !role.is_empty() && role.chars().all(plain) && self.resolve_agent(role) == Ok(idx)
    }

    /// The highlighted completion, as an index into [`App::completions`].
    pub fn completion_index(&self, count: usize) -> usize {
        self.completion_sel.min(count.saturating_sub(1))
    }

    /// Moves the highlight through the completion list, wrapping around.
    pub fn move_completion(&mut self, delta: isize) {
        let n = self.completions().len();
        if n > 0 {
            let at = self.completion_index(n) as isize;
            self.completion_sel = (at + delta).rem_euclid(n as isize) as usize;
        }
    }

    /// Replaces the word being typed with the highlighted completion. `false` when there
    /// is nothing to complete.
    pub fn accept_completion(&mut self) -> bool {
        let list = self.completions();
        let Some(choice) = list.get(self.completion_index(list.len())) else {
            return false;
        };
        self.edit(|input| input.complete_word(&choice.text));
        true
    }

    pub fn type_char(&mut self, c: char) {
        self.edit(|input| input.insert(c));
    }

    /// Changes the prompt, or moves in it. Its completion list starts from the top again.
    pub fn edit(&mut self, change: impl FnOnce(&mut Prompt)) {
        change(&mut self.input);
        self.completion_sel = 0;
    }

    fn request_run(&mut self, idx: usize, prompt: String, resume: bool) {
        self.request_tagged_run(idx, prompt, resume, None, None, Vec::new());
    }

    fn request_tagged_run(
        &mut self,
        idx: usize,
        prompt: String,
        resume: bool,
        tag: Option<String>,
        folder: Option<PathBuf>,
        env: Vec<(String, String)>,
    ) {
        self.touch(idx);
        let agent = self.agents[idx].id.clone();
        self.run_actions.push(RunAction::Agent(AgentAction::Run {
            agent,
            prompt,
            resume,
            tag,
            folder,
            env,
        }));
    }

    /// The folder agent `idx`'s runs work in: its worktree, or the project.
    fn agent_dir(&self, idx: usize) -> PathBuf {
        match self.info[idx].worktree.as_deref() {
            Some(w) => self.project_dir.join(w),
            None => self.project_dir.clone(),
        }
    }

    /// Whether work was asked for that [`App::take_run_actions`] hasn't handed on yet.
    #[cfg(test)]
    pub fn has_run_actions(&self) -> bool {
        !self.run_actions.is_empty()
    }

    /// Hands the runs asked for so far to the dispatcher.
    pub fn take_run_actions(&mut self) -> Vec<RunAction> {
        std::mem::take(&mut self.run_actions)
    }

    /// Logs what happened to a run, records live output, and updates token/cost telemetry.
    pub fn apply_run_update(&mut self, update: &RunUpdate) {
        match update {
            RunUpdate::Output { agent, line } => self.run_said(agent, line, false),
            RunUpdate::OutputGrew { agent, line } => self.run_said(agent, line, true),
            RunUpdate::Usage { agent, usage } => self.run_used(agent, *usage),
            _ => self.run_moved_on(update),
        }
    }

    /// What a run says it used as it goes.
    fn run_used(&mut self, agent: &str, usage: UsageDelta) {
        if let Some(i) = self.find_agent_index(agent) {
            self.info[i].used(usage, self.agents[i].harness);
        }
    }

    /// A line of a run's live output; `grew` when it is the last one, now longer.
    fn run_said(&mut self, agent: &str, line: &str, grew: bool) {
        let Some(i) = self.find_agent_index(agent) else {
            return;
        };
        self.touch(i);
        let shown = crate::sanitize::display(line);
        // Made safe as a whole each time, as an escape sequence can be cut in two as well.
        match self.info[i].output.back_mut().filter(|_| grew) {
            Some(last) => *last = shown,
            None => {
                self.info[i].push_output(shown);
                self.keep_output_in_view(i);
            }
        }
        if self.agents[i].station != Station::Lounge {
            self.set_bubble(i, line);
        }
    }

    /// Scrolled up in agent `i`'s output: keeps the same lines in view as one arrives below.
    fn keep_output_in_view(&mut self, i: usize) {
        let last = self.info[i].output.len().saturating_sub(1);
        if let Overlay::Output {
            agent_idx,
            scroll,
            follow,
        } = &mut self.overlay
            && *agent_idx == i
        {
            *scroll = if *follow { 0 } else { (*scroll + 1).min(last) };
        }
    }

    /// A run was queued, started or ended.
    fn run_moved_on(&mut self, update: &RunUpdate) {
        let agent = update.agent();
        let idx = self.find_agent_index(agent);
        let name = idx.map_or(agent, |i| &self.agents[i].name).to_string();
        if let Some(i) = idx {
            self.touch(i);
            self.record_run(i, update);
        }
        self.log_run_notes(idx, &name, update);
        if let Some((tag, end)) = tagged_end(update) {
            self.stage_run_ended(tag, end);
        }
        if let RunUpdate::Finished(rec) = update {
            self.drop_requests_of(rec.run_id.as_deref());
        }
    }

    /// Says in the log what became of a run. A review, fix or nit round reply gets a
    /// digest instead of its `✓` line (see [`Self::log_digest`]).
    fn log_run_notes(&mut self, idx: Option<usize>, name: &str, update: &RunUpdate) {
        if self.digested(update) {
            return;
        }
        for note in run_notes(update) {
            self.push_log_for(idx, format!("[{name}] {note}"));
        }
    }

    /// Whether a run that ended well is a review, fix or nit round run of the chain.
    fn digested(&self, update: &RunUpdate) -> bool {
        let RunUpdate::Finished(rec) = update else {
            return false;
        };
        let tag = rec.tag.as_deref().filter(|_| rec.ok);
        let chain = self.chain.as_ref();
        let run = chain.and_then(|c| c.waiting.iter().find(|p| Some(p.tag.as_str()) == tag));
        run.is_some_and(|run| self.run_role(run).0 != RunKind::Work)
    }

    /// Shows a run of agent `i` in the inspector.
    fn record_run(&mut self, i: usize, update: &RunUpdate) {
        match update {
            RunUpdate::Started { prompt, .. } => {
                let info = &mut self.info[i];
                // The worktree exists now (a run creates it); show the branch it is on.
                let branch = info.worktree.as_deref().and_then(crate::gate::git_branch);
                info.branch = branch.or(info.branch.take());
                info.push_output(format!("─── ▶ {} ───", first_line(prompt)));
            }
            RunUpdate::Finished(rec) => self.info[i].run_finished(rec, self.agents[i].harness),
            _ => {}
        }
    }

    /// A run that ended can't be waiting for Y/N any more. Its hook was stopped along with it
    /// (on /cancel or quit) before it could withdraw, so drop what it left.
    fn drop_requests_of(&mut self, run: Option<&str>) {
        let of_run = |r: &&ApprovalRequest| run.is_some() && r.run_id.as_deref() == run;
        let left: Vec<String> = self
            .approvals
            .iter()
            .filter(of_run)
            .filter_map(|r| r.request_id.clone())
            .collect();
        for id in left {
            self.withdraw_approval(&id);
        }
    }

    /// The request Y/N answers now.
    pub fn current_approval(&self) -> Option<&ApprovalRequest> {
        self.approvals.front()
    }

    /// The waiting requests, the current one first.
    pub fn waiting_requests(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.approvals.iter()
    }

    /// How long the request's asker still waits. `None` when it didn't say.
    pub fn time_left(&self, req: &ApprovalRequest) -> Option<Duration> {
        req.expires
            .map(|at| at.saturating_duration_since(self.clock))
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
        self.withdraw_first(|r| r.request_id.as_deref() == Some(request_id));
    }

    /// Takes the request at `pos` out of the queue. The open list of requests scrolls only
    /// when the first one goes: otherwise Y and N still answer the same one, and you may be
    /// reading further down.
    fn remove_request(&mut self, pos: usize) -> Option<ApprovalRequest> {
        let req = self.approvals.remove(pos)?;
        if pos == 0 {
            self.show_first_request();
        }
        Some(req)
    }

    /// Drops the first request that `is_it`, if one waits.
    fn withdraw_first(&mut self, is_it: impl Fn(&ApprovalRequest) -> bool) {
        let Some(pos) = self.approvals.iter().position(is_it) else {
            return;
        };
        let req = self.remove_request(pos).expect("position is in range");
        self.push_log_for(req.agent_idx, format!("[GATE] withdrawn: {}", req.summary));
        if let Some(idx) = req.agent_idx.filter(|&i| !self.waiting_at_gate(i))
            && idx < self.agents.len()
        {
            self.agents[idx].is_alert = false;
            let home = self.agents[idx].home_station;
            self.walk_agent(idx, home);
        }
    }

    // -----------------------------------------------------------------------
    // /pipeline: run the configured stages in turn
    // -----------------------------------------------------------------------

    /// The chain's state when it changed since the last call (`Some(None)`: it ended), for
    /// saving to disk.
    pub fn take_chain_change(&mut self) -> Option<Option<PipelineState>> {
        std::mem::take(&mut self.chain_changed).then(|| self.chain.clone())
    }

    /// What happened in pipelines since the last call, in order, for `metrics.jsonl`.
    pub fn take_pipeline_events(&mut self) -> Vec<Entry> {
        std::mem::take(&mut self.pipeline_events)
    }

    /// The plain lines typed since the last call, in order, for `matched.jsonl` and
    /// `unmatched.jsonl`.
    pub fn take_plain_lines(&mut self) -> Vec<PlainLine> {
        std::mem::take(&mut self.plain_lines)
    }

    /// Records `event` for the running chain, unless it was saved before chains had an id.
    fn record_event(&mut self, event: Event) {
        if let Some(pipeline) = self.chain.as_ref().and_then(|c| c.id) {
            self.pipeline_events.push(Entry { pipeline, event });
        }
    }

    fn pipeline_log(&mut self, agent: Option<usize>, msg: String) {
        self.push_log_for(agent, format!("[Pipeline] {msg}"));
    }

    fn set_stage_status(&mut self, i: usize, status: StageStatus) {
        if let Some(stage) = self.pipeline.get_mut(i) {
            stage.status = status;
            // `/pipeline` knows who works on it, whatever an event said before.
            stage.by = None;
        }
    }

    /// Who to show beside stage `i` of [`App::pipeline`]: the agents `/pipeline` has at work
    /// on it, else the one whose event reported it, else those it is assigned to. A role that
    /// names nobody is left out here; `/pipeline` says so when it starts.
    pub fn stage_people(&self, i: usize) -> Vec<usize> {
        let mut people = self.at_work_on(i);
        if people.is_empty() {
            let by = self.pipeline.get(i).and_then(|s| s.by);
            people = by.map_or_else(|| self.assigned_to(i), |by| vec![by]);
        }
        let mut seen = HashSet::new();
        people.retain(|&who| seen.insert(who));
        people
    }

    fn at_work_on(&self, i: usize) -> Vec<usize> {
        let chain = self.chain.iter().filter(|c| c.stage == i);
        let runs = chain.flat_map(|c| &c.waiting);
        runs.filter_map(|run| self.find_agent_index(&run.agent))
            .collect()
    }

    fn assigned_to(&self, i: usize) -> Vec<usize> {
        let entries = self.stages.get(i).map(|stage| self.led_to_by(stage));
        let entries = entries.into_iter().flatten();
        entries.flat_map(|(_, agents)| agents).collect()
    }

    /// Each entry of a stage's `role`, and who it leads to, whether or not the stage could
    /// start with them.
    fn led_to_by<'a>(&self, stage: &'a PipelineStageConfig) -> Vec<(&'a String, Vec<usize>)> {
        let one = stage.role.iter();
        let one = one.map(|who| (who, self.agent_called(who).into_iter().collect()));
        let team = self.team();
        let pool = stage.pool.iter();
        one.chain(pool.map(|who| (who, team::led_to(who, &team))))
            .collect()
    }

    /// The agents as the config describes them.
    fn team(&self) -> Vec<Member<'_>> {
        let agents = self.agents.iter();
        agents.map(IsometricAgent::as_member).collect()
    }

    /// The stage the chain is on.
    fn stage(&self) -> Option<&PipelineStageConfig> {
        self.chain.as_ref().map(|c| &self.stages[c.stage])
    }

    /// Whether the current stage's work goes to reviewers.
    fn reviewed(&self) -> bool {
        self.stage().is_some_and(PipelineStageConfig::reviewed)
    }

    /// The current stage's agent, when it has one.
    fn chain_agent(&self) -> Option<usize> {
        self.stage_agent(self.chain.as_ref()?.stage).ok()
    }

    /// Ticket `n` of the current stage.
    fn ticket(&self, n: u64) -> Option<&TicketRun> {
        self.chain.as_ref()?.ticket(n)
    }

    /// Whether a ticket of the current stage failed.
    fn some_failed(&self) -> bool {
        let tickets = self.chain.iter().flat_map(|c| c.tickets.iter().flatten());
        tickets.into_iter().any(|t| t.failed.is_some())
    }

    /// How the current stage goes through its work; `None` without a chain.
    fn flow(&self) -> Option<Flow> {
        self.chain.as_ref()?.tickets.as_ref()?;
        let stage = self.stage()?;
        if stage.parallel() {
            Some(Flow::Pool)
        } else {
            stage.ship.then_some(Flow::InTurn)
        }
    }

    /// The agent a stage names. Like [`App::resolve_agent`], but by the `role` in the config,
    /// so a label from an event never changes who works or reviews. The reason is in a form to
    /// go on a sentence with.
    fn agent_called(&self, query: &str) -> Result<usize, String> {
        self.resolve_by(query, |a| &a.configured_role)
            .map_err(|e| e.trim_start_matches("[warn] ").to_string())
    }

    /// The role in `query`, when the config gives it to several agents, so that it names none
    /// of them. It is read as [`App::agent_called`] reads it, and comes back [`bare`], to be
    /// suggested in another form.
    fn shared_role<'a>(&self, query: &'a str) -> Option<&'a str> {
        let role = bare(query);
        let agents = self.agents_with_role(role, |a| &a.configured_role);
        (agents.len() > 1).then_some(role)
    }

    /// Who stands for stage `i`: its one agent or the first of its pool, or why there is none.
    fn stage_agent(&self, i: usize) -> Result<usize, String> {
        let workers = self.stage_workers(i)?;
        let first = workers.first().copied();
        first.ok_or_else(|| format!("stage {} has no role", self.stages[i].name))
    }

    /// Who may work stage `i`'s tickets: its pool, or its one agent. A stage without a `role`
    /// has nobody.
    fn stage_workers(&self, i: usize) -> Result<Vec<usize>, String> {
        let stage = &self.stages[i];
        let workers = match &stage.role {
            Some(role) => self.lone_worker(stage, role).map(|idx| vec![idx]),
            None => team::expand(&stage.pool, &self.team()),
        };
        workers.map_err(|why| format!("stage {}: {why}", stage.name))
    }

    /// The one agent of a stage whose `role` isn't a list.
    fn lone_worker(&self, stage: &PipelineStageConfig, role: &str) -> Result<usize, String> {
        let idx = self.agent_called(role).map_err(|why| {
            // Only a stage that works tickets can have a list.
            let shared = self.shared_role(role).filter(|_| stage.per_ticket);
            match shared {
                Some(role) => format!("{why}, or all with role = [\"{role}\"]"),
                None => why,
            }
        })?;
        let agent = &self.agents[idx];
        if agent.harness.is_none() {
            return Err(format!("{} has no harness to run it", agent.name));
        }
        Ok(idx)
    }

    /// Whether the current stage works its tickets in parallel (a pool or `max_parallel`).
    fn parallel(&self) -> bool {
        self.chain
            .as_ref()
            .is_some_and(|c| self.stages[c.stage].parallel())
    }

    /// Where the total the header shows stands against `[studio] budget_usd`. Once that is
    /// spent, no new ticket or fix round starts.
    fn budget_state(&self) -> BudgetState {
        self.total_usage().against(self.budget_usd)
    }

    /// Whether the budget is spent, whatever it leaves out.
    fn budget_spent(&self) -> bool {
        self.budget_state() != BudgetState::NotSpent
    }

    /// Whether the stages from `first` on can run: each has an agent for its work, its fixed
    /// reviewers, and agents for its review slots.
    pub(crate) fn check_stages(&self, first: usize) -> Result<(), String> {
        if self.stages.is_empty() {
            return Err(
                "no stages: add [[pipeline]] entries with a role to hakoniwa.toml (see docs/cookbook.md)"
                    .into(),
            );
        }
        (first..self.stages.len()).try_for_each(|i| self.check_stage(i))
    }

    fn check_stage(&self, i: usize) -> Result<(), String> {
        self.stage_agent(i)?;
        let stage = &self.stages[i];
        let mut reviewers = stage.reviewers.iter();
        reviewers.try_for_each(|r| self.check_reviewer(&stage.name, r))?;
        self.check_slots(i)
    }

    /// Whether stage `i`'s review slots can be filled whoever of its agents does the work.
    fn check_slots(&self, i: usize) -> Result<(), String> {
        let stage = &self.stages[i];
        let fixed = self.fixed_reviewers(stage)?;
        self.stage_workers(i)?.into_iter().try_for_each(|author| {
            let filled = self.fill_slots(stage, &[author], &fixed);
            filled.map(drop).map_err(|role| {
                format!(
                    "stage {}: when {} does the work, nobody is left to review it as {role}",
                    stage.name, self.agents[author].name
                )
            })
        })
    }

    /// The agents who always review a stage's work, in the order of its `reviewers`.
    fn fixed_reviewers(&self, stage: &PipelineStageConfig) -> Result<Vec<usize>, String> {
        let reviewers = stage.reviewers.iter();
        reviewers.map(|r| self.agent_called(r)).collect()
    }

    /// Who fills a stage's review slots for work by `authors`, next to its `fixed` reviewers
    /// (see [`team::fill_slots`]), or the role nobody is left for. The least busy are those
    /// with the fewest of the pipeline's runs.
    fn fill_slots<'a>(
        &self,
        stage: &'a PipelineStageConfig,
        authors: &[usize],
        fixed: &[usize],
    ) -> Result<Vec<usize>, &'a str> {
        let taken = [authors, fixed].concat();
        let roles: Vec<&str> = stage.review_slots.iter().map(|s| s.role.as_str()).collect();
        team::fill_slots(&roles, &self.team(), &taken, |i| self.load(i))
    }

    /// How many of the pipeline's runs agent `idx` has that haven't ended.
    fn load(&self, idx: usize) -> usize {
        let chain = self.chain.as_ref();
        chain.map_or(0, |c| c.load(&self.agents[idx].id))
    }

    fn check_reviewer(&self, stage: &str, reviewer: &str) -> Result<(), String> {
        let idx = self.agent_called(reviewer).map_err(|e| {
            let slot = self.shared_role(reviewer).map_or_else(String::new, |role| {
                format!(", or have one picked with {{ role = \"{role}\" }}")
            });
            format!("stage {stage} reviewer: {e}{slot}")
        })?;
        let agent = &self.agents[idx];
        if agent.harness.is_none() {
            return Err(format!(
                "stage {stage}: reviewer {} has no harness",
                agent.name
            ));
        }
        Ok(())
    }

    /// The running pipeline's review threads, stage by stage: those of the stages it finished,
    /// then the current one's.
    pub fn review_threads(&self) -> Vec<StageThreads> {
        let Some(chain) = &self.chain else {
            return self.ended_threads.clone();
        };
        let mut stages = chain.archive.clone();
        let threads = chain.threads();
        if !threads.is_empty() {
            stages.push(StageThreads {
                stage: self.stages[chain.stage].name.clone(),
                threads,
            });
        }
        stages
    }

    /// The review threads the inspected agent has a part in, or all of them, in the order of
    /// the stages and their tickets.
    pub fn reviews(&self) -> Vec<ReviewThread> {
        let finished = self.chain.as_ref().map_or(usize::MAX, |c| c.archive.len());
        let stages = self.review_threads().into_iter().enumerate();
        let threads = stages.flat_map(|(i, stage)| {
            let threads = stage.threads.into_iter();
            threads.map(move |t| self.review_thread(&stage.stage, t, i >= finished))
        });
        let who = self.focus.map(|i| &self.agents[i]);
        threads
            .filter(|t| who.is_none_or(|a| t.involves(&a.id, &a.name)))
            .collect()
    }

    /// The review threads that `req` asks you about, each cut to what you decide from: all of
    /// the stage's at its gate, the held ones where the reviews didn't settle. Any other
    /// request isn't about reviews.
    pub fn reviews_to_decide(&self, req: &ApprovalRequest) -> Vec<ReviewThread> {
        let Some(chain) = self
            .chain
            .as_ref()
            .filter(|_| req.kind == RequestKind::Pipeline)
        else {
            return Vec::new();
        };
        let asked_about: fn(&Thread) -> bool = match chain.phase {
            Phase::Gate => |_| true,
            Phase::Hold if self.integration_asking().is_none() => |t| t.review.held.is_some(),
            _ => |_| false,
        };
        let stage = &self.stages[chain.stage].name;
        let threads = chain.threads().into_iter().filter(asked_about);
        threads
            .map(|t| self.review_thread(stage, t.cut_to_decision(), true))
            .collect()
    }

    /// `thread` of the stage `stage`, which is the running one when `live`.
    fn review_thread(&self, stage: &str, thread: Thread, live: bool) -> ReviewThread {
        let ticket = thread.ticket.as_ref().map(|t| t.number);
        let configured = self.stages.iter().find(|s| s.name == stage);
        let now = || self.worker(ticket).ok().filter(|_| live);
        let worker = thread.worker().cloned();
        ReviewThread {
            stage: stage.to_string(),
            max_rounds: configured.map(|s| s.max_fix_rounds),
            standing: thread.standing(live),
            worker: worker.or_else(|| now().map(|i| self.speaker(&self.agents[i].id))),
            busy: if live {
                self.busy_on(ticket)
            } else {
                Vec::new()
            },
            thread,
        }
    }

    /// Who reviews, fixes or answers the nits of a piece of the current stage's work now, or
    /// will once its worktree is ready.
    fn busy_on(&self, ticket: Option<u64>) -> Vec<Speaker> {
        let chain = self.chain.iter();
        chain
            .flat_map(|c| c.waiting.iter().chain(&c.parked))
            .filter(|run| {
                let (kind, about) = self.run_role(run);
                kind != RunKind::Work && about == ticket
            })
            .map(|run| self.speaker(&run.agent))
            .collect()
    }

    /// The agent with this id, as review threads name it.
    fn speaker(&self, id: &str) -> Speaker {
        let idx = self.find_agent_index(id);
        Speaker {
            id: Some(id.to_string()),
            name: idx.map_or(id, |i| &self.agents[i].name).to_string(),
        }
    }

    /// `/pipeline --from <stage> <what to do>`: skips the stages before the one named.
    fn start_from(&mut self, words: &[&str]) {
        let names: Vec<&str> = self.stages.iter().map(|s| s.name.as_str()).collect();
        let why = match crate::pipeline::first_stage(&names, words) {
            Ok((first, input)) => return self.start_pipeline_at(first, &input),
            // Why there are no stages says more than that this isn't one.
            Err(_) if names.is_empty() => return self.start_pipeline(""),
            Err(NoStart::NoGoal) => PIPELINE_USAGE.to_string(),
            Err(NoStart::Unknown(name)) => format!(
                "can't start: no stage '{name}'; the stages are {}",
                names.join(", ")
            ),
        };
        self.pipeline_log(None, why);
    }

    pub fn start_pipeline(&mut self, input: &str) {
        self.start_pipeline_at(0, input);
    }

    /// Starts a chain at stage `first`. The stages before it don't run, so they needn't be
    /// able to.
    fn start_pipeline_at(&mut self, first: usize, input: &str) {
        if let Err(why) = self.can_start(first) {
            return self.pipeline_log(None, why);
        }
        match self.plans_dir() {
            Some(dir) => self.start_after_plans(dir, first, input),
            None => self.launch_pipeline(first, input),
        }
    }

    /// Whether a chain can start at stage `first` now, or why not.
    fn can_start(&self, first: usize) -> Result<(), String> {
        if let Some(chain) = &self.chain {
            let name = &self.stages[chain.stage].name;
            return Err(format!("already running ({name}); /pipeline stop first"));
        }
        if self.starting.is_some() {
            return Err("already starting; /pipeline stop first".into());
        }
        self.check_stages(first)
            .map_err(|why| format!("can't start: {why}"))
    }

    /// The folder of local tickets as a full path, when tickets are local.
    fn plans_dir(&self) -> Option<PathBuf> {
        let dir = self.plans.as_ref()?;
        Some(self.project_dir.join(dir))
    }

    /// Asks for the plans' folder first: no agent may work, and no folder be got ready for one,
    /// while git could still take the plans along.
    fn start_after_plans(&mut self, dir: PathBuf, first: usize, input: &str) {
        let tag = format!("plans:{}", self.new_pipeline_id());
        self.starting = Some(Starting {
            tag: tag.clone(),
            first,
            input: input.to_string(),
        });
        let project = self.project_dir.clone();
        self.run_actions
            .push(RunAction::Ticket(TicketAction::ReadyPlans {
                tag,
                project,
                dir,
            }));
    }

    /// The plans' folder is ready, so the pipeline starts; or it can't be, so none does.
    pub fn apply_plans_ready(&mut self, tag: &str, answer: Result<(), String>) {
        let Some(starting) = self.starting.take_if(|s| s.tag == tag) else {
            return; // stopped meanwhile
        };
        match answer {
            Ok(()) => self.launch_pipeline(starting.first, &starting.input),
            Err(why) => {
                self.pipeline_log(None, format!("can't start: {why}"));
                self.withdraw_stop_question();
            }
        }
    }

    fn launch_pipeline(&mut self, first: usize, input: &str) {
        for i in 0..self.stages.len() {
            self.set_stage_status(i, StageStatus::Pending);
        }
        self.log_start(first, input);
        self.chain = Some(PipelineState {
            id: Some(self.new_pipeline_id()),
            ..PipelineState::starting_at(first, input)
        });
        self.ended_threads.clear();
        self.record_start();
        self.begin_stage();
    }

    /// A pipeline's id: the time now, or one more than the last id, where that is later. So
    /// two started in one millisecond differ, also after the clock was set back.
    fn new_pipeline_id(&mut self) -> u64 {
        self.last_pipeline = self.unix_time.max(self.last_pipeline + 1);
        self.last_pipeline
    }

    fn record_start(&mut self) {
        let Some(chain) = &self.chain else { return };
        let started = Event::Started {
            input: chain.input.clone(),
            from: self.stages[chain.first].name.clone(),
            stages: self.stages.iter().map(|s| self.stage_setup(s)).collect(),
        };
        self.record_event(started);
    }

    /// `stage` as `metrics.jsonl` describes it. An agent goes by its id, as it does in a run.
    /// One that isn't there, on a stage that is skipped, goes by what the config calls it.
    fn stage_setup(&self, stage: &PipelineStageConfig) -> StageSetup {
        let id = |idx: usize| self.agents[idx].id.clone();
        let reviewer = |who: &String| self.agent_called(who).map_or_else(|_| who.clone(), id);
        let mut seen = HashSet::new();
        let agents = self
            .led_to_by(stage)
            .into_iter()
            .flat_map(|(who, agents)| match agents[..] {
                [] => vec![who.clone()],
                _ => agents.into_iter().map(id).collect(),
            })
            .filter(|agent| seen.insert(agent.clone()))
            .collect();
        StageSetup {
            name: stage.name.clone(),
            agents,
            reviewers: stage.reviewers.iter().map(reviewer).collect(),
            review_roles: stage.review_slots.iter().map(|s| s.role.clone()).collect(),
            max_fix_rounds: stage.max_fix_rounds,
            nit_round: stage.nit_round,
            per_ticket: stage.per_ticket,
            ship: stage.ship,
        }
    }

    fn log_start(&mut self, first: usize, input: &str) {
        let n = self.stages.len() - first;
        let at = match first {
            0 => String::new(),
            _ => format!(" at {}", self.stages[first].name),
        };
        self.pipeline_log(None, format!("started{at} ({n} stages): {}", input.trim()));
    }

    /// Picks up a chain saved before a restart, at the step it was on.
    pub fn resume_pipeline(&mut self, mut state: PipelineState) {
        self.last_pipeline = self.last_pipeline.max(state.id.unwrap_or(0));
        if state.stage >= self.stages.len() {
            return self.pipeline_log(
                None,
                "the saved chain doesn't fit the configured stages; dropped it".into(),
            );
        }
        self.mark_stages(state.first, state.stage);
        let name = self.stages[state.stage].name.clone();
        self.pipeline_log(None, format!("resuming at {name}"));
        let stopped = state.take_runs();
        let phase = state.phase;
        self.chain = Some(state);
        self.chain_changed = true;
        self.resume_phase(phase, stopped);
    }

    /// Shows each stage of a chain that started at `first` and is now at `current`.
    fn mark_stages(&mut self, first: usize, current: usize) {
        for i in 0..self.stages.len() {
            self.set_stage_status(i, status_in_chain(i, first, current));
        }
    }

    /// `stopped` are the runs that were out when Hakoniwa stopped: they stopped with it.
    fn resume_phase(&mut self, phase: Phase, stopped: Vec<Pending>) {
        match phase {
            Phase::Main | Phase::Review => self.resume_work(stopped),
            Phase::Gate
            | Phase::Hold
            | Phase::Unlisted
            | Phase::Unlabelled
            | Phase::Unshipped
            | Phase::Exited => self.ask_again(phase),
            Phase::Integrate => self.resume_integration(),
        }
        self.ask_about_exited_run();
    }

    /// Puts the question the chain waited on back in the approval bar.
    fn ask_again(&mut self, phase: Phase) {
        if let Some(a) = GATE_ANSWERS.iter().find(|a| a.phase == phase) {
            (a.ask)(self);
        }
    }

    fn resume_work(&mut self, stopped: Vec<Pending>) {
        let asking = self.chain.as_ref().map(PipelineState::asking);
        if asking == Some(Phase::Main) && stopped.is_empty() {
            return self.resume_stage();
        }
        let started = stopped.into_iter().try_for_each(|r| self.run_again(r));
        match started {
            // Then the tickets not started yet, up to the caps.
            Ok(()) => self.fill_pool(),
            Err(why) => self.fail_stage(why),
        }
    }

    /// Goes on with a stage that had no run out.
    fn resume_stage(&mut self) {
        match self.flow() {
            Some(Flow::InTurn) => self.resume_shipping(),
            Some(Flow::Pool) => {
                self.fill_pool();
                self.check_settled();
            }
            None => self.begin_stage(),
        }
    }

    /// The git work that was out is asked for again; a ship step is safe to repeat.
    fn resume_shipping(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.shipping = None;
        if chain.default_branch.is_none() {
            chain.tickets = None;
            return self.begin_stage();
        }
        self.continue_tickets()
    }

    fn resume_integration(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        if chain.integration.as_ref().is_some_and(|i| i.sha.is_some()) {
            // Integrated already, and its pull requests were opening: go on with those. To
            // integrate again could conflict with what moved since, or ask you twice.
            chain.shipping = None;
            self.after_integration()
        } else {
            // Integrating starts again from the base, so it is safe to repeat.
            self.start_integration()
        }
    }

    /// Starts a run again that stopped when Hakoniwa did.
    fn run_again(&mut self, run: Pending) -> Result<(), String> {
        let (kind, ticket) = self.run_role(&run);
        if self.ticket_worktrees() && ticket.is_some() {
            // Its worktree is checked first.
            self.park(Pending {
                kind: Some(kind),
                ticket,
                ..run
            });
            return Ok(());
        }
        let idx = self.agent_called(&run.agent)?;
        let env = self.ticket_env(ticket);
        let tag = self.dispatch_stage_run(idx, run.prompt, kind, ticket, run.folder, env);
        // A ticket's own run gets a new tag; the ticket follows it.
        if kind == RunKind::Work {
            self.set_ticket_tag(ticket, tag);
        }
        Ok(())
    }

    fn set_ticket_tag(&mut self, ticket: Option<u64>, tag: Option<String>) {
        if let Some(t) = self.ticket_mut(ticket) {
            t.tag = tag;
        }
    }

    /// Starts the current stage's own run, or lists the tickets it works.
    fn begin_stage(&mut self) {
        let Some(chain) = &self.chain else { return };
        let i = chain.stage;
        let idx = match self.stage_agent(i) {
            Ok(idx) => idx,
            Err(why) => return self.fail_stage(why),
        };
        let stage = self.stages[i].clone();
        self.set_stage_status(i, StageStatus::Active);
        let name = self.agents[idx].name.clone();
        self.pipeline_log(Some(idx), format!("{} → {name}", stage.name));
        let station = stage.station.unwrap_or(self.agents[idx].home_station);
        self.send_agent_to(idx, station);
        self.clear_work(stage.per_ticket);
        if stage.per_ticket {
            self.list_tickets(idx, &stage.name);
        } else {
            self.run_stage(idx, &stage.name);
        }
    }

    fn clear_work(&mut self, per_ticket: bool) {
        if let Some(chain) = &mut self.chain {
            chain.begin_stage(per_ticket);
            self.chain_changed = true;
        }
    }

    /// The tickets are listed as the stage starts, so ones an earlier stage just filed are in.
    fn list_tickets(&mut self, idx: usize, stage: &str) {
        let Some(chain) = &mut self.chain else { return };
        let tag = chain.next_tag();
        chain.listing = Some(tag.clone());
        let input = chain.input.clone();
        let local = self.plans_dir().map(|dir| crate::plans::Query {
            project: self.project_dir.clone(),
            dir,
            input: input.clone(),
            stage: stage.to_string(),
        });
        // `#67` is an issue, which names nothing among local tickets.
        let named = match local {
            Some(_) => BTreeSet::new(),
            None => crate::issues::named_issues(&input),
        };
        self.run_actions.push(RunAction::Ticket(TicketAction::List {
            tag,
            forge: self.forge,
            named,
            local,
        }));
        let label = crate::tickets::READY_LABEL;
        self.pipeline_log(Some(idx), format!("{stage}: listing {label} tickets"));
    }

    fn run_stage(&mut self, idx: usize, stage: &str) {
        let Some(chain) = &self.chain else { return };
        let prompt = self.stage_prompt_for(idx, &chain.input) + &self.plans_note(None);
        // After a parallel stage, in the worktree where its tickets were merged together.
        let (folder, env) = self.integration_place().unzip();
        if let Some(path) = &folder {
            let shown = self.shown_path(path);
            self.pipeline_log(
                Some(idx),
                format!("{stage}: working in the integration worktree {shown}"),
            );
        }
        let env = env.unwrap_or_default();
        self.dispatch_stage_run(idx, prompt, RunKind::Work, None, folder, env);
    }

    /// The current stage's prompt for agent `idx`, on `ticket`.
    fn ticket_prompt_for(&self, idx: usize, ticket: &Ticket) -> String {
        let prompt = self.stage_prompt_for(idx, &ticket.heading());
        prompt + &crate::plans::prompt_note(self.forge, self.plans_dir().as_deref(), Some(ticket))
    }

    /// What a prompt about a piece of the stage's work says about local tickets; nothing when
    /// there are none.
    fn plans_note(&self, ticket: Option<u64>) -> String {
        let ticket = ticket.and_then(|n| self.ticket(n)).map(|t| &t.ticket);
        crate::plans::prompt_note(self.forge, self.plans_dir().as_deref(), ticket)
    }

    /// The current stage's prompt for agent `idx`, on `input`.
    fn stage_prompt_for(&self, idx: usize, input: &str) -> String {
        let Some(chain) = &self.chain else {
            return String::new();
        };
        let i = chain.stage;
        let harness = self.agents[idx].harness.expect("checked by stage_agent");
        let previous = i.checked_sub(1).map(|p| {
            (
                self.stages[p].name.as_str(),
                chain.outputs.get(p).map_or("", String::as_str),
            )
        });
        crate::pipeline::stage_prompt(&self.skills, &self.stages[i], harness, input, previous)
    }

    /// The ticket list a `per_ticket` stage asked for, tagged as it was asked.
    pub fn apply_ticket_list(&mut self, tag: &str, list: Result<TicketList, String>) {
        let Some(chain) = &mut self.chain else { return };
        if chain.listing.as_deref() != Some(tag) {
            return; // for a chain that stopped, or a stage that moved on
        }
        chain.listing = None;
        self.chain_changed = true;
        match list {
            Ok(tickets) => self.work_listed(tickets),
            Err(e) => self.not_listed(&e),
        }
    }

    fn not_listed(&mut self, error: &str) {
        // `gh` says it all in the first line. Which file is wrong, and how, takes more, as may
        // `glab`'s message, which can come below a heading.
        let why = match (&self.plans, self.forge) {
            (None, Forge::Github) => first_line(error).to_string(),
            _ => on_one_line(error),
        };
        self.ask_about_list(format!("couldn't list tickets: {why}"));
    }

    fn work_listed(&mut self, list: TicketList) {
        if let Err(why) = self.take_tickets(list) {
            self.fail_stage(why);
        }
    }

    /// Asks you what to do about a ticket list that was no use, saying `why`.
    fn ask_about_list(&mut self, why: String) {
        if let Some(chain) = &mut self.chain {
            chain.list_error = Some(why);
        }
        self.ask_to_list_again();
    }

    /// A ticket list that was no use waits for you: what stops `gh` or `glab` often passes (a
    /// rate limit, no network), and ending the chain would throw away what the stages before it
    /// did. Your Y lists again, your N fails the stage.
    fn ask_to_list_again(&mut self) {
        let stage = self.unit_label(None);
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Unlisted;
        self.chain_changed = true;
        let why = chain.list_failure();
        self.ask_at_gate(format!("Pipeline: {stage} {why}. Try again?"));
    }

    /// Your N on listing the tickets again.
    fn give_up_listing(&mut self) {
        let Some(chain) = &self.chain else { return };
        self.fail_stage(chain.list_failure());
    }

    /// Your Y (or `[A]`, once) on the unlabelled tickets: every waiting ticket is worked.
    fn work_unlabelled_anyway(&mut self) {
        let waiting = self.take_awaiting();
        self.work_chosen(waiting);
    }

    /// Your N on the unlabelled tickets: they are left out, so only the labelled ones are
    /// worked, or the stage fails when none is labelled.
    fn leave_out_unlabelled(&mut self) {
        let (left_out, ready): (Vec<Ticket>, Vec<Ticket>) =
            self.take_awaiting().into_iter().partition(|t| t.unlabelled);
        let label = crate::tickets::READY_LABEL;
        if ready.is_empty() {
            let headings: Vec<String> = left_out.iter().map(Ticket::heading).collect();
            return self.fail_stage(format!("not labelled {label}: {}", headings.join(", ")));
        }
        let stage = self.unit_label(None);
        for t in &left_out {
            let heading = t.heading();
            self.pipeline_log(
                None,
                format!("{stage}: left out {heading}, not labelled {label}"),
            );
        }
        self.work_chosen(ready);
    }

    /// Ends the question: the chain is back at the stage's own work, and gets the tickets that
    /// waited for your answer.
    fn take_awaiting(&mut self) -> Vec<Ticket> {
        let Some(chain) = &mut self.chain else {
            return Vec::new();
        };
        chain.phase = Phase::Main;
        self.chain_changed = true;
        std::mem::take(&mut chain.awaiting)
    }

    /// Works the `tickets` you chose from those of the issues the chain's input names. One whose
    /// blocker you left out can't start; when none can, the stage fails.
    fn work_chosen(&mut self, tickets: Vec<Ticket>) {
        let idx = match self.worker(None) {
            Ok(idx) => idx,
            Err(why) => return self.fail_stage(why),
        };
        let whose = format!(" for {}", self.named_for(&tickets));
        let decided = crate::guards::startable(tickets, self.tickets_stack());
        if decided.tickets.is_empty() {
            return self.fail_stage(reasons(&decided.skips));
        }
        self.warn_of(&decided.skips);
        self.work_tickets(idx, decided.tickets, &whose);
    }

    /// What the chosen `tickets` are for: their feature, or the issues the input names.
    fn named_for(&self, tickets: &[Ticket]) -> String {
        if let Some(feature) = feature_of(tickets) {
            return feature.to_string();
        }
        let input = self.chain.as_ref().map_or("", |c| c.input.as_str());
        let named: Vec<u64> = crate::issues::named_issues(input).into_iter().collect();
        crate::pipeline::ticket_list(&named)
    }

    /// Works the tickets the chain is about: those of the issues its input names, or all of
    /// them when it names none. When it names some and none can be worked, it asks you,
    /// giving the skipped issues' reasons: neither another issue's ticket nor nothing at all
    /// is what you asked for. When some it named aren't labelled `ready-for-agent`, it asks
    /// you whether to work them before starting any. A ticket with an open blocker isn't
    /// worked (see [`crate::guards::startable`]).
    fn take_tickets(&mut self, list: TicketList) -> Result<(), String> {
        let idx = self.worker(None)?;
        if self.plans.is_some() {
            self.take_local_tickets(idx, list);
            return Ok(());
        }
        let input = self.chain.as_ref().map_or("", |c| c.input.as_str());
        let named = crate::issues::named_issues(input);
        let mut tickets = crate::pipeline::choose_tickets(list.tickets, &named);
        tickets.sort_by_key(|t| t.number);
        tickets.dedup_by_key(|t| t.number);
        let mut decided = crate::guards::startable(tickets, self.tickets_stack());
        if named.is_empty() {
            self.work_backlog(idx, decided);
        } else {
            // A parent named with its child is worked through the child: no warning for it.
            let covered = |s: &Skip| decided.tickets.iter().any(|t| t.belongs_to(s.number));
            let uncovered = list.skips.into_iter().filter(|s| !covered(s));
            decided.skips.extend(uncovered);
            decided.skips.sort_by_key(|s| s.number);
            let named: Vec<u64> = named.into_iter().collect();
            self.work_named(idx, decided, &crate::pipeline::ticket_list(&named));
        }
        Ok(())
    }

    /// Works the local tickets [`crate::plans`] chose, in the order it gave them: blockers
    /// first. As with issues, it asks you when the input named a feature or tickets and none
    /// can be worked, and before it works one that isn't marked ready.
    fn take_local_tickets(&mut self, idx: usize, list: TicketList) {
        let stage = self.unit_label(None);
        for why in &list.unread {
            self.pipeline_log(None, format!("[warn] {stage}: passed over: {why}"));
        }
        let mut decided = crate::guards::startable(list.tickets, self.tickets_stack());
        decided.skips.extend(list.skips);
        decided.skips.sort_by_key(|s| s.number);
        match list.about {
            Some(about) => self.work_named(idx, decided, &about),
            None => self.work_backlog(idx, decided),
        }
    }

    /// Whether each of the stage's tickets starts from the work of those before it: in its
    /// agent's one folder, or from the last one's branch when it ships them in turn.
    fn tickets_stack(&self) -> bool {
        self.stage()
            .is_some_and(|s| !s.parallel() && (s.ship || self.worktrees.is_none()))
    }

    /// Works the whole backlog's tickets that can start. With none, the stage is done.
    fn work_backlog(&mut self, idx: usize, decided: Decision) {
        if !decided.tickets.is_empty() {
            self.warn_of(&decided.skips);
            let whose = feature_of(&decided.tickets).map_or(String::new(), |f| format!(" for {f}"));
            return self.work_tickets(idx, decided.tickets, &whose);
        }
        let label = crate::tickets::READY_LABEL;
        let none = match decided.skips.as_slice() {
            [] => format!("no {label} tickets"),
            skips => format!("no {label} tickets to start: {}", reasons(skips)),
        };
        let stage = self.unit_label(None);
        self.pipeline_log(Some(idx), format!("{stage}: {none}"));
        self.nothing_to_do(none);
    }

    fn warn_of(&mut self, skips: &[Skip]) {
        let stage = self.unit_label(None);
        for skip in skips {
            self.pipeline_log(None, format!("[warn] {stage}: {}", skip.reason));
        }
    }

    /// Goes on with the tickets `decided` for `all` that the input named: it warns of each one
    /// skipped, then works them, or first asks you when some of them aren't labelled.
    fn work_named(&mut self, idx: usize, decided: Decision, all: &str) {
        let Decision { tickets, skips } = decided;
        if tickets.is_empty() {
            let reasons = match skips.as_slice() {
                [] => format!("no {} tickets", crate::tickets::READY_LABEL),
                skips => reasons(skips),
            };
            return self.ask_about_list(format!("found nothing to work for {all}: {reasons}"));
        }
        self.warn_of(&skips);
        if tickets.iter().any(|t| t.unlabelled) {
            return self.ask_about_unlabelled(tickets);
        }
        self.work_tickets(idx, tickets, &format!(" for {all}"));
    }

    /// Keeps the chosen `tickets` waiting while it asks whether to work the unlabelled ones.
    fn ask_about_unlabelled(&mut self, tickets: Vec<Ticket>) {
        if let Some(chain) = &mut self.chain {
            chain.awaiting = tickets;
        }
        self.ask_to_work_unlabelled();
    }

    /// Asks whether to work the waiting tickets that aren't labelled. Only you answer it: an
    /// agent's permission mode or an Always Allow rule never covers a pipeline gate.
    fn ask_to_work_unlabelled(&mut self) {
        let stage = self.unit_label(None);
        let stacks = self.tickets_stack();
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Unlabelled;
        self.chain_changed = true;
        let (unlabelled, ready): (Vec<Ticket>, Vec<Ticket>) =
            chain.awaiting.iter().cloned().partition(|t| t.unlabelled);
        // Your N also leaves out what the unlabelled ones block.
        let left = crate::guards::startable(ready, stacks).tickets;
        let question = crate::pipeline::unlabelled_question(&unlabelled, &left);
        self.ask_at_gate(format!("Pipeline: {stage}: {question}"));
    }

    /// Starts on `tickets`; `whose` says in the log which issues they are for.
    fn work_tickets(&mut self, idx: usize, tickets: Vec<Ticket>, whose: &str) {
        let stage = self.unit_label(None);
        if let Some(unknown) = crate::guards::unknown_blockers(&tickets) {
            self.pipeline_log(None, format!("[warn] {stage}: {unknown}"));
        }
        let count = tickets_counted(&tickets, whose);
        self.pipeline_log(Some(idx), format!("{stage}: {count}"));
        self.start_tickets(idx, tickets);
    }

    fn nothing_to_do(&mut self, why: String) {
        if let Some(chain) = &mut self.chain {
            chain.tickets = Some(Vec::new());
            chain.result = Some(why);
        }
        self.check_settled();
    }

    fn start_tickets(&mut self, idx: usize, tickets: Vec<Ticket>) {
        let Some(chain) = &mut self.chain else { return };
        chain.tickets = Some(tickets.iter().cloned().map(TicketRun::new).collect());
        match self.flow() {
            Some(Flow::Pool) => {
                self.fill_pool();
                // With the budget already spent, none started: ask you at once.
                self.check_settled();
            }
            Some(Flow::InTurn) => self.start_shipping(idx),
            None => {
                for ticket in &tickets {
                    let prompt = self.ticket_prompt_for(idx, ticket);
                    self.start_ticket(idx, ticket, prompt);
                }
            }
        }
    }

    /// One ticket at a time, each to its pull request.
    fn start_shipping(&mut self, idx: usize) {
        if self.worktrees.is_some() {
            // Each in its own worktree: the agent's folder isn't touched.
            return self.continue_tickets();
        }
        let agent = self.agents[idx].id.clone();
        let name = self.agents[idx].name.clone();
        let stage = self.unit_label(None);
        // The folder is got ready first.
        let Some(chain) = &mut self.chain else { return };
        let tag = chain.next_tag();
        chain.shipping = Some(tag.clone());
        self.run_actions
            .push(RunAction::Ticket(TicketAction::Prepare { tag, agent }));
        self.pipeline_log(
            Some(idx),
            format!("{stage}: getting {name}'s folder ready (up-to-date default branch)"),
        );
    }

    /// Starts agent `idx` on a ticket.
    fn start_ticket(&mut self, idx: usize, ticket: &Ticket, prompt: String) {
        let tag = self.start_ticket_work(idx, prompt, ticket.number);
        if tag.is_some() {
            let name = self.agents[idx].name.clone();
            self.pipeline_log(Some(idx), format!("{} → {name}", ticket.heading()));
        }
        self.set_ticket_tag(Some(ticket.number), tag);
    }

    /// Starts a run for the chain and returns its tag. `folder` is where it runs, when not
    /// in agent `idx`'s own folder; it is saved with the run, so a restart runs it there too.
    fn dispatch_stage_run(
        &mut self,
        idx: usize,
        prompt: String,
        kind: RunKind,
        ticket: Option<u64>,
        folder: Option<PathBuf>,
        env: Vec<(String, String)>,
    ) -> Option<String> {
        let agent = self.agents[idx].id.clone();
        let review = self.review_of(ticket);
        let round = review.map_or(1, |r| r.round_of(kind));
        let review_role = review
            .filter(|_| kind == RunKind::Review)
            .and_then(|r| r.role_of(&agent))
            .map(String::from);
        let chain = self.chain.as_mut()?;
        let tag = chain.next_tag();
        let run = Event::Run {
            tag: tag.clone(),
            stage: self.stages[chain.stage].name.clone(),
            ticket,
            agent: agent.clone(),
            run_kind: kind,
            round,
            review_role,
        };
        chain.waiting.push(Pending {
            tag: tag.clone(),
            agent,
            prompt: prompt.clone(),
            kind: Some(kind),
            ticket,
            folder: folder.clone(),
            exited: None,
        });
        self.chain_changed = true;
        self.record_event(run);
        self.request_tagged_run(idx, prompt, false, Some(tag.clone()), folder, env);
        Some(tag)
    }

    /// The env a ticket's runs get: its own, with `[worktrees]`; else none.
    fn ticket_env(&self, ticket: Option<u64>) -> Vec<(String, String)> {
        let n = match ticket {
            Some(n) => n,
            None => {
                return self
                    .integration_place()
                    .map(|(_, env)| env)
                    .unwrap_or_default();
            }
        };
        self.chain
            .iter()
            .flat_map(|c| c.tickets.iter().flatten())
            .find(|t| t.ticket.number == n)
            .map(|t| t.env.clone().into_iter().collect())
            .unwrap_or_default()
    }

    /// Where a piece of the current stage's work was done, so its reviews and fixes run
    /// there: the ticket's own worktree, or else the stage agent's folder. `None` when the
    /// stage has no agent to say.
    fn work_folder(&self, ticket: Option<u64>) -> Option<PathBuf> {
        let chain = self.chain.as_ref()?;
        let own = ticket.and_then(|n| {
            chain
                .tickets
                .iter()
                .flatten()
                .find(|t| t.ticket.number == n)
                .and_then(|t| t.worktree.clone())
        });
        own.or_else(|| {
            ticket
                .is_none()
                .then(|| self.integration_place().map(|(p, _)| p))
                .flatten()
        })
        .or_else(|| {
            self.stage_agent(chain.stage)
                .ok()
                .map(|idx| self.agent_dir(idx))
        })
    }

    /// Where a stage that doesn't work tickets runs after a parallel stage integrated: the
    /// integration worktree, with its env.
    fn integration_place(&self) -> Option<(PathBuf, Vec<(String, String)>)> {
        self.stage().filter(|stage| !stage.per_ticket)?;
        let integration = self.chain.as_ref()?.integration.as_ref();
        let ig = integration.filter(|ig| ig.sha.is_some())?;
        let env = ig.env.clone().into_iter().collect();
        ig.worktree.clone().map(|path| (path, env))
    }

    /// Once a parallel stage's tickets settled: merges the ones done, in ticket order, in the
    /// integration worktree, then runs `[worktrees] test` there. Each time starts again from
    /// the base, leaving out the tickets you chose to go on without.
    fn start_integration(&mut self) {
        let Some(wt) = self.worktrees.clone() else {
            return self.finish_stage();
        };
        let Some(chain) = &mut self.chain else { return };
        let i = chain.stage;
        let stage = self.stages[i].name.clone();
        let mut ig = chain.integration.take().unwrap_or_default();
        let tickets: Vec<(u64, PathBuf)> = chain
            .tickets
            .iter()
            .flatten()
            .filter(|t| t.failed.is_none() && t.result.is_some())
            .filter(|t| !ig.skipped.contains(&t.ticket.number))
            .filter_map(|t| Some((t.ticket.number, t.worktree.clone()?)))
            .collect();
        ig.tag = None;
        ig.conflict = None;
        ig.test = None;
        ig.sha = None;
        ig.merged.clear();
        if tickets.is_empty() {
            chain.integration = Some(ig).filter(|ig| !ig.skipped.is_empty());
            chain.phase = Phase::Main;
            chain.result = Some(chain.tickets_result(self.forge));
            self.chain_changed = true;
            self.pipeline_log(None, format!("{stage}: no tickets to integrate"));
            return self.finish_stage();
        }
        let path = self.project_dir.join(&wt.dir).join("integration");
        let numbers: Vec<u64> = tickets.iter().map(|(n, _)| *n).collect();
        let (list, feature) = (chain.labels_of(&numbers), chain.feature().map(String::from));
        let held: Vec<u32> = chain
            .tickets
            .iter()
            .flatten()
            .filter_map(|t| t.slot)
            .collect();
        let slot = ig.slot.unwrap_or_else(|| {
            (0..)
                .find(|s| !held.contains(s) && !chain.busy_slots.contains(s))
                .unwrap_or(0)
        });
        let saved = (ig.setup_completed && !ig.env.is_empty())
            .then(|| ig.env.clone().into_iter().collect::<Vec<_>>());
        let Some(env) = saved
            .or_else(|| crate::worktrees::integration_env(&wt, &self.project_dir, slot, &path))
        else {
            return self.fail_stage(format!(
                "integration: no free block of ports: slot {slot} would go past port 65535 \
                 (see worktrees.port_base and port_block)"
            ));
        };
        let tag = chain.next_tag();
        let probe = (!ig.setup_completed)
            .then(|| crate::worktrees::slot_ports(&wt, slot).map(|p| (p, wt.port_block)))
            .flatten();
        ig.tag = Some(tag.clone());
        ig.slot = Some(slot);
        ig.env = env.iter().cloned().collect();
        let request = crate::worktrees::IntegrateRequest {
            worktree: crate::worktrees::WorktreeRequest {
                project: self.project_dir.clone(),
                ticket: 0,
                feature,
                path: path.clone(),
                base: crate::worktrees::Base::Default { or_head: true },
                copy: wt.copy,
                setup: wt.setup,
                setup_completed: ig.setup_completed,
                teardown: wt.teardown,
                env,
                probe,
                branch: Some(crate::worktrees::INTEGRATION_BRANCH.into()),
            },
            tickets: tickets.clone(),
            test: wt.test,
        };
        chain.integration = Some(ig);
        chain.phase = Phase::Integrate;
        self.chain_changed = true;
        self.run_actions
            .push(RunAction::Worktree(WorktreeAction::Integrate {
                tag,
                request,
            }));
        self.pipeline_log(
            None,
            format!(
                "{stage}: integrating {list} in {} (slot {slot})",
                self.shown_path(&path)
            ),
        );
    }

    /// How integrating went: the stage goes on, or holds for you on a conflict or a failed
    /// suite.
    fn integration_done(&mut self, tag: &str, answer: Result<Integrated, Failure>) {
        let integration = self.chain.as_mut().and_then(|c| c.integration.as_mut());
        let Some(ig) = integration.filter(|ig| ig.tag.as_deref() == Some(tag)) else {
            return; // for a chain that stopped meanwhile
        };
        ig.tag = None;
        self.chain_changed = true;
        match answer {
            Ok(done) => self.integrated(done),
            Err(Failure::PortBusy(port)) => self.integrate_on_next_slot(port),
            Err(Failure::Error(e)) => {
                self.fail_stage(format!("couldn't integrate: {}", first_line(&e)))
            }
        }
    }

    fn integrate_on_next_slot(&mut self, port: u16) {
        let stage = self.unit_label(None);
        let Some(chain) = &mut self.chain else { return };
        let slot = chain.integration.as_mut().and_then(|ig| ig.slot.take());
        chain.busy_slots.extend(slot);
        let busy = port_in_use(port, slot);
        self.pipeline_log(
            None,
            format!("{stage}: {busy}; integrating on the next slot"),
        );
        self.start_integration();
    }

    fn integrated(&mut self, done: Integrated) {
        let stage = self.unit_label(None);
        self.record_event(Event::integrated(stage.clone(), &done));
        let Some(chain) = &mut self.chain else { return };
        let Some(ig) = &mut chain.integration else {
            return;
        };
        ig.worktree = Some(done.ready.path.clone());
        ig.setup_completed = true;
        ig.merged = done.merged;
        ig.test = suite_outcome(done.test, done.conflict.is_some());
        ig.conflict = done.conflict;
        ig.sha = Some(done.sha.clone());
        let needs_you = ig.needs_you();
        chain.learn_default_branch(&done.ready);
        self.log_worktree_notes(None, "integration", &done.ready);
        if needs_you {
            return self.open_hold();
        }
        let short = &done.sha[..done.sha.len().min(12)];
        self.pipeline_log(None, format!("{stage}: integrated at {short}"));
        self.after_integration();
    }

    /// What was done to get a worktree ready for `what`, if anything.
    fn log_worktree_notes(&mut self, agent: Option<usize>, what: &str, ready: &Ready) {
        if !ready.notes.is_empty() {
            let shown = self.shown_path(&ready.path);
            let notes = ready.notes.join("; ");
            self.pipeline_log(agent, format!("{what}: {shown} {notes}"));
        }
    }

    /// The integration passed (or you went on past its failed suite). With `ship`, each
    /// integrated ticket's pull request opens, one at a time, in merge order; without, their
    /// worktrees go (their work is on their branches and in the integration worktree).
    fn after_integration(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        // Your Y on a failed suite comes from its hold, which is answered now.
        chain.phase = Phase::Integrate;
        self.chain_changed = true;
        if self.stages[chain.stage].ship {
            return self.ship_next_integrated();
        }
        let merged = chain
            .integration
            .as_ref()
            .map_or(Vec::new(), |ig| ig.merged.clone());
        for n in merged {
            self.remove_ticket_worktree(n);
        }
        self.integrated_stage_done();
    }

    /// Ends a parallel stage once its integration is done. Your Y on a failed suite was its
    /// gate already.
    fn integrated_stage_done(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Main;
        chain.result = Some(chain.tickets_result(self.forge));
        self.chain_changed = true;
        if chain
            .integration
            .as_ref()
            .is_some_and(|ig| ig.test_failed())
        {
            self.record_output();
            return self.advance();
        }
        self.finish_stage();
    }

    /// The next integrated ticket without a pull request, in merge order.
    fn next_to_ship(&self) -> Option<TicketRun> {
        let chain = self.chain.as_ref()?;
        let ig = chain.integration.as_ref()?;
        ig.merged.iter().find_map(|n| {
            chain
                .tickets
                .iter()
                .flatten()
                .find(|t| t.ticket.number == *n && t.pr.is_none())
                .cloned()
        })
    }

    /// Opens the next integrated ticket's pull request, into the default branch: they don't
    /// stack, since they started together. Once all are open, the stage ends.
    fn ship_next_integrated(&mut self) {
        let Some(t) = self.next_to_ship() else {
            return self.integrated_stage_done();
        };
        let stage_agent = self
            .chain
            .as_ref()
            .and_then(|c| self.stage_agent(c.stage).ok());
        let idx = t
            .agent
            .as_deref()
            .and_then(|a| self.find_agent_index(a))
            .or(stage_agent);
        let agent = idx.map_or_else(String::new, |i| self.agents[i].id.clone());
        let Some(chain) = &self.chain else { return };
        let Some(ig) = chain.integration.clone() else {
            return;
        };
        let Some(base_branch) = chain.default_branch.clone() else {
            return self.fail_stage(format!(
                "can't open the {}s: origin's default branch isn't known; run \
                 git remote set-head origin --auto",
                self.forge.request()
            ));
        };
        let why = self.reason_of(&t);
        let body = crate::pipeline::integrated_pr_body(self.forge, &t, &chain.input, &why, &ig);
        let request = self.ship_request(&t, &body, &why, &base_branch);
        let Some(chain) = &mut self.chain else { return };
        let tag = chain.next_tag();
        chain.shipping = Some(tag.clone());
        self.chain_changed = true;
        self.run_actions.push(RunAction::Ticket(TicketAction::Ship {
            tag,
            agent,
            request,
            folder: t.worktree.clone(),
        }));
        self.log_missing_why(idx, &t, &why);
        self.pipeline_log(
            idx,
            format!(
                "{}: opening its {} into {base_branch}",
                t.ticket.heading(),
                self.forge.request()
            ),
        );
    }

    /// Tears down and removes ticket `n`'s worktree, now that it is done with.
    fn remove_ticket_worktree(&mut self, n: u64) {
        let Some(path) = self
            .chain
            .iter()
            .flat_map(|c| c.tickets.iter().flatten())
            .find(|t| t.ticket.number == n)
            .and_then(|t| t.worktree.clone())
        else {
            return;
        };
        let removal = crate::worktrees::Removal {
            project: self.project_dir.clone(),
            path,
            teardown: self.worktrees.as_ref().and_then(|w| w.teardown.clone()),
            env: self.ticket_env(Some(n)),
            force: false,
        };
        if let Some(chain) = &mut self.chain {
            let tag = chain.next_tag();
            self.run_actions
                .push(RunAction::Worktree(WorktreeAction::Remove { tag, removal }));
        }
    }

    /// `/pipeline clean`: removes every Hakoniwa worktree, when no chain runs.
    fn clean_worktrees(&mut self, force: bool) {
        if let Some(chain) = &self.chain {
            let name = self.stages[chain.stage].name.clone();
            return self.pipeline_log(
                None,
                format!("can't clean while the chain runs ({name}); /pipeline stop first"),
            );
        }
        let Some(wt) = &self.worktrees else {
            return self.pipeline_log(
                None,
                "nothing to clean: hakoniwa.toml has no [worktrees] section".into(),
            );
        };
        let request = crate::worktrees::CleanRequest {
            project: self.project_dir.clone(),
            dir: wt.dir.clone(),
            teardown: wt.teardown.clone(),
            force,
        };
        let shown = wt.dir.display().to_string();
        self.run_actions
            .push(RunAction::Worktree(WorktreeAction::Clean {
                tag: "pipeline-clean".into(),
                request,
            }));
        let how = if force { ", --force" } else { "" };
        self.pipeline_log(
            None,
            format!("cleaning the worktrees under {shown} (teardown first{how}; branches stay)"),
        );
    }

    /// Whether the current stage works each ticket in a worktree of its own.
    fn ticket_worktrees(&self) -> bool {
        self.worktrees.is_some()
            && self
                .chain
                .as_ref()
                .is_some_and(|c| self.stages[c.stage].per_ticket)
    }

    /// On a parallel stage: starts the next tickets, in order, while a pool agent is free and
    /// fewer than the stage's `max_parallel` are in flight. Once the budget is spent, none.
    fn fill_pool(&mut self) {
        loop {
            match self.next_in_pool() {
                Ok(Some((idx, ticket))) => self.assign(idx, &ticket),
                Ok(None) => return,
                Err(why) => return self.fail_stage(why),
            }
        }
    }

    /// The next ticket to start and the agent for it, when both can.
    fn next_in_pool(&self) -> Result<Option<(usize, Ticket)>, String> {
        let (Some(chain), Some(ticket)) = (&self.chain, self.next_ticket()) else {
            return Ok(None);
        };
        let pool = self.stage_workers(chain.stage)?;
        if !self.has_room(pool.len()) {
            return Ok(None);
        }
        let worker = |agent: usize| {
            let id = &self.agents[agent].id;
            Worker {
                agent,
                on_ticket: chain.is_working(id),
                load: chain.load(id),
            }
        };
        let pool: Vec<Worker> = pool.into_iter().map(worker).collect();
        Ok(team::next_worker(&pool).map(|idx| (idx, ticket.clone())))
    }

    /// Whether another ticket may be in flight on a parallel stage worked by `workers` agents.
    fn has_room(&self, workers: usize) -> bool {
        self.pool()
            .is_some_and(|(stage, tickets)| in_flight(stage, tickets) < stage.ticket_limit(workers))
    }

    /// The parallel stage the chain is on, and its tickets once they are listed.
    fn pool(&self) -> Option<(&PipelineStageConfig, &[TicketRun])> {
        let stage = self.stage().filter(|s| s.parallel())?;
        Some((stage, self.chain.as_ref()?.tickets.as_ref()?))
    }

    /// The next ticket a pool may start. Once the budget is spent, what is out finishes, and
    /// the rest wait for you once it has.
    fn next_ticket(&self) -> Option<&Ticket> {
        let (_, tickets) = self.pool()?;
        if self.budget_spent() {
            return None;
        }
        let next = tickets.iter().find(|t| t.untouched());
        next.map(|t| &t.ticket)
    }

    fn assign(&mut self, idx: usize, ticket: &Ticket) {
        let id = self.agents[idx].id.clone();
        if let Some(t) = self.ticket_mut(Some(ticket.number)) {
            t.agent = Some(id);
        }
        self.chain_changed = true;
        let prompt = self.ticket_prompt_for(idx, ticket);
        self.start_ticket_work(idx, prompt, ticket.number);
    }

    /// On a parallel stage: takes ticket `n` out of the stage, for `why`, and lets the
    /// others go on. Its worktree and branch stay, to look at.
    fn fail_ticket(&mut self, n: u64, why: String) {
        let Some(chain) = &mut self.chain else { return };
        chain.parked.retain(|p| p.ticket != Some(n));
        let Some(t) = chain
            .tickets
            .iter_mut()
            .flatten()
            .find(|t| t.ticket.number == n)
        else {
            return;
        };
        t.tag = None;
        t.preparing = None;
        t.failed = Some(why.clone());
        let heading = t.ticket.heading();
        self.chain_changed = true;
        let agent = self
            .chain
            .as_ref()
            .and_then(|c| self.stage_agent(c.stage).ok());
        self.push_log_for(agent, format!("[warn] [Pipeline] {heading} failed: {why}"));
        self.fill_pool();
        self.check_settled();
    }

    /// Starts a ticket's work run: at once, or, with `[worktrees]`, once its worktree is
    /// ready. Returns the run's tag when it started.
    fn start_ticket_work(&mut self, idx: usize, prompt: String, ticket: u64) -> Option<String> {
        if !self.ticket_worktrees() {
            return self.dispatch_stage_run(
                idx,
                prompt,
                RunKind::Work,
                Some(ticket),
                None,
                Vec::new(),
            );
        }
        let agent = self.agents[idx].id.clone();
        self.park(Pending {
            tag: String::new(),
            agent,
            prompt,
            kind: Some(RunKind::Work),
            ticket: Some(ticket),
            folder: None,
            exited: None,
        });
        None
    }

    /// Keeps `run` until its ticket's worktree is ready, and asks for that once.
    fn park(&mut self, run: Pending) {
        let Some(n) = run.ticket else { return };
        let Some(chain) = &mut self.chain else { return };
        chain.parked.push(run);
        self.chain_changed = true;
        let preparing = chain
            .tickets
            .iter()
            .flatten()
            .any(|t| t.ticket.number == n && t.preparing.is_some());
        if !preparing {
            self.prepare_worktree(n);
        }
    }

    /// Asks the shell to get ticket `n`'s worktree ready.
    fn prepare_worktree(&mut self, n: u64) {
        let Some(wt) = self.worktrees.clone() else {
            return;
        };
        let Some(slot) = self.chain.as_ref().and_then(|c| c.slot_for(n)) else {
            return;
        };
        let Some(unit) = self.ticket(n).map(|t| t.ticket.name().unit()) else {
            return;
        };
        let path = self.project_dir.join(&wt.dir).join(unit);
        match self.worktree_env(&wt, n, slot, &path) {
            Some(env) => self.request_worktree(wt, n, slot, path, env),
            None => self.no_ports(n, slot),
        }
    }

    /// The env for ticket `n`'s worktree. One already set up keeps the env its services
    /// started with, even if hakoniwa.toml changed since.
    fn worktree_env(
        &self,
        wt: &WorktreesConfig,
        n: u64,
        slot: u32,
        path: &Path,
    ) -> Option<Vec<(String, String)>> {
        let t = self.ticket(n)?;
        if t.setup_completed && !t.env.is_empty() {
            return Some(t.env.clone().into_iter().collect());
        }
        crate::worktrees::ticket_env(wt, &self.project_dir, t.ticket.name(), slot, path)
    }

    fn no_ports(&mut self, n: u64, slot: u32) {
        let why = format!("no free block of ports: slot {slot} would go past port 65535");
        if self.parallel() {
            return self.fail_ticket(n, why);
        }
        let heading = self.unit_label(Some(n));
        self.fail_stage(format!(
            "{heading}: {why} (see worktrees.port_base and port_block)"
        ));
    }

    /// Where a ticket's branch starts. A serial ship stage's tickets stack, each on the one
    /// before's branch; parallel ones all start from the default branch.
    fn worktree_base(&self) -> Base {
        let before = self.chain.as_ref().and_then(PipelineState::last_shipped);
        let stage = self.stage();
        before
            .filter(|_| stage.is_some_and(PipelineStageConfig::ships_in_turn))
            .and_then(|t| t.branch.clone())
            .map_or(
                Base::Default {
                    or_head: !stage.is_some_and(|s| s.ship),
                },
                Base::Branch,
            )
    }

    fn request_worktree(
        &mut self,
        wt: WorktreesConfig,
        n: u64,
        slot: u32,
        path: PathBuf,
        env: Vec<(String, String)>,
    ) {
        let base = self.worktree_base();
        let Some(chain) = &mut self.chain else { return };
        let tag = chain.next_tag();
        let Some(t) = chain.ticket_mut(n) else {
            return;
        };
        t.preparing = Some(tag.clone());
        t.slot = Some(slot);
        t.env = env.iter().cloned().collect();
        let heading = t.ticket.heading();
        // Until setup is done, nothing of ours can be on its ports: check nothing else is.
        let probe = (!t.setup_completed)
            .then(|| crate::worktrees::slot_ports(&wt, slot).map(|p| (p, wt.port_block)))
            .flatten();
        let request = crate::worktrees::WorktreeRequest {
            project: self.project_dir.clone(),
            ticket: n,
            feature: t.ticket.name().feature.map(String::from),
            path: path.clone(),
            base,
            copy: wt.copy,
            setup: wt.setup,
            setup_completed: t.setup_completed,
            teardown: wt.teardown,
            env,
            probe,
            branch: None,
        };
        self.chain_changed = true;
        self.run_actions
            .push(RunAction::Worktree(WorktreeAction::Prepare {
                tag,
                request,
            }));
        let shown = self.shown_path(&path);
        self.pipeline_log(
            self.chain_agent(),
            format!("{heading}: getting its worktree ready ({shown}, slot {slot})"),
        );
    }

    /// `path` as the log shows it: relative to the project when inside it.
    fn shown_path(&self, path: &std::path::Path) -> String {
        path.strip_prefix(&self.project_dir)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    /// What the worktree worker did, tagged as it was asked.
    pub fn apply_worktree_answer(&mut self, tag: &str, answer: WorktreeAnswer) {
        match answer {
            WorktreeAnswer::Ready(r) => self.worktree_ready(tag, r),
            WorktreeAnswer::Integrated(r) => self.integration_done(tag, r),
            WorktreeAnswer::Removed(r) => self.worktree_removed(r),
            WorktreeAnswer::Cleaned(r) => self.cleaned(r),
        }
    }

    /// A shipped ticket's worktree is gone, or was kept.
    fn worktree_removed(&mut self, answer: Result<PathBuf, String>) {
        let agent = self.chain_agent();
        let path = match answer {
            Ok(path) => path,
            Err(e) => return self.push_log_for(agent, format!("[warn] {}", first_line(&e))),
        };
        // Gone, with what ran in it: its slot is free for the next ticket.
        if let Some(t) = self.find_ticket_mut(|t| t.worktree.as_ref() == Some(&path)) {
            t.slot = None;
            self.chain_changed = true;
        }
        let shown = self.shown_path(&path);
        self.pipeline_log(agent, format!("removed its worktree {shown}"));
    }

    fn find_ticket_mut(&mut self, wanted: impl Fn(&TicketRun) -> bool) -> Option<&mut TicketRun> {
        let mut tickets = self.chain.as_mut()?.tickets.iter_mut().flatten();
        tickets.find(|t| wanted(t))
    }

    /// A ticket's worktree is ready (its parked runs start in it), or couldn't be made (the
    /// stage or the ticket fails; the worktree is kept to look at).
    fn worktree_ready(&mut self, tag: &str, answer: Result<Ready, Failure>) {
        let Some(t) = self.find_ticket_mut(|t| t.preparing.as_deref() == Some(tag)) else {
            return; // for a chain that stopped meanwhile
        };
        t.preparing = None;
        let ticket = t.ticket.clone();
        self.chain_changed = true;
        match answer {
            Ok(ready) => self.start_parked(&ticket, ready),
            Err(Failure::PortBusy(port)) => self.prepare_on_next_slot(&ticket, port),
            Err(Failure::Error(e)) => self.no_worktree(&ticket, &e),
        }
    }

    fn no_worktree(&mut self, ticket: &Ticket, e: &str) {
        let why = format!("couldn't get its worktree ready: {}", first_line(e));
        if self.parallel() {
            self.fail_ticket(ticket.number, why);
        } else {
            self.fail_stage(format!("{}: {why}", ticket.heading()));
        }
    }

    /// Something else listens on a port of the ticket's slot: keep off that slot and try the
    /// next.
    fn prepare_on_next_slot(&mut self, ticket: &Ticket, port: u16) {
        let slot = self
            .ticket_mut(Some(ticket.number))
            .and_then(|t| t.slot.take());
        if let Some(chain) = &mut self.chain {
            chain.busy_slots.extend(slot);
        }
        let (heading, busy) = (ticket.heading(), port_in_use(port, slot));
        self.pipeline_log(
            self.chain_agent(),
            format!("{heading}: {busy}; trying the next slot"),
        );
        self.prepare_worktree(ticket.number);
    }

    fn start_parked(&mut self, ticket: &Ticket, ready: Ready) {
        let agent = self.chain_agent();
        let Some(chain) = &mut self.chain else { return };
        if let Some(t) = chain.ticket_mut(ticket.number) {
            t.worktree = Some(ready.path.clone());
            t.setup_completed = true;
        }
        chain.learn_default_branch(&ready);
        let runs = chain.take_parked(ticket.number);
        self.log_worktree_notes(agent, &ticket.heading(), &ready);
        let mut runs = runs.into_iter();
        if let Err(why) = runs.try_for_each(|r| self.run_in_worktree(r, ticket, &ready.path)) {
            self.fail_stage(why);
        }
    }

    fn run_in_worktree(&mut self, run: Pending, ticket: &Ticket, at: &Path) -> Result<(), String> {
        let n = Some(ticket.number);
        let kind = run.kind.unwrap_or(RunKind::Work);
        let idx = self.agent_called(&run.agent)?;
        let env = self.ticket_env(n);
        let tag = self.dispatch_stage_run(idx, run.prompt, kind, n, Some(at.to_path_buf()), env);
        if kind == RunKind::Work {
            let name = self.agents[idx].name.clone();
            self.set_ticket_tag(n, tag);
            self.pipeline_log(Some(idx), format!("{} → {name}", ticket.heading()));
        }
        Ok(())
    }

    /// What `/pipeline clean` did.
    fn cleaned(&mut self, answer: Result<Cleaned, String>) {
        let done = match answer {
            Ok(done) => done,
            Err(e) => {
                return self.push_log_for(
                    None,
                    format!("[warn] [Pipeline] couldn't clean: {}", first_line(&e)),
                );
            }
        };
        let removed: Vec<String> = done.removed.iter().map(|p| self.shown_path(p)).collect();
        self.pipeline_log(None, format!("clean: {}", removed_note(&removed)));
        for why in done.warnings.iter().chain(&done.kept) {
            self.push_log_for(
                None,
                format!("[warn] [Pipeline] clean: {}", first_line(why)),
            );
        }
        if !done.kept.is_empty() {
            self.pipeline_log(
                None,
                "/pipeline clean --force removes them anyway; what isn't committed in them is lost"
                    .into(),
            );
        }
    }

    /// What a run of the chain does, and for which ticket. A state saved before fix rounds
    /// doesn't say: its phase and its tickets' tags do.
    fn run_role(&self, run: &Pending) -> (RunKind, Option<u64>) {
        let Some(chain) = &self.chain else {
            return (RunKind::Work, run.ticket);
        };
        let kind = run.kind.unwrap_or(match chain.phase {
            Phase::Review => RunKind::Review,
            _ => RunKind::Work,
        });
        let ticket = run.ticket.or_else(|| {
            chain
                .tickets
                .as_ref()?
                .iter()
                .find(|t| t.tag.as_deref() == Some(run.tag.as_str()))
                .map(|t| t.ticket.number)
        });
        (kind, ticket)
    }

    fn ticket_mut(&mut self, ticket: Option<u64>) -> Option<&mut TicketRun> {
        self.chain.as_mut()?.ticket_mut(ticket?)
    }

    /// The ticket's heading, or `None` for the whole stage's work.
    fn ticket_heading(&self, ticket: Option<u64>) -> Option<String> {
        self.ticket(ticket?).map(|t| t.ticket.heading())
    }

    /// A piece of the stage's work in the log: the ticket, or the stage.
    fn unit_label(&self, ticket: Option<u64>) -> String {
        self.ticket_heading(ticket).unwrap_or_else(|| {
            self.chain
                .as_ref()
                .map_or(String::new(), |c| self.stages[c.stage].name.clone())
        })
    }

    /// What a piece of the stage's work is for, in prompts: the goal, or a ticket of it.
    fn unit_what(&self, ticket: Option<u64>) -> String {
        let input = self.chain.as_ref().map_or("", |c| c.input.as_str());
        match self.ticket_heading(ticket) {
            Some(heading) => format!("{heading} (part of: {input})"),
            None => input.to_string(),
        }
    }

    /// A run the chain started ended.
    fn stage_run_ended(&mut self, tag: &str, end: RunEnd) {
        let Some(run) = self.chain.as_mut().and_then(|c| c.take_ended_run(tag)) else {
            return; // from an earlier chain, or one stopped meanwhile
        };
        self.chain_changed = true;
        match end {
            RunEnd::Done(text) => self.take_reply(run, text),
            RunEnd::Exited(exited) => self.keep_exited_run(run, exited),
            RunEnd::Failed(why) => self.give_up_run(&run, &why),
        }
    }

    /// Goes on with what a run replied.
    fn take_reply(&mut self, run: Pending, text: String) {
        let (kind, ticket) = self.run_role(&run);
        let by = self.speaker(&run.agent);
        self.record_verdict(kind, run.tag, &text);
        self.stage_run_done(kind, ticket, by, text);
    }

    fn give_up_run(&mut self, run: &Pending, why: &str) {
        let (kind, ticket) = self.run_role(run);
        self.stage_run_failed(kind, ticket, self.speaker(&run.agent), first_line(why));
    }

    /// Keeps a run that replied but exited badly for you to decide on: failing it would throw
    /// away work that is done and paid for. It goes behind those that did so before it, as you
    /// are asked about one at a time.
    fn keep_exited_run(&mut self, run: Pending, exited: ExitedAfterReply) {
        let Some(chain) = &mut self.chain else { return };
        chain.waiting.push(Pending {
            exited: Some(exited),
            ..run
        });
        self.ask_about_exited_run();
    }

    /// Asks whether the reply of a run that exited badly counts, unless you are being asked
    /// already. The chain's other runs go on, but its stage doesn't settle before you answer.
    fn ask_about_exited_run(&mut self) {
        let exited = self.chain.as_ref().and_then(PipelineState::exited_run);
        let Some((run, exited)) = exited.filter(|_| !self.question_is_open()) else {
            return;
        };
        let unit = self.unit_label(self.run_role(run).1);
        let who = self.speaker(&run.agent).name;
        let (code, reply) = (exited.code, first_line(&exited.reply));
        let summary = format!(
            "Pipeline: {unit}: {who} replied, but the program exited with code {code}. \
             Go on with the reply? It starts: {reply}"
        );
        self.ask(self.find_agent_index(&run.agent), summary);
    }

    /// Your Y on a run that exited after its reply: it counts as a run that went well.
    fn take_reply_anyway(&mut self) {
        let Some((run, exited)) = self.take_exited_run() else {
            return;
        };
        let who = self.speaker(&run.agent).name;
        let note = format!("going on with {who}'s reply (exit {})", exited.code);
        self.pipeline_log(self.find_agent_index(&run.agent), note);
        self.take_reply(run, exited.reply);
        self.ask_about_exited_run();
    }

    /// Your N on a run that exited after its reply: it failed, as its exit code says.
    fn give_up_exited_run(&mut self) {
        let Some((run, exited)) = self.take_exited_run() else {
            return;
        };
        let why = format!("the program exited with code {}", exited.code);
        self.give_up_run(&run, &why);
        self.ask_about_exited_run();
    }

    fn take_exited_run(&mut self) -> Option<(Pending, ExitedAfterReply)> {
        self.chain_changed = true;
        self.chain.as_mut()?.take_exited_run()
    }

    /// Records what a reviewer answered in the run tagged `tag`. Other runs give no verdict.
    fn record_verdict(&mut self, kind: RunKind, tag: String, text: &str) {
        if kind == RunKind::Review {
            let verdict = Given::from(crate::pipeline::verdict(text));
            self.record_event(Event::Verdict { tag, verdict });
        }
    }

    fn stage_run_failed(&mut self, kind: RunKind, ticket: Option<u64>, by: Speaker, why: &str) {
        let who = by.name.clone();
        match ticket.filter(|_| self.parallel()) {
            Some(_) if kind == RunKind::Review => {
                // A review that failed gave no verdict: you decide on the ticket.
                self.review_in(ticket, by, format!("(the review run failed: {why})"));
                // The ticket may have been the last in flight: the next one starts.
                self.fill_pool();
            }
            Some(n) => self.fail_ticket(n, format!("{who}'s run failed: {why}")),
            None => {
                let heading = self.ticket_heading(ticket);
                let about = heading.map_or(String::new(), |h| format!("{h}: "));
                self.fail_stage(format!("{about}{who}'s run failed: {why}"));
            }
        }
    }

    fn stage_run_done(&mut self, kind: RunKind, ticket: Option<u64>, by: Speaker, text: String) {
        // Before what the reply leads to (the next round, a hold) is logged.
        self.log_digest(kind, ticket, &by, &text);
        if self.take_in(kind, ticket, by, text).is_some() {
            // Its agent may be free for the next ticket now.
            self.fill_pool();
        }
    }

    /// Takes in what a run of this kind handed back. `None`: the chain has no such piece of work.
    fn take_in(
        &mut self,
        kind: RunKind,
        ticket: Option<u64>,
        by: Speaker,
        text: String,
    ) -> Option<()> {
        match kind {
            RunKind::Work => self.work_in(ticket, by, text),
            RunKind::Fix => self.fix_in(ticket, by, &text),
            RunKind::Nits => self.nits_in(ticket, by, &text),
            RunKind::Review => self.review_in(ticket, by, text),
        }
    }

    /// Says what a review, fix or nit round reply comes to, under the tag of the agent who
    /// wrote it and in its bubble. The stage's own work has no digest: its `✓` line says it.
    fn log_digest(&mut self, kind: RunKind, ticket: Option<u64>, by: &Speaker, text: &str) {
        let round = self.review_of(ticket).map_or(0, |r| r.rounds);
        let Some(gist) = self.stage().and_then(|s| digest(kind, text, round, s)) else {
            return;
        };
        // Its `✓` line is gone: log it even for an agent no longer in the roster.
        let idx = by.id.as_deref().and_then(|id| self.find_agent_index(id));
        let label = self.unit_label(ticket);
        self.push_log_for(idx, format!("[{}] {label}: {gist}", by.name));
        if let Some(idx) = idx {
            self.put_bubble(idx, &gist, true);
        }
    }

    /// The review of a piece of the stage's work: the ticket's, or the stage's own.
    fn review_of(&self, ticket: Option<u64>) -> Option<&crate::pipeline::Review> {
        match ticket {
            Some(n) => self.ticket(n).map(|t| &t.review),
            None => self.chain.as_ref().map(|c| &c.review),
        }
    }

    // `work_in`, `fix_in`, `nits_in` and `review_in` take in what a run handed back. `None`: the chain
    // has no such piece of work.

    fn work_in(&mut self, ticket: Option<u64>, by: Speaker, text: String) -> Option<()> {
        let reviewed = self.reviewed();
        let (result, review) = self.chain.as_mut()?.unit_mut(ticket)?;
        if reviewed {
            review.exchanges.push(Exchange::Work {
                by: Some(by),
                text: text.clone(),
            });
        }
        *result = Some(text);
        self.set_ticket_tag(ticket, None);
        self.work_done(ticket);
        Some(())
    }

    fn fix_in(&mut self, ticket: Option<u64>, by: Speaker, text: &str) -> Option<()> {
        let (result, review) = self.chain.as_mut()?.unit_mut(ticket)?;
        review.exchanges.push(Exchange::Fix {
            round: review.rounds,
            by: Some(by),
            text: text.to_string(),
        });
        let done = result.take().unwrap_or_default();
        let reply = crate::pipeline::fix_round_result(review.rounds, text);
        *result = Some(done.trim().to_string() + &reply);
        self.start_review(ticket);
        Some(())
    }

    fn nits_in(&mut self, ticket: Option<u64>, by: Speaker, text: &str) -> Option<()> {
        let (result, review) = self.chain.as_mut()?.unit_mut(ticket)?;
        review.nits_in(by, text.to_string());
        let done = result.take().unwrap_or_default();
        *result = Some(done.trim().to_string() + &crate::pipeline::nit_round_result(text));
        self.start_review(ticket);
        Some(())
    }

    /// While other reviews of the same work are out, only the log changes: one fix round answers
    /// them all, and nobody edits the folder a reviewer still tests in.
    fn review_in(&mut self, ticket: Option<u64>, by: Speaker, text: String) -> Option<()> {
        let (_, review) = self.chain.as_mut()?.unit_mut(ticket)?;
        review.reply_in(by, text);
        match self.awaited_reviews(ticket) {
            Some(note) => self.pipeline_log(self.worker(ticket).ok(), note),
            None => self.review_done(ticket),
        }
        Some(())
    }

    /// Whose reviews a piece of the stage's work still waits for, for the log. `None`: none.
    fn awaited_reviews(&self, ticket: Option<u64>) -> Option<String> {
        let out = self.chain.as_ref()?.reviewers_out(ticket);
        let names: Vec<String> = out.iter().map(|id| self.speaker(id).name).collect();
        let note = crate::pipeline::awaited_note(&names)?;
        Some(format!("{}: {note}", self.unit_label(ticket)))
    }

    /// A piece of the stage's own work is done: its reviewers look at it next.
    fn work_done(&mut self, ticket: Option<u64>) {
        let Some(chain) = &self.chain else { return };
        if !self.stages[chain.stage].reviewed() {
            return self.check_settled();
        }
        self.start_review(ticket);
    }

    /// Asks the stage's reviewers about a piece of its work.
    fn start_review(&mut self, ticket: Option<u64>) {
        let Some(stage) = self.stage().cloned() else {
            return;
        };
        let Some(prompt_for) = self.open_review_round(&stage, ticket) else {
            return;
        };
        match self.fixed_reviewers(&stage) {
            Ok(fixed) => self.ask_reviewers(&stage, &fixed, ticket, prompt_for),
            Err(why) => self.fail_stage(why),
        }
    }

    /// Asks the `fixed` reviewers, then whoever fills the work's review slots, and keeps those
    /// for its later rounds. `prompt_for` gives each one's prompt, from the slot they fill if
    /// they fill one. When nobody is left for a slot, or there is no reviewer at all, as
    /// after a config edit before a restart, nobody is asked and the work waits for you.
    fn ask_reviewers(
        &mut self,
        stage: &PipelineStageConfig,
        fixed: &[usize],
        ticket: Option<u64>,
        prompt_for: impl Fn(Option<&ReviewSlot>) -> String,
    ) {
        let slots = match self.slots_of_round(stage, fixed, ticket) {
            Ok(slots) => slots,
            Err(why) => return self.hold(ticket, why),
        };
        // Before anyone is asked: each run is recorded with the role its agent reviews as.
        self.assign_slots(ticket, &slots);
        for &idx in fixed {
            self.ask_reviewer(idx, "review", ticket, prompt_for(None));
        }
        for (idx, slot) in slots {
            let task = format!("review ({})", slot.role);
            self.ask_reviewer(idx, &task, ticket, prompt_for(Some(&slot)));
        }
    }

    /// Who reviews a piece of the stage's work in its next round next to the `fixed` reviewers,
    /// each with the slot they fill (see [`App::slot_agents`]). `Err` says that
    /// nobody is left for a slot, or to review the work at all.
    fn slots_of_round(
        &self,
        stage: &PipelineStageConfig,
        fixed: &[usize],
        ticket: Option<u64>,
    ) -> Result<Vec<(usize, ReviewSlot)>, String> {
        let slots = self
            .slot_agents(stage, fixed, ticket)
            .map_err(|role| format!("nobody left to review it as {role}"))?;
        if slots.is_empty() && fixed.is_empty() {
            return Err("nobody left to review it".into());
        }
        Ok(slots)
    }

    /// The agent for each review slot of a piece of the stage's work in its next round, with
    /// the slot, or the role nobody is left for. None is a `fixed` reviewer. Its first
    /// review fills the slots the stage has in the config. Later ones go to the same agents,
    /// whatever slots the config has now, and only a slot whose agent can't review any more is
    /// filled again (see [`team::refill_slots`]).
    fn slot_agents(
        &self,
        stage: &PipelineStageConfig,
        fixed: &[usize],
        ticket: Option<u64>,
    ) -> Result<Vec<(usize, ReviewSlot)>, String> {
        let authors = self.authors(ticket);
        let Some(saved) = self.review_of(ticket).and_then(|r| r.slots()) else {
            let agents = self.fill_slots(stage, &authors, fixed)?;
            return Ok(agents.into_iter().zip(stage.review_slots.clone()).collect());
        };
        let taken = [&authors, fixed].concat();
        let agents = team::refill_slots(saved, &self.team(), &taken, |i| self.load(i))?;
        let slots = saved.iter().map(|a| a.slot.clone());
        Ok(agents.into_iter().zip(slots).collect())
    }

    /// Keeps who fills the review slots of a piece of the stage's work, by id.
    fn assign_slots(&mut self, ticket: Option<u64>, slots: &[(usize, ReviewSlot)]) {
        let assigned = slots.iter().map(|(idx, slot)| Assigned {
            slot: slot.clone(),
            agent: self.agents[*idx].id.clone(),
        });
        let assigned = assigned.collect();
        if let Some((_, review)) = self.chain.as_mut().and_then(|c| c.unit_mut(ticket)) {
            review.assign(assigned);
            self.chain_changed = true;
        }
    }

    /// Clears the last round's reviews of a piece of the stage's work, and gives what makes the
    /// prompt of each reviewer of the next, from the slot they fill if they fill one.
    fn open_review_round(
        &mut self,
        stage: &PipelineStageConfig,
        ticket: Option<u64>,
    ) -> Option<impl Fn(Option<&ReviewSlot>) -> String + use<>> {
        let what = self.unit_what(ticket);
        let base = self.review_base(ticket);
        let chain = self.chain.as_mut()?;
        if ticket.is_none() {
            chain.phase = Phase::Review;
        }
        let (result, review) = chain.unit_mut(ticket)?;
        review.findings.clear();
        let result = result.clone().unwrap_or_default();
        let rounds = review.rounds;
        self.chain_changed = true;
        let nits = crate::pipeline::NitRound::of(stage, review);
        let note = base.map_or(String::new(), |b| {
            format!("\n\n{}", crate::pipeline::ship_review_note(&b))
        }) + &self.plans_note(ticket);
        let stage = stage.clone();
        Some(move |slot: Option<&ReviewSlot>| {
            crate::pipeline::review_prompt(&stage, &what, &result, rounds, nits, slot) + &note
        })
    }

    /// Who may not fill a review slot for a piece of the stage's work, as its author: everyone
    /// who handed in some of it, and whoever its next fix goes to. They differ when the config
    /// was edited before a restart.
    fn authors(&self, ticket: Option<u64>) -> Vec<usize> {
        let review = self.review_of(ticket).into_iter();
        let handed_in: Vec<&Speaker> = review.flat_map(|r| r.authors()).collect();
        let mut authors = self.agents_where(|a| handed_in.iter().any(|by| by.is(&a.id, &a.name)));
        authors.extend(self.worker(ticket));
        authors
    }

    /// Leaves a piece of the stage's work to you, for `why`.
    fn hold(&mut self, ticket: Option<u64>, why: String) {
        let label = self.unit_label(ticket);
        let unit = self.chain.as_mut().and_then(|c| c.unit_mut(ticket));
        let Some((_, review)) = unit else { return };
        review.held = Some(why.clone());
        self.chain_changed = true;
        let worker = self.worker(ticket).ok();
        self.pipeline_log(worker, format!("{label}: {why}; you decide"));
        self.check_settled();
    }

    /// On a ship stage the ticket's work sits on top of the ticket before's branch.
    fn review_base(&self, ticket: Option<u64>) -> Option<String> {
        let chain = self.chain.as_ref()?;
        ticket.filter(|_| self.stages[chain.stage].ship)?;
        chain.base_branch()
    }

    /// Asks an agent to review a piece of the stage's work. The log calls it `task`.
    fn ask_reviewer(&mut self, idx: usize, task: &str, ticket: Option<u64>, prompt: String) {
        let label = self.unit_label(ticket);
        let name = self.agents[idx].name.clone();
        self.pipeline_log(Some(idx), format!("{label} {task} → {name}"));
        let (folder, env) = (self.work_folder(ticket), self.ticket_env(ticket));
        self.dispatch_stage_run(idx, prompt, RunKind::Review, ticket, folder, env);
    }

    /// Every reviewer answered about a piece of the stage's work: it passes, goes back to
    /// the stage's agent to fix what they block or answer their nits, or waits for you.
    fn review_done(&mut self, ticket: Option<u64>) {
        let label = self.unit_label(ticket);
        let Some(stage) = self.stage().cloned() else {
            return;
        };
        let max = stage.max_fix_rounds;
        let budget = self.budget_state();
        let unit = self.chain.as_mut().and_then(|c| c.unit_mut(ticket));
        let Some((_, review)) = unit else { return };
        let note = match review.next_step(&stage, budget) {
            NextStep::Nits(nits) => return self.send_for_nits(ticket, &nits),
            NextStep::Pass => {
                review.passed = true;
                format!("{label}: review passed")
            }
            NextStep::Hold(why) => return self.hold(ticket, why),
            NextStep::Fix(blocking) => {
                return self.send_back(ticket, &blocking, max);
            }
        };
        self.chain_changed = true;
        self.pipeline_log(self.worker(ticket).ok(), note);
        self.check_settled();
    }

    /// Who does a piece of the stage's work: whoever took the ticket on a parallel stage, or
    /// else the stage's agent.
    fn worker(&self, ticket: Option<u64>) -> Result<usize, String> {
        let chain = self.chain.as_ref().ok_or("no pipeline is running")?;
        let took = ticket.and_then(|n| chain.ticket(n)?.agent.as_deref());
        took.and_then(|id| self.find_agent_index(id))
            .map_or_else(|| self.stage_agent(chain.stage), Ok)
    }

    /// Sends a piece of work back for its next fix round, with what the reviews block.
    fn send_back(&mut self, ticket: Option<u64>, blocking: &[(String, String)], max: u32) {
        let (what, label) = (self.unit_what(ticket), self.unit_label(ticket));
        let Some(stage) = self.stage().cloned() else {
            return;
        };
        let idx = match self.worker(ticket) {
            Ok(idx) => idx,
            Err(why) => return self.fail_stage(why),
        };
        let Some(round) = self.chain.as_mut().and_then(|c| c.next_round(ticket)) else {
            return;
        };
        let name = &self.agents[idx].name;
        let by = crate::pipeline::reviewers_of(blocking);
        self.pipeline_log(
            Some(idx),
            format!("{label}: blocked by {by}; back to {name} (fix round {round}/{max})"),
        );
        let prompt = crate::pipeline::fix_prompt(&stage, &what, blocking, round, max)
            + &self.plans_note(ticket);
        let (folder, env) = (self.work_folder(ticket), self.ticket_env(ticket));
        self.dispatch_stage_run(idx, prompt, RunKind::Fix, ticket, folder, env);
    }

    /// Sends a piece of work back to its worker for its one nit round, with the reviews that
    /// passed it with nits.
    fn send_for_nits(&mut self, ticket: Option<u64>, nits: &[(String, String)]) {
        let (what, label) = (self.unit_what(ticket), self.unit_label(ticket));
        let Some(stage) = self.stage().cloned() else {
            return;
        };
        let idx = match self.worker(ticket) {
            Ok(idx) => idx,
            Err(why) => return self.fail_stage(why),
        };
        if self
            .chain
            .as_mut()
            .and_then(|c| c.start_nit_round(ticket))
            .is_none()
        {
            return;
        }
        let name = &self.agents[idx].name;
        self.pipeline_log(Some(idx), format!("{label}: nits → {name}"));
        let prompt = crate::pipeline::nit_prompt(&stage, &what, nits) + &self.plans_note(ticket);
        let (folder, env) = (self.work_folder(ticket), self.ticket_env(ticket));
        self.dispatch_stage_run(idx, prompt, RunKind::Nits, ticket, folder, env);
    }

    /// Moves the stage on once all its work is in and reviewed: to the stage's gate or the
    /// next stage, or to you, when the review loop left some of it held.
    fn check_settled(&mut self) {
        if self.chain.as_ref().is_none_or(PipelineState::is_out) {
            return;
        }
        match self.flow() {
            Some(Flow::InTurn) => self.continue_tickets(),
            Some(Flow::Pool) => self.settle_pool(),
            None => self.settle_stage(),
        }
    }

    fn settle_pool(&mut self) {
        if self.pool_is_done() {
            self.leave_unstarted();
            self.take_tickets_result();
            self.settle(Self::start_integration);
        }
    }

    /// Whether nothing of a parallel stage is in flight, nor will be: a ticket not started
    /// yet still may be, until the budget is spent.
    fn pool_is_done(&self) -> bool {
        let Some((stage, tickets)) = self.pool() else {
            return false;
        };
        let main = self.chain.as_ref().is_some_and(|c| c.phase == Phase::Main);
        let to_start = tickets.iter().any(|t| t.unstarted(stage.reviewed()));
        main && in_flight(stage, tickets) == 0 && (!to_start || self.budget_spent())
    }

    /// Takes the tickets the budget left no room for out of the stage, saying which harnesses'
    /// usage the budget leaves out.
    fn leave_unstarted(&mut self) {
        let (Some(budget), BudgetState::Spent(unpriced)) = (self.budget_usd, self.budget_state())
        else {
            return;
        };
        let reviewed = self.reviewed();
        let note = format!(
            "not started: the budget (${budget:.2}{}) is spent",
            unpriced.excluded(", ", "")
        );
        let mut left = 0;
        let tickets = self.chain.iter_mut().flat_map(|c| &mut c.tickets).flatten();
        for t in tickets.filter(|t| t.unstarted(reviewed)) {
            t.failed = Some(note.clone());
            left += 1;
        }
        if left > 0 {
            let s = plural(left);
            let excl = unpriced.excluded(" (", ")");
            self.pipeline_log(
                None,
                format!("budget spent{excl}: {left} ticket{s} not started"),
            );
        }
    }

    /// The stage's result is what its tickets handed back.
    fn take_tickets_result(&mut self) {
        if let Some(chain) = &mut self.chain {
            chain.result = Some(chain.tickets_result(self.forge));
            self.chain_changed = true;
        }
    }

    fn settle_stage(&mut self) {
        let reviewed = self.reviewed();
        let Some(chain) = &self.chain else { return };
        if !chain.is_finished(reviewed) {
            return;
        }
        if chain.tickets.as_ref().is_some_and(|ts| !ts.is_empty()) {
            self.take_tickets_result();
        }
        self.settle(Self::finish_stage);
    }

    /// All the stage's work is in: goes on with `next`, unless some of it is held for you.
    fn settle(&mut self, next: fn(&mut Self)) {
        if self.chain.as_ref().is_some_and(|c| c.held().is_empty()) {
            next(self);
        } else {
            self.open_hold();
        }
    }

    /// A `ship` stage's next step, with nothing of it out: goes on with the ticket it is on,
    /// or finishes the stage when every ticket has its pull request.
    fn continue_tickets(&mut self) {
        let Some(chain) = self.chain.as_ref().filter(|c| !c.is_out()) else {
            return;
        };
        let Some(current) = chain.current_ticket().cloned() else {
            self.take_tickets_result();
            return self.finish_stage();
        };
        match self.stage_agent(chain.stage) {
            Ok(idx) => self.continue_ticket(idx, &current),
            Err(why) => self.fail_stage(why),
        }
    }

    /// Starts the ticket's work, or ships it once its review settled (or asks you, when it was
    /// held).
    fn continue_ticket(&mut self, idx: usize, current: &TicketRun) {
        if current.finished(self.reviewed()) {
            return if current.review.held.is_some() {
                self.open_hold()
            } else {
                self.ship_current(idx, current)
            };
        }
        if current.result.is_none() && current.tag.is_none() {
            let prompt = self.ticket_prompt_for(idx, &current.ticket);
            let prompt = format!("{prompt}\n\n{}", crate::pipeline::ship_note(self.forge));
            self.start_ticket(idx, &current.ticket, prompt);
        }
    }

    /// The Why that the pull request of `t` shows, when its stage asks for one.
    fn reason_of(&self, t: &TicketRun) -> Reason {
        if !self.stage().is_some_and(|stage| stage.why) {
            return Reason::NotAsked;
        }
        let folders = self.folders_of(t);
        let result = t.result.as_deref().unwrap_or_default();
        let why = crate::why::reason(result, |text| folders.shorten(text));
        match (self.forge, why) {
            // GitLab reads more forms of a reference than a Why is cleaned of.
            (Forge::Gitlab, Reason::Given(why)) => {
                Reason::Given(crate::issues::without_references(Forge::Gitlab, &why))
            }
            (_, why) => why,
        }
    }

    /// Says so when `t`, whose work agent `idx` did, ships without the Why it was asked for.
    fn log_missing_why(&mut self, idx: Option<usize>, t: &TicketRun, why: &Reason) {
        if *why == Reason::Missing {
            self.pipeline_log(idx, format!("{}: no Why given", t.ticket.heading()));
        }
    }

    /// What to ship `t` with. Its description, `body`, shows no folder of this machine.
    fn ship_request(
        &self,
        t: &TicketRun,
        body: &str,
        why: &Reason,
        base_branch: &str,
    ) -> ShipRequest {
        let body = self.folders_of(t).shorten(body);
        ShipRequest::new(self.forge, &t.ticket, body, why, base_branch.to_string())
    }

    /// The folders `t` can have been worked, reviewed or integrated in, and your home folder.
    fn folders_of(&self, t: &TicketRun) -> Folders {
        let integration = self.chain.as_ref().and_then(|c| c.integration.clone());
        let integrated_in = integration.and_then(|ig| ig.worktree);
        let worktrees = t.worktree.clone().into_iter().chain(integrated_in);
        // Without a worktree of its own, a ticket is worked in its agents' folders.
        let agents = (0..self.agents.len()).map(|idx| self.agent_dir(idx));
        let repository = worktrees.chain(agents).chain([self.project_dir.clone()]);
        Folders::new(repository, self.home_dir.as_deref())
    }

    /// Asks the shell to commit, push and open the pull request for `ticket`.
    fn ship_current(&mut self, idx: usize, ticket: &TicketRun) {
        let Some(chain) = &self.chain else { return };
        let previous = chain.last_shipped().cloned();
        let Some(base_branch) = previous
            .as_ref()
            .and_then(|t| t.branch.clone())
            .or_else(|| chain.default_branch.clone())
        else {
            return self
                .fail_stage("the default branch isn't known; start the pipeline again".into());
        };
        let why = self.reason_of(ticket);
        let body =
            crate::pipeline::pr_body(self.forge, ticket, &chain.input, &why, previous.as_ref());
        let request = self.ship_request(ticket, &body, &why, &base_branch);
        let Some(chain) = &mut self.chain else { return };
        let tag = chain.next_tag();
        chain.shipping = Some(tag.clone());
        self.chain_changed = true;
        let agent = self.agents[idx].id.clone();
        self.run_actions.push(RunAction::Ticket(TicketAction::Ship {
            tag,
            agent,
            request,
            folder: ticket.worktree.clone(),
        }));
        self.log_missing_why(Some(idx), ticket, &why);
        self.pipeline_log(
            Some(idx),
            format!(
                "{}: opening its {} into {base_branch}",
                ticket.ticket.heading(),
                self.forge.request()
            ),
        );
    }

    /// The git work a `ship` stage asked for is done (or failed), tagged as it was asked.
    pub fn apply_ship_answer(&mut self, tag: &str, answer: ShipAnswer) {
        let Some(chain) = &mut self.chain else { return };
        if chain.shipping.as_deref() != Some(tag) {
            return; // for a chain that stopped meanwhile
        }
        chain.shipping = None;
        self.chain_changed = true;
        match answer {
            ShipAnswer::Prepared(r) => self.folder_prepared(r),
            ShipAnswer::Shipped(r) => self.ticket_shipped(r),
        }
    }

    fn folder_prepared(&mut self, answer: Result<Prepared, String>) {
        let prepared = match answer {
            Ok(prepared) => prepared,
            Err(e) => {
                return self
                    .fail_stage(format!("couldn't get the folder ready: {}", first_line(&e)));
            }
        };
        if let Some(stashed) = &prepared.stashed {
            self.pipeline_log(self.chain_agent(), stashed_note(stashed));
        }
        if let Some(chain) = &mut self.chain {
            chain.default_branch = Some(prepared.default_branch);
        }
        self.continue_tickets();
    }

    /// The ticket whose pull request opens now.
    fn shipping_ticket(&self) -> Option<Ticket> {
        if self.parallel() {
            return self.next_to_ship().map(|t| t.ticket);
        }
        let current = self.chain.as_ref()?.current_ticket();
        current.map(|t| t.ticket.clone())
    }

    fn ticket_shipped(&mut self, answer: Result<Shipped, ShipError>) {
        let Some(ticket) = self.shipping_ticket() else {
            return;
        };
        match answer {
            Ok(shipped) => self.pull_request_opened(&ticket, shipped),
            Err(e) => self.not_shipped(&ticket, &e),
        }
    }

    /// A git or `gh` step that failed waits for you. A ticket that left no changes fails the
    /// stage: trying again would end the same.
    fn not_shipped(&mut self, ticket: &Ticket, error: &ShipError) {
        let why = format!(
            "{}: couldn't open its {}: {}",
            ticket.heading(),
            self.forge.request(),
            on_one_line(&error.to_string())
        );
        if matches!(error, ShipError::NoChanges { .. }) {
            return self.fail_stage(why);
        }
        if let Some(chain) = &mut self.chain {
            chain.ship_error = Some(why);
        }
        self.ask_to_ship_again();
    }

    /// A finished ticket that couldn't be shipped waits for you: ending the chain would throw
    /// away its work and review, which are paid for. Your Y repeats only the ship step, your N
    /// fails the stage.
    fn ask_to_ship_again(&mut self) {
        let stage = self.unit_label(None);
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Unshipped;
        self.chain_changed = true;
        let why = chain.ship_failure(self.forge);
        self.ask_at_gate(format!("Pipeline: {stage}: {why}. Try again?"));
    }

    /// Your Y on shipping the ticket again.
    fn ship_again(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Main;
        chain.ship_error = None;
        self.chain_changed = true;
        if self.parallel() {
            self.after_integration();
        } else {
            self.continue_tickets();
        }
    }

    /// Your N on shipping the ticket again.
    fn give_up_shipping(&mut self) {
        let Some(chain) = &self.chain else { return };
        self.fail_stage(chain.ship_failure(self.forge));
    }

    fn pull_request_opened(&mut self, ticket: &Ticket, shipped: Shipped) {
        let agent = self.chain_agent();
        self.record_event(Event::Shipped {
            ticket: ticket.number,
        });
        if let Some(t) = self.ticket_mut(Some(ticket.number)) {
            t.branch = Some(shipped.branch);
            t.pr = Some(shipped.url.clone());
        }
        self.remove_ticket_worktree(ticket.number);
        self.pipeline_log(
            agent,
            format!(
                "{}: {} {}",
                ticket.heading(),
                self.forge.request(),
                shipped.url
            ),
        );
        if let Some(w) = shipped.warning {
            // In full, as it may say what to put right by hand.
            self.push_log_for(agent, format!("[warn] {}", on_one_line(&w)));
        }
        if self.parallel() {
            self.ship_next_integrated();
        } else {
            self.continue_tickets();
        }
    }

    /// Records what the current stage hands on.
    fn record_output(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        let output = chain.stage_output();
        let i = chain.stage;
        chain.outputs.truncate(i);
        chain.outputs.push(output);
        self.chain_changed = true;
    }

    /// The stage's runs are done: ask at its gate, or move on. Work that nobody reviewed and
    /// that came back without a reply asks you too, gate or not.
    fn finish_stage(&mut self) {
        let Some(chain) = &self.chain else { return };
        let ask = self.stages[chain.stage].gate || !chain.unanswered().is_empty();
        self.record_output();
        if ask {
            self.open_gate();
        } else {
            self.advance();
        }
    }

    /// The integration that waits for your answer: only the parallel stage that made it
    /// asks about it. A later stage that runs in its worktree has holds of its own.
    fn integration_asking(&self) -> Option<&crate::pipeline::Integration> {
        let chain = self.chain.as_ref()?;
        if !self.stages[chain.stage].parallel() {
            return None;
        }
        chain.integration.as_ref().filter(|ig| ig.needs_you())
    }

    /// Work is held, or an integration needs you: you decide whether the chain goes on.
    fn open_hold(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Hold;
        self.chain_changed = true;
        let summary = match self.integration_question() {
            Some(question) => question,
            None => self.held_question(),
        };
        self.ask_at_gate(summary);
    }

    fn integration_question(&self) -> Option<String> {
        let ig = self.integration_asking()?;
        let stage = self.unit_label(None);
        let Some(c) = &ig.conflict else {
            return Some(format!(
                "Pipeline: {stage} needs you. The integration suite {}. Go on anyway?",
                ig.test.as_deref().unwrap_or("failed")
            ));
        };
        let chain = self.chain.as_ref()?;
        Some(self.conflict_question(chain, c, &ig.merged))
    }

    /// Asks whether to go on without the ticket whose merge conflicted with those `merged`.
    fn conflict_question(
        &self,
        chain: &PipelineState,
        c: &crate::pipeline::Conflict,
        merged: &[u64],
    ) -> String {
        let stage = self.unit_label(None);
        let label = chain.label_of(c.ticket);
        let heading = self.ticket_heading(Some(c.ticket));
        let kept = match chain.feature() {
            Some(_) => "Its file stays as it is",
            None => "Its issue stays open",
        };
        let before = if merged.is_empty() {
            "the default branch".to_string()
        } else {
            chain.labels_of(merged)
        };
        format!(
            "Pipeline: {stage} needs you. {} conflicts with {before} in {}. \
             Go on without {label}? {kept} and its worktree and branch stay.",
            heading.unwrap_or_else(|| label.clone()),
            c.paths.join(", "),
        )
    }

    /// Logs what each held piece of work waits for, and asks about all of them.
    fn held_question(&mut self) -> String {
        let stage = self.unit_label(None);
        let held = self.chain.as_ref().map_or(Vec::new(), |c| c.held());
        let items: Vec<String> = held
            .into_iter()
            .map(|(t, why)| {
                let label = t.map_or(stage.clone(), Ticket::heading);
                format!("{label}: {why}")
            })
            .collect();
        for item in &items {
            self.pipeline_log(None, format!("held: {item}"));
        }
        let items = items.join("; ");
        if self.some_failed() {
            format!("Pipeline: {stage} needs you. {items}. Go on without what failed?")
        } else {
            format!("Pipeline: the {stage} review needs you. {items}. Go on anyway?")
        }
    }

    fn open_gate(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Gate;
        self.chain_changed = true;
        let i = chain.stage;
        let next = match self.stages.get(i + 1) {
            Some(next) => format!("Go on to {}", next.name),
            None => "Finish the pipeline".to_string(),
        };
        let stage = &self.stages[i].name;
        let summary = match unanswered_note(stage, &chain.unanswered()) {
            Some(note) => format!("Pipeline: {note}. {next} anyway?"),
            None => format!("Pipeline: {stage} is done. {next}?"),
        };
        self.ask_at_gate(summary);
    }

    /// Puts the chain's Y/N in the approval bar, with the stage's agent at the gate.
    fn ask_at_gate(&mut self, summary: String) {
        let Some(chain) = &self.chain else { return };
        self.ask(self.stage_agent(chain.stage).ok(), summary);
    }

    /// Puts the chain's Y/N in the approval bar, with the agent `agent_idx` at the gate.
    fn ask(&mut self, agent_idx: Option<usize>, summary: String) {
        let Some(chain) = &self.chain else { return };
        // Ticket titles and reviews go into it.
        let summary = crate::sanitize::visible(&summary);
        let asked = Event::Asked {
            stage: self.stages[chain.stage].name.clone(),
            phase: chain.asking(),
        };
        self.record_event(asked);
        if let Some(idx) = agent_idx {
            self.agents[idx].is_alert = true;
            self.walk_agent(idx, Station::ApprovalGate);
        }
        self.push_log_for(agent_idx, format!("[GATE] {summary}"));
        self.push_notification(summary.clone());
        self.approvals.push_back(ApprovalRequest {
            summary,
            branch: "pipeline".into(),
            agent_idx,
            request_id: Some(PIPELINE_GATE.into()),
            run_id: None,
            tool: None,
            command: None,
            protected_or_outside: false,
            expires: None,
            kind: RequestKind::Pipeline,
            scope: 0,
        });
    }

    /// Your Y or N on the chain's question, as [`GATE_ANSWERS`] says for its phase. A
    /// phase that asks nothing ignores it.
    fn gate_answered(&mut self, accepted: bool) {
        let Some(phase) = self.chain.as_ref().map(PipelineState::asking) else {
            return;
        };
        let answers = GATE_ANSWERS.iter().find(|a| a.phase == phase);
        if let Some(a) = answers {
            let (answer, go_on) = if accepted {
                (Answered::Yes, a.yes)
            } else {
                (Answered::No, a.no)
            };
            self.record_event(Event::Answered { answer });
            go_on(self);
        }
    }

    /// Your N at a gate or on held work ends the chain.
    fn rejected(&mut self, phase: Phase) {
        let Some(chain) = &self.chain else { return };
        let i = chain.stage;
        let of = if phase == Phase::Hold {
            "'s review"
        } else {
            ""
        };
        let name = self.unit_label(None);
        self.set_stage_status(i, StageStatus::Done);
        self.pipeline_log(
            None,
            format!("stopped: {name}{of} was rejected at the gate"),
        );
        self.end_chain(Outcome::Stopped);
    }

    /// Your Y on held work.
    fn go_on_anyway(&mut self) {
        if self.stage().is_some_and(PipelineStageConfig::ships_in_turn) {
            self.ship_held_ticket();
        } else if self.integration_asking().is_some() {
            self.integrate_anyway();
        } else {
            self.go_on_with_held();
        }
    }

    /// On a ship stage, your Y ships the held ticket and the next one starts.
    fn ship_held_ticket(&mut self) {
        let name = self.unit_label(None);
        let Some(chain) = &mut self.chain else { return };
        chain.phase = Phase::Main;
        let current = chain.current_ticket().map(|t| t.ticket.number);
        if let Some(t) = self.ticket_mut(current) {
            t.review.held = None;
            t.review.accepted = true;
        }
        self.chain_changed = true;
        self.pipeline_log(None, format!("{name}: shipping the held ticket anyway"));
        self.continue_tickets();
    }

    /// After a conflict, integrates again without that ticket. After a failed suite, goes on:
    /// your Y is the stage's gate too.
    fn integrate_anyway(&mut self) {
        let name = self.unit_label(None);
        let integration = self.chain.as_mut().and_then(|c| c.integration.as_mut());
        let Some(ig) = integration else { return };
        if let Some(c) = ig.conflict.take() {
            ig.skipped.push(c.ticket);
            self.chain_changed = true;
            let label = self.chain.as_ref().map(|chain| chain.label_of(c.ticket));
            let label = label.unwrap_or_default();
            self.pipeline_log(None, format!("{name}: integrating again without {label}"));
            self.start_integration();
        } else {
            self.pipeline_log(
                None,
                format!("{name}: going on although the integration suite failed"),
            );
            self.after_integration();
        }
    }

    fn go_on_with_held(&mut self) {
        let name = self.unit_label(None);
        let how = if self.some_failed() {
            "without what failed"
        } else {
            "with the held review"
        };
        self.pipeline_log(None, format!("{name}: going on {how}"));
        if let Some(chain) = &mut self.chain {
            chain.accept_held();
            self.chain_changed = true;
        }
        if self.parallel() && self.worktrees.is_some() {
            // The rest are integrated first.
            return self.start_integration();
        }
        // Your Y is the stage's gate too.
        self.record_output();
        self.advance();
    }

    /// The current stage is done: start the next, or finish.
    fn advance(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        let done = chain.stage;
        let first = chain.first;
        self.set_stage_status(done, StageStatus::Done);
        if done + 1 >= self.stages.len() {
            let n = self.stages.len() - first;
            self.pipeline_log(None, format!("done: all {n} stages finished"));
            self.push_notification(format!("Pipeline finished ({n} stages)"));
            return self.end_chain(Outcome::Completed);
        }
        if let Some(chain) = &mut self.chain {
            // `begin_stage` forgets the stage's review, so it is kept first.
            chain.archive_stage(&self.stages[done].name);
            chain.stage = done + 1;
        }
        self.begin_stage();
    }

    fn fail_stage(&mut self, why: String) {
        let Some(chain) = &self.chain else { return };
        let i = chain.stage;
        self.set_stage_status(i, StageStatus::Failed);
        let name = self.stages.get(i).map_or("?".into(), |s| s.name.clone());
        self.pipeline_log(None, format!("{name} failed: {why}"));
        self.push_notification(format!("Pipeline {name} failed: {}", first_line(&why)));
        self.cancel_chain_runs();
        // Another run may have failed while you were asked about one.
        self.withdraw_question();
        self.end_chain(Outcome::Failed);
    }

    pub fn stop_pipeline(&mut self) {
        if self.starting.take().is_some() {
            self.pipeline_log(None, "stopped before it started".into());
            return self.withdraw_stop_question();
        }
        let Some(chain) = &self.chain else {
            return self.pipeline_log(None, "nothing to stop".into());
        };
        let i = chain.stage;
        self.set_stage_status(i, StageStatus::Pending);
        let name = self.stages[i].name.clone();
        self.pipeline_log(None, format!("stopped at {name}"));
        self.cancel_chain_runs();
        self.withdraw_question();
        self.end_chain(Outcome::Stopped);
    }

    /// Takes back the question the chain waits on, if it asks one now.
    fn withdraw_question(&mut self) {
        if self.question_is_open() {
            let answer = Answered::Stopped;
            self.record_event(Event::Answered { answer });
            self.withdraw_approval(PIPELINE_GATE);
        }
    }

    /// Whether a question of the chain's is in the approval bar.
    fn question_is_open(&self) -> bool {
        let asks = |r: &ApprovalRequest| r.request_id.as_deref() == Some(PIPELINE_GATE);
        self.approvals.iter().any(asks)
    }

    fn pipeline_status(&mut self) {
        let status = match (&self.chain, &self.starting) {
            (Some(chain), _) => format!(
                "{} ({}/{}) is {}: {}",
                self.stages[chain.stage].name,
                chain.stage + 1,
                self.stages.len(),
                self.doing(chain),
                chain.input
            ),
            (None, Some(starting)) => format!(
                "starting, once its plans' folder is ready: {}",
                starting.input
            ),
            (None, None) => PIPELINE_USAGE.to_string(),
        };
        self.pipeline_log(None, status);
    }

    /// What the chain does now, after "is".
    fn doing(&self, chain: &PipelineState) -> String {
        if let Some((run, _)) = chain.exited_run() {
            let who = self.speaker(&run.agent).name;
            return format!("waiting for you on how {who}'s run ended");
        }
        let in_turn = self.flow() == Some(Flow::InTurn);
        if in_turn && matches!(chain.phase, Phase::Main | Phase::Hold) {
            shipping_status(chain, self.forge)
        } else if chain.phase == Phase::Main {
            working_status(chain, self.reviewed())
        } else {
            self.waiting_status(chain)
        }
    }

    /// What a chain that isn't at a stage's own work does.
    fn waiting_status(&self, chain: &PipelineState) -> String {
        match chain.phase {
            Phase::Integrate => integrating_status(chain, self.forge),
            Phase::Hold | Phase::Unlisted | Phase::Unshipped => {
                format!("waiting for you on {}", self.asking_about(chain))
            }
            phase => phase_status(phase).to_string(),
        }
    }

    /// What a chain on hold asks you about.
    fn asking_about(&self, chain: &PipelineState) -> String {
        if chain.phase == Phase::Unlisted {
            "its ticket list".into()
        } else if chain.phase == Phase::Unshipped {
            format!("a ticket's {}", self.forge.request())
        } else if self.integration_asking().is_some() {
            "the integration".into()
        } else {
            "its review".into()
        }
    }

    /// Stops the chain's runs still out (and whatever their agents had queued).
    fn cancel_chain_runs(&mut self) {
        let Some(chain) = &mut self.chain else { return };
        chain.parked.clear();
        // Worktrees asked for and not yet made aren't made.
        let preparing: Vec<String> = chain
            .tickets
            .iter_mut()
            .flatten()
            .filter_map(|t| t.preparing.take())
            .collect();
        let integrating = chain.integration.as_mut().and_then(|ig| ig.tag.take());
        for tag in preparing.into_iter().chain(integrating) {
            self.run_actions.push(RunAction::CancelWorktree { tag });
        }
        // By tag, so an agent's own `/run` prompts are left alone.
        let tags: Vec<String> = chain.waiting.drain(..).map(|p| p.tag).collect();
        for tag in tags {
            self.run_actions
                .push(RunAction::Agent(AgentAction::CancelRun { tag }));
        }
    }

    /// Ends the chain, keeping its review threads for the session.
    fn end_chain(&mut self, outcome: Outcome) {
        self.record_event(Event::Ended { outcome });
        self.ended_threads = self.review_threads();
        self.chain = None;
        self.chain_changed = true;
        self.withdraw_stop_question();
    }

    /// Answers a request that an Always Allow rule covers. Any other waits for you, its agent
    /// at the gate if it `walks` there.
    fn allow_or_queue(&mut self, req: ApprovalRequest, walks: bool) -> Option<WireDecision> {
        let agent = req.agent_idx;
        if let Some(rule) = self.covering_rule(&req) {
            self.push_log_for(agent, format!("[AUTO-APPROVED] {}", req.summary));
            if let Some(idx) = agent {
                self.set_bubble(idx, &format!("Auto-allowed: {}", req.summary));
            }
            return Some(req.decision(true, Some(rule)));
        }
        if let Some(idx) = agent {
            if walks {
                self.agents[idx].is_alert = true;
                self.walk_agent(idx, Station::ApprovalGate);
            }
            self.set_bubble(idx, &req.summary);
        }
        self.push_log_for(agent, format!("[GATE] {} ({})", req.summary, req.branch));
        self.push_notification(format!("Approval needed: {}", req.summary));
        self.approvals.push_back(req);
        None
    }

    /// Uses the rules saved in `file`, and saves new ones there.
    pub fn load_allow_rules(&mut self, file: Option<AllowFile>) {
        match file.as_ref().map(AllowFile::load) {
            Some(Ok(rules)) => self.allow_rules = rules,
            Some(Err(e)) => self.push_log(format!("[warn] No saved Always Allow rules: {e}")),
            None => {}
        }
        if let (false, Some(file)) = (self.allow_rules.is_empty(), &file) {
            self.push_log(format!(
                "{} Always Allow rules from {}",
                self.allow_rules.len(),
                file.path().display()
            ));
        }
        self.allow_file = file;
    }

    /// The rule that already allows this request.
    fn covering_rule(&self, req: &ApprovalRequest) -> Option<AllowPattern> {
        if req.kind != RequestKind::Outside {
            return None;
        }
        let agent = self.rule_agent(req);
        self.allow_rules
            .iter()
            .find(|r| r.agent == agent && r.pattern.covers(&req.gated_tool()))
            .map(|r| r.pattern.clone())
    }

    /// The agent a rule made from this request is for.
    fn rule_agent(&self, req: &ApprovalRequest) -> String {
        req.agent_idx
            .and_then(|i| self.agents.get(i))
            .map_or("*".to_string(), |a| a.id.to_ascii_lowercase())
    }

    /// The rules `[A]` can make from this request; none if it can only approve it once.
    fn rule_choices(req: &ApprovalRequest) -> Result<Vec<AllowPattern>, &'static str> {
        match req.kind {
            RequestKind::Outside => crate::allow::choices(&req.gated_tool()),
            RequestKind::Pipeline => Err("it is a pipeline gate"),
            RequestKind::Phrase(_) => Err("it is a plain phrase's question"),
        }
    }

    /// Whether `[A]` on this request would make a rule, rather than approve it once.
    pub fn can_always_allow(&self, req: &ApprovalRequest) -> bool {
        Self::rule_choices(req).is_ok()
    }

    /// Whether `[S]` has another rule to offer for this request.
    pub fn can_change_scope(&self, req: &ApprovalRequest) -> bool {
        Self::rule_choices(req).is_ok_and(|c| c.len() > 1)
    }

    /// The rule `[A]` would make from this request, or why it can't make one.
    pub fn chosen_rule(&self, req: &ApprovalRequest) -> Result<AllowPattern, &'static str> {
        let mut choices = Self::rule_choices(req)?;
        Ok(choices.swap_remove(req.scope % choices.len()))
    }

    /// `[S]`: `[A]` makes the next of [`crate::allow::choices`], and after the last the exact
    /// command again.
    pub fn cycle_scope(&mut self) {
        if let Some(req) = self.approvals.front_mut() {
            let count = Self::rule_choices(req).map_or(1, |c| c.len());
            req.scope = (req.scope + 1) % count;
        }
    }

    /// Whether `key` answers the request in the approval bar, rather than being typed.
    pub fn is_answer_key(&self, key: char) -> bool {
        "yYnNaAsS".contains(key) && !self.approvals.is_empty()
    }

    /// Answers the request in the approval bar with one of the keys of
    /// [`Self::is_answer_key`]: `Y`, `N`, `A`, or `S` for the scope of `A`.
    pub fn answer_key(&mut self, key: char) -> Vec<WireDecision> {
        match key.to_ascii_lowercase() {
            'y' => self.approve(true).into_iter().collect(),
            'n' => self.approve(false).into_iter().collect(),
            'a' => self.approve_always(),
            _ => {
                self.cycle_scope();
                Vec::new()
            }
        }
    }

    /// Answers the request in the approval bar.
    pub fn approve(&mut self, accepted: bool) -> Option<WireDecision> {
        self.answer_at(0, accepted)
    }

    /// Answers the waiting request at `pos`, if there is one.
    fn answer_at(&mut self, pos: usize, accepted: bool) -> Option<WireDecision> {
        let req = self.remove_request(pos)?;
        let verb = if accepted { "APPROVED" } else { "REJECTED" };
        self.push_log_for(req.agent_idx, format!("[{verb}] {}", req.summary));
        self.carry_out(req, accepted)
    }

    /// Does what your answer to `req` means. Returns the decision when the asker waits for it
    /// outside Hakoniwa.
    fn carry_out(&mut self, req: ApprovalRequest, accepted: bool) -> Option<WireDecision> {
        match &req.kind {
            RequestKind::Outside => {
                let idx = req.agent_idx.unwrap_or(self.default_gate_agent());
                self.leave_gate(idx, accepted);
                return Some(req.decision(accepted, None));
            }
            RequestKind::Pipeline => self.answer_pipeline(&req, accepted),
            RequestKind::Phrase(command) if accepted => {
                self.run_line(command);
            }
            RequestKind::Phrase(_) => {}
        }
        None
    }

    fn answer_pipeline(&mut self, req: &ApprovalRequest, accepted: bool) {
        if let Some(idx) = req.agent_idx.filter(|&i| !self.waiting_at_gate(i)) {
            self.agents[idx].is_alert = false;
        }
        self.gate_answered(accepted);
    }

    /// Approves the current request and makes a rule of it, which also approves the matching
    /// requests already waiting.
    pub fn approve_always(&mut self) -> Vec<WireDecision> {
        let Some(front) = self.approvals.front() else {
            return Vec::new();
        };
        let (agent, outside) = (front.agent_idx, front.kind == RequestKind::Outside);
        match self.chosen_rule(front) {
            Ok(pattern) => {
                let rule = AllowRule {
                    agent: self.rule_agent(front),
                    pattern,
                };
                self.log_rule(&rule);
                self.save_rule(rule);
                self.approve_covered()
            }
            Err(why) => {
                if outside {
                    self.push_log_for(agent, format!("[A] approves this request only: {why}"));
                }
                self.approve(true).into_iter().collect()
            }
        }
    }

    fn log_rule(&mut self, rule: &AllowRule) {
        let Some(front) = self.approvals.front() else {
            return;
        };
        let what = rule
            .pattern
            .describe(front.tool.as_deref().unwrap_or_default());
        let line = format!("[APPROVED] {} (always allow {what})", front.summary);
        self.push_log_for(front.agent_idx, line);
    }

    fn save_rule(&mut self, rule: AllowRule) {
        if let Some(Err(e)) = self.allow_file.as_ref().map(|f| f.add(&rule)) {
            self.push_log(format!(
                "[warn] The rule lasts until you close Hakoniwa: {e}"
            ));
        }
        self.allow_rules.push(rule);
    }

    /// Approves every waiting request that a rule covers.
    fn approve_covered(&mut self) -> Vec<WireDecision> {
        self.show_first_request();
        let mut decisions = Vec::new();
        let mut released = Vec::new();
        for req in std::mem::take(&mut self.approvals) {
            let Some(rule) = self.covering_rule(&req) else {
                self.approvals.push_back(req);
                continue;
            };
            // The first is the one you answered, logged with its rule.
            if !decisions.is_empty() {
                self.push_log_for(req.agent_idx, format!("[AUTO-APPROVED] {}", req.summary));
            }
            released.extend(req.agent_idx);
            decisions.push(req.decision(true, Some(rule)));
        }
        for idx in released {
            self.leave_gate(idx, true);
        }
        decisions
    }

    /// Sends an agent on to its work, or home when it was rejected, unless another request of
    /// its still waits.
    fn leave_gate(&mut self, idx: usize, accepted: bool) {
        if idx >= self.agents.len() || self.waiting_at_gate(idx) {
            return;
        }
        let next = if accepted {
            Station::ServerRack
        } else {
            self.agents[idx].home_station
        };
        self.agents[idx].is_alert = false;
        self.send_agent_to(idx, next);
    }
}

/// How a stage goes through its tickets, once it has them. A stage without either works on
/// everything at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    /// One at a time, each to its pull request.
    InTurn,
    /// Several at a time, integrated once all are done.
    Pool,
}

/// How many of a parallel stage's tickets an agent has and didn't finish.
fn in_flight(stage: &PipelineStageConfig, tickets: &[TicketRun]) -> usize {
    let reviewed = stage.reviewed();
    let taken = tickets.iter().filter(|t| t.agent.is_some());
    taken.filter(|t| !t.is_through(reviewed)).count()
}

/// What `/pipeline` says about a stage that ships its tickets in turn.
fn shipping_status(chain: &PipelineState, forge: Forge) -> String {
    let tickets = || chain.tickets.iter().flatten();
    let shipped = tickets().filter(|t| t.pr.is_some()).count();
    let on = chain.current_ticket().map_or(String::new(), |t| {
        format!(
            "{} {}, ",
            shipping_step(chain, t, forge),
            t.ticket.heading()
        )
    });
    let all = tickets().count();
    format!("{on}{shipped}/{all} tickets have {}s", forge.request())
}

fn shipping_step(chain: &PipelineState, current: &TicketRun, forge: Forge) -> String {
    if chain.shipping.is_some() {
        format!("opening the {} for", forge.request())
    } else if current.result.is_none() {
        "working on".into()
    } else if chain.phase == Phase::Hold {
        "waiting for you on".into()
    } else {
        "reviewing".into()
    }
}

fn working_status(chain: &PipelineState, reviewed: bool) -> String {
    if chain.listing.is_some() {
        "listing tickets".to_string()
    } else if let Some(tickets) = &chain.tickets {
        tickets_status(tickets, reviewed)
    } else {
        own_work_status(chain)
    }
}

/// What the stage's agent does on the stage's own work: its nit round, a fix round, or the
/// work itself.
fn own_work_status(chain: &PipelineState) -> String {
    let nits = |p: &Pending| p.kind == Some(RunKind::Nits);
    if chain.waiting.iter().chain(&chain.parked).any(nits) {
        "answering nits".to_string()
    } else if chain.review.rounds > 0 {
        format!("fixing (round {})", chain.review.rounds)
    } else {
        "working".to_string()
    }
}

fn tickets_status(tickets: &[TicketRun], reviewed: bool) -> String {
    let done = tickets.iter().filter(|t| t.finished(reviewed)).count();
    let failed = match tickets.iter().filter(|t| t.failed.is_some()).count() {
        0 => String::new(),
        n => format!(", {n} failed"),
    };
    format!("working ({done}/{} tickets done{failed})", tickets.len())
}

fn integrating_status(chain: &PipelineState, forge: Forge) -> String {
    let Some(tickets) = chain.tickets.as_ref().filter(|_| chain.shipping.is_some()) else {
        return "integrating its tickets".to_string();
    };
    let open = tickets.iter().filter(|t| t.pr.is_some()).count();
    let all = chain.integration.as_ref().map_or(0, |ig| ig.merged.len());
    format!("opening {}s ({open}/{all} open)", forge.request())
}

/// The integration suite's outcome as the chain keeps it; `None` when a conflict stopped the
/// integration before it.
fn suite_outcome(test: Option<Result<(), String>>, conflict: bool) -> Option<String> {
    match test {
        Some(Ok(())) => Some("passed".into()),
        Some(Err(e)) => Some(format!("failed: {e}")),
        None => (!conflict).then(|| "worktrees.test isn't set".into()),
    }
}

fn port_in_use(port: u16, slot: Option<u32>) -> String {
    let slot = slot.map_or("?".into(), |s| s.to_string());
    format!("port {port} of slot {slot} is in use by another program")
}

fn removed_note(removed: &[String]) -> String {
    match removed {
        [] => "no worktrees removed".to_string(),
        [one] => format!("removed {one}"),
        _ => format!(
            "removed {} worktrees: {}",
            removed.len(),
            removed.join(", ")
        ),
    }
}

/// What the log says about a run that was queued, started or ended, after its agent's name.
fn run_notes(update: &RunUpdate) -> Vec<String> {
    match update {
        RunUpdate::Started {
            prompt,
            resumed,
            notes,
            ..
        } => {
            // First what happened before it started.
            let again = resumed.as_ref().map_or("", |_| " (resumed)");
            let started = format!("▶ {}{again}", first_line(prompt));
            notes.iter().cloned().chain([started]).collect()
        }
        RunUpdate::Failed { error, .. } => vec![format!("✗ {}", first_line(error))],
        RunUpdate::Finished(rec) => vec![finished_note(rec)],
        _ => waiting_note(update).into_iter().collect(),
    }
}

fn waiting_note(update: &RunUpdate) -> Option<String> {
    match update {
        RunUpdate::Queued { waiting, .. } => Some(format!("queued ({waiting} waiting)")),
        RunUpdate::Capped { ahead, limit, .. } => Some(format!(
            "waiting: {limit} run{} already going (max_parallel_runs); {ahead} ahead",
            plural(*limit)
        )),
        _ => None,
    }
}

/// Which of `stage`'s work ended without a reply, for the question at its gate.
fn unanswered_note(stage: &str, unanswered: &[Option<&Ticket>]) -> Option<String> {
    let tickets: Vec<String> = unanswered.iter().flatten().map(|t| t.heading()).collect();
    match (unanswered, tickets.is_empty()) {
        ([], _) => None,
        (_, true) => Some(format!("{stage} ended without a reply")),
        (_, false) => Some(format!(
            "{stage}: {} ended without a reply",
            tickets.join("; ")
        )),
    }
}

fn finished_note(rec: &RunRecord) -> String {
    if rec.cancelled {
        return "■ cancelled".to_string();
    }
    let result = rec.result.as_deref().filter(|r| !r.trim().is_empty());
    if rec.ok {
        return format!("✓ {}", result.map_or("ended without a reply", first_line));
    }
    let code = rec
        .exit_code
        .map_or(String::new(), |c| format!(" (exit {c})"));
    let why = rec.error.as_deref().or(result);
    let why = why.map_or(String::new(), |w| format!(": {}", first_line(w)));
    format!("✗ failed{code}{why}")
}

/// How a run of the chain ended.
enum RunEnd {
    /// It went well, with this reply.
    Done(String),
    /// Its agent replied, but its program exited with a non-zero code: you decide.
    Exited(ExitedAfterReply),
    /// It failed or was cancelled, for this reason.
    Failed(String),
}

/// The tag of a run that ended, and how.
fn tagged_end(update: &RunUpdate) -> Option<(&str, RunEnd)> {
    let (tag, end) = match update {
        RunUpdate::Finished(rec) => (&rec.tag, run_end(rec)),
        RunUpdate::Failed { tag, error, .. } => (tag, RunEnd::Failed(error.clone())),
        _ => return None,
    };
    Some((tag.as_deref()?, end))
}

fn run_end(rec: &RunRecord) -> RunEnd {
    if rec.ok {
        return RunEnd::Done(rec.result.clone().unwrap_or_default());
    }
    rec.exited_after_reply()
        .map_or_else(|| RunEnd::Failed(why_failed(rec)), RunEnd::Exited)
}

fn why_failed(rec: &RunRecord) -> String {
    if rec.cancelled {
        return "cancelled".to_string();
    }
    let why = rec.error.clone().or(rec.result.clone());
    why.unwrap_or_else(|| "no reason given".to_string())
}

/// `scroll` moved by `delta`, kept within `lines`.
fn scrolled(scroll: usize, delta: isize, lines: usize) -> usize {
    scroll
        .saturating_add_signed(delta)
        .min(lines.saturating_sub(1))
}

/// Whether `text` starts with `word`, in any case.
fn starts_with_word(text: &str, word: &str) -> bool {
    text.to_lowercase().starts_with(&word.to_lowercase())
}

/// Whether `/word` is the start of the skill's name, with or without its plugin's.
fn skill_fits(skill: &Skill, word: &str) -> bool {
    let fits = |name: &str| starts_with_word(&format!("/{name}"), word);
    fits(&skill.name) || (skill.name.contains(':') && fits(skill.short_name()))
}

/// The ending of a word for `n` of something.
pub(crate) fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// The log line for uncommitted work stashed before a ship stage's first ticket.
fn stashed_note(stashed: &crate::ship::Stashed) -> String {
    const SHOWN: usize = 3;
    let n = stashed.files.len();
    let mut names = stashed.files[..n.min(SHOWN)].join(", ");
    if n > SHOWN {
        names.push_str(&format!(" and {} more", n - SHOWN));
    }
    format!(
        "Stashed {n} uncommitted {} left in the folder ({names}) so the first ticket starts \
         clean. To get them back: {}",
        if n == 1 { "file" } else { "files" },
        stashed.restore_command()
    )
}

fn short_bubble_text(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let cleaned = line.trim_start_matches("[tool] ");
    const MAX_CHARS: usize = 32;
    if cleaned.chars().count() <= MAX_CHARS {
        cleaned.to_string()
    } else {
        let mut s: String = cleaned.chars().take(MAX_CHARS - 1).collect();
        s.push('…');
        s
    }
}

/// The local time of day, `HH:MM:SS` (UTC where the local zone can't be read).
fn wall_clock() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let now = DateTime::local(secs);
    format!("{:02}:{:02}:{:02}", now.hour, now.minute, now.second)
}

/// What a review, fix or nit reply on `stage` comes to, its outcome first so a bubble shows
/// it: the verdict (`passed`, `passed with nits`, `blocked`, `no verdict`), the fix round
/// (`fix 1/2`) or `nit round`, then a review's first finding or another reply's first point.
/// `round` is the fix round the reply answers. `None` for other runs.
fn digest(kind: RunKind, reply: &str, round: u32, stage: &PipelineStageConfig) -> Option<String> {
    let (outcome, point) = match kind {
        RunKind::Review => {
            let verdict = counted_verdict(reply, stage.nit_round);
            (verdict_word(verdict).into(), first_finding(reply, verdict))
        }
        RunKind::Fix => (
            format!("fix {round}/{}", stage.max_fix_rounds),
            first_point(reply.lines()),
        ),
        RunKind::Nits => ("nit round".into(), first_point(reply.lines())),
        RunKind::Work => return None,
    };
    let point = first_line(point.unwrap_or("(nothing said)"));
    Some(format!("{outcome} · {point}"))
}

/// The verdict of a review as its stage counts it: without a nit round, `pass with nits` is
/// a pass.
fn counted_verdict(reply: &str, nit_round: bool) -> Option<Verdict> {
    match crate::pipeline::verdict(reply)? {
        Verdict::PassWithNits if !nit_round => Some(Verdict::Pass),
        verdict => Some(verdict),
    }
}

/// A verdict in the log.
fn verdict_word(verdict: Option<Verdict>) -> &'static str {
    match verdict {
        Some(Verdict::PassWithNits) => "passed with nits",
        Some(Verdict::Pass) => "passed",
        Some(Verdict::Block) => "blocked",
        None => "no verdict",
    }
}

/// Whether a word, given in lower case, is one looked for.
type WordTest = fn(&str) -> bool;

/// Which heading a review lists the findings behind its verdict under: the first with a word
/// this accepts. The other verdicts have no such heading.
const FINDINGS_UNDER: [(Verdict, WordTest); 2] = [
    (Verdict::Block, |word| word == "must"),
    (Verdict::PassWithNits, |word| word.starts_with("nit")),
];

/// The finding that best says why a review gave its `verdict`: the first point below the
/// heading its findings are under (see [`FINDINGS_UNDER`]), or else the reply's first point.
/// "Below" is anywhere after that heading, as the findings may have headings of their own.
fn first_finding(reply: &str, verdict: Option<Verdict>) -> Option<&str> {
    let under = FINDINGS_UNDER.iter().find(|(v, _)| Some(*v) == verdict);
    under
        .and_then(|(_, names_it)| {
            let mut lines = reply.lines();
            lines.find(|l| is_section_heading(l.trim()) && has_word(l, *names_it))?;
            first_point(lines)
        })
        .or_else(|| first_point(reply.lines()))
}

/// A heading that starts a section. A `Verdict:` line may be formatted as a heading, but its
/// words (`pass with nits`) name the outcome, not what is below it.
fn is_section_heading(line: &str) -> bool {
    is_heading(line) && crate::pipeline::verdict(line).is_none()
}

/// Whether `accepts` takes a word of `line`.
fn has_word(line: &str, accepts: WordTest) -> bool {
    let line = line.to_lowercase();
    line.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(accepts)
}

/// The first of a reply's `lines` that says something: not blank, a heading or its `Verdict:`
/// line.
fn first_point<'a>(lines: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let says = |l: &&str| !l.is_empty() && !is_heading(l) && crate::pipeline::verdict(l).is_none();
    lines.map(str::trim).find(says)
}

/// A heading: a markdown one, or a line in bold, as agents often write them.
fn is_heading(line: &str) -> bool {
    is_hash_heading(line) || is_bold_heading(line)
}

/// A markdown heading: `#` to `######`, then a space or nothing.
fn is_hash_heading(line: &str) -> bool {
    let rest = line.trim_start_matches('#');
    rest.len() < line.len() && (rest.is_empty() || rest.starts_with(' '))
}

/// A line that is bold from start to end, unless its text is a list item: that is a point.
fn is_bold_heading(line: &str) -> bool {
    let bold = line.strip_prefix("**").and_then(|l| l.strip_suffix("**"));
    bold.is_some_and(|text| !text.contains("**") && !is_list_item(text))
}

/// Whether `text` starts with a markdown list marker (`-`, `*`, `1.` or `1)`) and a space.
fn is_list_item(text: &str) -> bool {
    let Some((marker, _)) = text.split_once(' ') else {
        return false;
    };
    let number = marker.strip_suffix(['.', ')']).unwrap_or("");
    let is_number = !number.is_empty() && number.chars().all(|c| c.is_ascii_digit());
    ["-", "*"].contains(&marker) || is_number
}

/// The feature `tickets` belong to, when they are local: a stage works one feature's.
fn feature_of(tickets: &[Ticket]) -> Option<&str> {
    tickets.first()?.name().feature
}

/// Why each of `skips` isn't worked, in one line.
fn reasons(skips: &[Skip]) -> String {
    let reasons: Vec<&str> = skips.iter().map(|s| s.reason.as_str()).collect();
    reasons.join("; ")
}

/// How many `tickets` start, for the issues `whose` names, and how many of them aren't
/// labelled: `2 ready-for-agent tickets for #67`, `1 ticket for #42 (not labelled
/// ready-for-agent)`, or `2 tickets for #42, #67 (1 not labelled ready-for-agent)`.
fn tickets_counted(tickets: &[Ticket], whose: &str) -> String {
    let label = crate::tickets::READY_LABEL;
    let (n, s) = (tickets.len(), plural(tickets.len()));
    match tickets.iter().filter(|t| t.unlabelled).count() {
        0 => format!("{n} {label} ticket{s}{whose}"),
        k if k == n => format!("{n} ticket{s}{whose} (not labelled {label})"),
        k => format!("{n} ticket{s}{whose} ({k} not labelled {label})"),
    }
}

/// What a chain does in a `phase` whose status is always the same.
fn phase_status(phase: Phase) -> &'static str {
    match phase {
        Phase::Review => "in review",
        Phase::Unlabelled => "asking about unlabelled tickets",
        _ => "waiting at the gate",
    }
}

/// All of a program's error on one line, without git's `hint:` lines. Git's reason isn't on
/// its first line: a rejected push starts with `To <url>`.
fn on_one_line(error: &str) -> String {
    let lines = error.lines().map(str::trim);
    let kept = lines.filter(|l| !l.is_empty() && !l.starts_with("hint:"));
    kept.collect::<Vec<_>>().join(" ")
}

/// The first line of `text`, cut to fit one activity-log line.
pub(crate) fn first_line(text: &str) -> &str {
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
    use crate::ship::Afterwards;

    /// Ticks until nobody is walking.
    fn arrive(app: &mut App) {
        for _ in 0..2000 {
            if app.agents.iter().all(|a| a.waypoints.is_empty()) {
                return;
            }
            app.on_tick();
        }
        panic!("agents never arrived");
    }

    /// The default team plus Kai: four agents.
    fn after(commands: &[&str]) -> App {
        let mut app = App::from_config(&StudioConfig::default());
        app.set_focus(Some(2));
        for command in commands {
            app.input.set(*command);
            app.submit_command();
        }
        app
    }

    #[test]
    fn every_built_in_has_one_name_and_takes_only_the_words_it_knows() {
        for (i, b) in BUILTINS.iter().enumerate() {
            assert!(BUILTINS[..i].iter().all(|a| a.name != b.name), "{}", b.name);
        }
        for command in [
            "cancel",
            "move dev",
            "gate a b",
            "coffee now",
            "diff a b",
            "output a b",
            "quit now",
        ] {
            let app = after(&[&format!("/hk:{command}")]);
            assert!(
                app.last_log().ends_with("isn't a Hakoniwa command"),
                "{command}"
            );
            assert!(!app.should_quit && !app.has_overlay());
        }
        assert!(after(&["/quit"]).should_quit);
    }

    #[test]
    fn diff_and_output_open_for_the_inspected_agent_or_the_named_one() {
        for (command, title) in [("/diff", "DIFF · Ren"), ("/diff mina", "DIFF · Mina")] {
            let app = after(&[command]);
            assert!(matches!(&app.overlay, Overlay::Diff { title: t, .. } if t == title));
        }
        for (command, idx) in [("/output", 2), ("/output mina", 1)] {
            let app = after(&[command]);
            assert!(matches!(&app.overlay, Overlay::Output { agent_idx, .. } if *agent_idx == idx));
        }
        for command in [
            "/diff nobody",
            "/output nobody",
            "/gate nobody",
            "/cancel nobody",
        ] {
            let app = after(&[command]);
            assert_eq!(app.last_log(), "[warn] Unknown agent 'nobody'");
            assert!(!app.has_overlay());
        }
        let mut empty = App::from_config(&StudioConfig {
            agents: Vec::new(),
            ..StudioConfig::default()
        });
        empty.input.set("/output");
        empty.submit_command();
        assert_eq!(empty.last_log(), "[warn] No agent to inspect");
    }

    #[test]
    fn coffee_sends_everyone_to_the_lounge_and_gate_the_second_agent() {
        let app = after(&["/coffee"]);
        assert!(app.agents.iter().all(|a| a.station == Station::Lounge));
        let app = after(&["/coffee", "/gate"]);
        let at_gate = |a: &IsometricAgent| a.station == Station::ApprovalGate;
        assert_eq!(app.agents.iter().position(at_gate), Some(1));
    }

    #[test]
    fn a_ticket_past_the_last_port_fails_the_stage_or_only_itself() {
        for (parallel, failed) in [
            (
                "",
                "tdd failed: #1 A: no free block of ports: slot 0 would go past port 65535 (see worktrees.port_base and port_block)",
            ),
            (
                "max_parallel = 1\n",
                "#1 A failed: no free block of ports: slot 0 would go past port 65535",
            ),
        ] {
            let mut app = App::from_config(
                &StudioConfig::parse_toml(&format!(
                    "[[agents]]\nid = \"dev\"\nharness = \"claude\"\n\n[worktrees]\n\n\
                     [[pipeline]]\nname = \"tdd\"\nrole = \"dev\"\nper_ticket = true\n{parallel}"
                ))
                .unwrap(),
            );
            // No config can ask for this; a slot far enough up gets there.
            let wt = app.worktrees.as_mut().unwrap();
            (wt.port_base, wt.port_block) = (65_535, 10);
            app.input.set("/pipeline go");
            app.submit_command();
            let listing = app.chain.as_ref().unwrap().listing.clone().unwrap();
            let ticket = Ticket {
                number: 1,
                title: "A".into(),
                parents: vec![],
                unlabelled: false,
                open_blockers: Some(Default::default()),
                local: None,
            };
            app.apply_ticket_list(&listing, Ok(vec![ticket].into()));
            assert!(
                app.logs.iter().any(|l| l.text.ends_with(failed)),
                "{failed}"
            );
        }
    }

    fn four_agents() -> App {
        let mut app = App::from_config(&StudioConfig::default());
        app.auto_spawn_agents = true;
        app.apply_event(
            crate::events::parse_jsonl_line(r#"{"agent":"kai","log":"hi"}"#)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(app.agents.len(), 4);
        app
    }

    #[test]
    fn four_agents_at_one_station_stand_apart_in_every_mode() {
        use crate::config::Station::*;
        for station in [Whiteboard, DevDesk, ServerRack, ApprovalGate, Lounge] {
            let mut app = four_agents();
            for idx in 0..4 {
                app.walk_agent(idx, station);
            }
            arrive(&mut app);
            let tiles: Vec<(f32, f32)> = app.agents.iter().map(|a| a.pos).collect();
            for (a, p) in tiles.iter().enumerate() {
                assert!(
                    (0.0..7.0).contains(&p.0) && (0.0..7.0).contains(&p.1),
                    "{station:?}: {p:?} is outside the room"
                );
                for q in &tiles[a + 1..] {
                    let d = ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt();
                    assert!(d >= 0.6, "{station:?}: {p:?} and {q:?} are {d:.2} apart");
                }
            }
            // HD draws from the same tiles; Native Pixel maps them into its own room.
            let px: Vec<(f32, f32)> = app.agents.iter().map(|a| (a.x, a.y)).collect();
            let uv: Vec<(f32, f32)> = app
                .agents
                .iter()
                .map(crate::micro_studio::agent_uv)
                .collect();
            for points in [&px, &uv] {
                for (a, p) in points.iter().enumerate() {
                    for q in &points[a + 1..] {
                        assert!(p != q, "{station:?}: two agents drawn at {p:?}");
                    }
                }
            }
            for (w, h) in [(46, 28), (78, 44), (160, 88)] {
                let (_, badges) =
                    crate::micro_studio::build_scene(w, h, &app.agents, 0, false, false);
                assert_eq!(badges.len(), 4);
                for (a, b) in badges.iter().enumerate() {
                    for c in &badges[a + 1..] {
                        let (b_end, c_end) = (
                            b.start_col + b.label.chars().count() as i32,
                            c.start_col + c.label.chars().count() as i32,
                        );
                        assert!(
                            b.row != c.row || b_end <= c.start_col || c_end <= b.start_col,
                            "{station:?} {w}x{h}: badges {b:?} and {c:?} overlap"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn agents_keep_their_spot_while_others_come_and_go() {
        let mut app = four_agents();
        for idx in 0..3 {
            app.walk_agent(idx, Station::DevDesk);
        }
        arrive(&mut app);
        let slots: Vec<usize> = app.agents[..3].iter().map(|a| a.slot).collect();
        assert_eq!(
            slots,
            [1, 0, 2],
            "Mina was home at the desk first, in spot 0"
        );
        let before: Vec<(f32, f32)> = app.agents.iter().map(|a| a.pos).collect();

        // Mina leaves: Sora and Ren stay exactly where they are.
        app.walk_agent(1, Station::Lounge);
        arrive(&mut app);
        assert_eq!(app.agents[0].pos, before[0]);
        assert_eq!(app.agents[2].pos, before[2]);

        // Kai arrives and takes the spot Mina left; nobody else moves.
        app.walk_agent(3, Station::DevDesk);
        arrive(&mut app);
        assert_eq!(app.agents[3].slot, 0);
        assert_eq!(app.agents[3].pos, before[1]);
        assert_eq!(app.agents[0].pos, before[0]);
        assert_eq!(app.agents[2].pos, before[2]);

        // Sent again to where it already is, an agent keeps its spot.
        app.walk_agent(2, Station::DevDesk);
        assert_eq!(app.agents[2].slot, 2);
        assert!(app.agents[2].waypoints.iter().all(|p| *p == before[2]));
    }

    #[test]
    fn agents_sharing_a_home_station_start_in_different_spots() {
        let mut cfg = StudioConfig::default();
        for a in &mut cfg.agents {
            a.station = Station::Lounge;
        }
        let app = App::from_config(&cfg);
        let slots: Vec<usize> = app.agents.iter().map(|a| a.slot).collect();
        assert_eq!(slots, [0, 1, 2]);
        assert_ne!(app.agents[0].pos, app.agents[1].pos);
    }
    use crate::config::AgentConfig;
    use crate::events::parse_jsonl_line;
    use crate::studio_renderer::AnimState;
    use std::time::{Duration, Instant};

    #[test]
    fn run_output_logs_bubbles_and_notifications_are_drawn_clean() {
        use crate::dispatch::RunUpdate;
        let mut app = App::from_config(&StudioConfig::default());
        app.notify = true;
        app.apply_run_update(&RunUpdate::Output {
            agent: "mina".into(),
            line: "\x1b[31mred\x1b[0m \x1b]52;c;cm0=\x07\u{202e}tail".into(),
        });
        assert_eq!(
            app.info[1].output.back().map(String::as_str),
            Some("red ⟨U+202E⟩tail")
        );
        let bubble = &app.info[1].bubble.as_ref().unwrap().text;
        assert!(!bubble.chars().any(char::is_control), "{bubble:?}");

        app.apply_event(event(
            r#"{"agent":"ren","log":"done \u001b[2J\u2066x\u2069","approval":"Push \u001b]0;t\u0007","branch":"main"}"#,
        ));
        let texts: Vec<_> = app.logs.iter().map(|l| l.text.clone()).collect();
        assert!(
            texts.iter().any(|t| t.ends_with("done ⟨U+2066⟩x⟨U+2069⟩")),
            "{texts:?}"
        );
        let notes = app.take_notifications();
        assert_eq!(notes, ["Approval needed: Push ␛]0;t␇"]);
        for line in app.logs.iter().map(|l| &l.text).chain(&notes) {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
    }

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
        app.input.set(text);
        app.submit_command();
    }

    fn run(agent: &str, prompt: &str, resume: bool) -> RunAction {
        RunAction::Agent(AgentAction::Run {
            agent: agent.into(),
            prompt: prompt.into(),
            resume,
            tag: None,
            folder: None,
            env: Vec::new(),
        })
    }

    fn texts(app: &App) -> Vec<&str> {
        app.visible_logs().iter().map(|e| e.text.as_str()).collect()
    }

    #[test]
    fn the_log_keeps_its_configured_history_with_times() {
        let cfg = StudioConfig::parse_toml("[studio]\nlog_history = 3\n").unwrap();
        let mut app = App::from_config(&cfg);
        for n in 0..5 {
            app.push_log(format!("line {n}"));
        }
        assert_eq!(texts(&app), ["line 2", "line 3", "line 4"]);
        let at = &app.logs.back().unwrap().at;
        let b = at.as_bytes();
        assert!(
            at.len() == 8 && b[2] == b':' && b[5] == b':',
            "HH:MM:SS, got {at:?}"
        );
    }

    #[test]
    fn a_line_belongs_to_the_agent_it_is_tagged_with() {
        let mut app = team();
        app.push_log("[Ren] tests pass".into());
        app.push_log("[qa-gemini] by id".into());
        app.push_log("[warn] nobody".into());
        app.push_log_for(Some(0), "[GATE] Mina asks".into());
        let owners: Vec<_> = app.logs.iter().rev().take(4).map(|e| e.agent).collect();
        assert_eq!(owners, [Some(0), None, Some(1), Some(1)]);
    }

    #[test]
    fn focusing_shows_only_that_agents_lines_and_cycles_back_to_all() {
        let mut app = team();
        app.push_log("[Mina] one".into());
        app.push_log("[Ren] two".into());
        app.push_log("[Mina] three".into());

        app.cycle_focus(false);
        assert_eq!(app.focus, Some(0));
        assert!(app.agents[0].focused && !app.agents[1].focused);
        assert!(texts(&app).iter().all(|t| t.starts_with("[Mina]")));
        assert!(texts(&app).ends_with(&["[Mina] one", "[Mina] three"]));

        app.cycle_focus(false);
        assert_eq!(app.focus, Some(1));
        assert_eq!(*texts(&app).last().unwrap(), "[Ren] two");

        app.cycle_focus(true);
        app.cycle_focus(true);
        assert_eq!(app.focus, None, "back past the first agent is everyone");
        assert!(app.agents.iter().all(|a| !a.focused));
        app.cycle_focus(true);
        assert_eq!(app.focus, Some(3), "and back again wraps to the last");
        app.cycle_focus(false);
        assert_eq!(app.focus, None, "forward past the last agent is everyone");
    }

    #[test]
    fn a_scrolled_log_stays_put_as_lines_arrive_and_end_follows_again() {
        let mut app = App::from_config(&StudioConfig::default());
        let start = app.logs.len();
        for n in 0..10 {
            app.push_log(format!("line {n}"));
        }
        app.scroll_log(3);
        assert_eq!(app.log_scroll, 3);
        app.push_log("line 10".into());
        assert_eq!(app.log_scroll, 4, "the same lines stay in view");

        app.scroll_log(1000);
        assert_eq!(app.log_scroll, start + 10, "stops at the oldest line");
        app.scroll_log(-2);
        assert_eq!(app.log_scroll, start + 8);
        app.scroll_log(isize::MIN);
        assert_eq!(app.log_scroll, 0, "End follows the newest again");
        app.push_log("line 11".into());
        assert_eq!(app.log_scroll, 0);

        app.scroll_log(5);
        app.cycle_focus(false);
        assert_eq!(app.log_scroll, 0, "changing focus jumps to the newest");
    }

    #[test]
    fn a_scrolled_log_ignores_lines_it_does_not_show() {
        let mut app = team();
        for n in 0..4 {
            app.push_log(format!("[Mina] {n}"));
        }
        app.set_focus(Some(0));
        app.scroll_log(2);
        app.push_log("[Ren] elsewhere".into());
        assert_eq!(app.log_scroll, 2);
        app.push_log("[Mina] more".into());
        assert_eq!(app.log_scroll, 3);
    }

    #[test]
    fn the_inspector_knows_how_long_an_agent_has_been_at_its_station() {
        let mut app = team();
        let t0 = Instant::now();
        settle(&mut app, t0);
        let before = app.station_duration(0).unwrap();
        settle(&mut app, secs(t0, 30));
        assert!(app.station_duration(0).unwrap() >= before + Duration::from_secs(30));

        app.send_agent_to(0, Station::ApprovalGate);
        settle(&mut app, secs(t0, 31));
        assert_eq!(app.info[0].station_since.unwrap().0, Station::ApprovalGate);
        settle(&mut app, secs(t0, 40));
        let at_gate = app.station_duration(0).unwrap();
        assert!(at_gate <= Duration::from_secs(9), "{at_gate:?}");
    }

    #[test]
    fn the_inspector_keeps_the_branch_and_the_last_run() {
        use crate::dispatch::{RunRecord, RunUpdate};
        let mut app = team();
        app.apply_event(event(
            r#"{"request_id":"req_a","agent":"dev-claude","approval":"Run ls","branch":"feat/x"}"#,
        ));
        assert_eq!(app.info[0].branch.as_deref(), Some("feat/x"));

        let rec = RunRecord {
            v: 1,
            agent: "dev-claude".into(),
            run_id: None,
            prompt: "p".into(),
            ok: true,
            cancelled: false,
            session_id: Some("s1".into()),
            exit_code: Some(0),
            is_error: None,
            subtype: None,
            result: Some("All done".into()),
            cost_usd: None,
            cost_estimated: false,
            session_tokens: None,
            started_at_ms: None,
            duration_ms: None,
            queued_ms: None,
            error: None,
            tag: None,
        };
        app.apply_run_update(&RunUpdate::Finished(Box::new(rec.clone())));
        assert_eq!(app.info[0].last_run, Some(rec));
        assert_eq!(app.logs.back().unwrap().agent, Some(0));
    }

    fn skill(name: &str, claude: bool, gemini: bool) -> crate::skills::Skill {
        crate::skills::Skill {
            name: name.into(),
            description: format!("about {name}"),
            source: crate::skills::Source::Project,
            claude,
            gemini,
            folder: std::path::PathBuf::new(),
        }
    }

    fn with_skills(skills: Vec<crate::skills::Skill>) -> App {
        let mut app = team();
        app.skills = SkillIndex { skills };
        app
    }

    #[test]
    fn a_skill_goes_to_the_named_agent_worded_for_its_harness() {
        let mut app = with_skills(vec![
            skill("tdd", true, true),
            skill("pocock:grill", true, false),
        ]);
        command(&mut app, "/tdd add a parser @dev");
        command(&mut app, "/tdd @qa add a parser");
        command(&mut app, "/grill the plan @Mina");
        assert_eq!(
            app.take_run_actions(),
            [
                run("dev-claude", "/tdd add a parser", false),
                run("qa-gemini", "Use the `tdd` skill: add a parser", false),
                run("dev-claude", "/pocock:grill the plan", false),
            ]
        );
    }

    #[test]
    fn a_skill_without_a_target_goes_to_the_inspected_agent() {
        let mut app = with_skills(vec![skill("tdd", true, true)]);
        command(&mut app, "/tdd add a parser");
        assert!(app.take_run_actions().is_empty());
        assert!(
            app.last_log().contains("Who should do /tdd?"),
            "{}",
            app.last_log()
        );

        app.set_focus(Some(0));
        command(&mut app, "/tdd add a parser");
        assert_eq!(
            app.take_run_actions(),
            [run("dev-claude", "/tdd add a parser", false)]
        );
    }

    #[test]
    fn a_skill_only_goes_to_an_agent_whose_harness_can_see_it() {
        let mut app = with_skills(vec![skill("claude-only", true, false)]);
        command(&mut app, "/claude-only @qa");
        assert!(
            app.last_log()
                .contains("Ren (gemini) can't see /claude-only"),
            "{}",
            app.last_log()
        );
        command(&mut app, "/claude-only @Kai");
        assert!(
            app.last_log().contains("Kai has no harness"),
            "{}",
            app.last_log()
        );
        command(&mut app, "/claude-only @nobody");
        assert!(app.last_log().contains("Unknown agent"));
        assert!(app.take_run_actions().is_empty());
    }

    #[test]
    fn a_skill_named_like_a_built_in_wins_and_hk_reaches_the_built_in() {
        let mut app = with_skills(vec![skill("run", true, false)]);
        command(&mut app, "/run the tests @dev");
        assert_eq!(
            app.take_run_actions(),
            [run("dev-claude", "/run the tests", false)]
        );

        command(&mut app, "/hk:run @dev the tests");
        assert_eq!(
            app.take_run_actions(),
            [run("dev-claude", "the tests", false)]
        );
        command(&mut app, "/hk:gate Ren");
        assert!(app.agents[1].is_alert);
        command(&mut app, "/hk:nope");
        assert!(app.last_log().contains("/hk:nope isn't a Hakoniwa command"));
    }

    /// Every log line since the app was made, without what it says at the start.
    fn logged(app: &App) -> Vec<&str> {
        let texts = app.logs.iter().map(|l| l.text.as_str());
        texts.filter(|t| !t.contains("] Ready at ")).collect()
    }

    #[test]
    fn a_phrase_gives_work_and_says_which_command_it_was() {
        let mut app = team();
        for (line, short, action) in [
            (
                "@mina fix the flaky test.",
                "/run @mina fix the flaky test.",
                run("dev-claude", "fix the flaky test.", false),
            ),
            (
                "Ask @qa to stop logging tokens",
                "/run @qa stop logging tokens",
                run("qa-gemini", "stop logging tokens", false),
            ),
            (
                "continue @dev-claude add a test",
                "/resume @dev-claude add a test",
                run("dev-claude", "add a test", true),
            ),
        ] {
            command(&mut app, line);
            assert_eq!(app.take_run_actions(), [action], "{line}");
            let said = format!("> {line} → {short}");
            assert!(logged(&app).contains(&&said[..]), "{said}");
        }
    }

    #[test]
    fn a_phrase_shows_what_its_command_shows() {
        for (line, short) in [
            ("show diff", "/diff"),
            ("show mina's diff", "/diff @mina"),
            ("show logs", "/output"),
            ("output of mina", "/output @mina"),
            ("show reviews", "/reviews"),
            ("show @mina reviews", "/reviews @mina"),
            ("pipeline status", "/pipeline"),
        ] {
            let (said, typed) = (after(&[line]), after(&[short]));
            let shown = |app: &App| format!("{:?} {:?}", app.overlay, app.focus);
            assert_eq!(shown(&said), shown(&typed), "{line}");
            let mut expected = logged(&typed);
            let first = format!("> {line} → {short}");
            expected.insert(0, &first);
            assert_eq!(logged(&said), expected);
        }
    }

    #[test]
    fn a_phrase_warns_about_its_agent_as_its_command_does() {
        for (line, warning) in [
            ("@nobody fix it", "[warn] Unknown agent '@nobody'"),
            ("show nobody's diff", "[warn] Unknown agent '@nobody'"),
            ("stop nobody", "[warn] Unknown agent '@nobody'"),
            (
                "@reviewer stop",
                "[warn] '@reviewer' matches Kai, Aki; name one of them",
            ),
            (
                "@reviewer fix it",
                "[warn] '@reviewer' matches Kai, Aki; name one of them",
            ),
            (
                "logs of reviewer",
                "[warn] '@reviewer' matches Kai, Aki; name one of them",
            ),
        ] {
            let mut app = team();
            command(&mut app, line);
            assert_eq!(app.last_log(), warning, "{line}");
            assert!(did_nothing(&mut app), "{line}");
        }
        // Kai has no harness. What starts the runs says so, for the same run asked for.
        for (line, short) in [
            ("@kai fix it", "/run @kai fix it"),
            ("resume @kai fix it", "/resume @kai fix it"),
        ] {
            let (mut said, mut typed) = (team(), team());
            command(&mut said, line);
            command(&mut typed, short);
            assert_eq!(said.take_run_actions(), typed.take_run_actions(), "{line}");
        }
    }

    const NOT_UNDERSTOOD: &str =
        "Not understood. Start with @agent to give someone work, or press / for commands.";

    /// Nothing was started, shown or asked.
    fn did_nothing(app: &mut App) -> bool {
        app.take_run_actions().is_empty() && !app.has_overlay() && app.approvals.is_empty()
    }

    #[test]
    fn a_line_that_is_no_phrase_is_logged_with_a_hint_and_runs_nothing() {
        for (line, hint) in [
            ("shwo diff", "Did you mean /diff?"),
            ("show mina's dif", "Did you mean /diff @mina?"),
            // Several agents have this role, so the command will ask for one of them.
            ("shwo reviewer's logs", "Did you mean /output @reviewer?"),
            ("aks @mina to fix it", "Did you mean /run @mina fix it?"),
            ("@mina", "What should Mina do? Add it after @mina"),
            ("@dev!", "What should Mina do? Add it after @dev"),
            ("resume @mina", "What should Mina do? Add it after @mina"),
            ("@nobody", "[warn] Unknown agent '@nobody'"),
            ("ask @mina to stop", "Did you mean /cancel @mina?"),
            ("stop pipelin", "Did you mean /pipeline stop?"),
            ("don't stop mina", NOT_UNDERSTOOD),
            ("stop", NOT_UNDERSTOOD),
            ("shwo nobody's diff", NOT_UNDERSTOOD),
            ("why did @ren block this?", NOT_UNDERSTOOD),
            ("mina fix the test", NOT_UNDERSTOOD),
            ("resume mina", NOT_UNDERSTOOD),
            // An agent has this role.
            ("continue the reviewer", NOT_UNDERSTOOD),
            ("show diff of the parser", NOT_UNDERSTOOD),
            ("the login page is slow", NOT_UNDERSTOOD),
        ] {
            let mut app = team();
            command(&mut app, line);
            assert_eq!(logged(&app), [&format!("> {line}"), hint]);
            assert!(did_nothing(&mut app), "{line}");
            app.edit(|input| input.older());
            assert_eq!(app.input.around_cursor(), (line, ""), "↑ brings it back");
        }
    }

    #[test]
    fn law_a_line_that_is_no_phrase_runs_and_asks_nothing() {
        let lines = crate::phrases::tests::random_lines(10_000);
        let mut hinted = 0;
        for line in lines {
            let mut app = team();
            let stands_for =
                crate::phrases::command_for(&line, app.ticket_stage(), |name| app.is_agent(name));
            if line.starts_with('/') || line.is_empty() || stands_for.is_some() {
                continue;
            }
            command(&mut app, &line);
            assert_eq!(logged(&app)[0], format!("> {line}"));
            assert_eq!(logged(&app).len(), 2, "one hint: {line}");
            assert!(did_nothing(&mut app), "{line}");
            hinted += usize::from(app.last_log().starts_with("Did you mean"));
        }
        assert!(hinted > 20, "the lines must reach the hints: {hinted}");
    }

    #[test]
    fn skills_and_agent_commands_come_before_phrases_but_never_get_one() {
        let mut app = with_skills(vec![skill("diff", true, true)]);
        app.set_focus(Some(0));
        command(&mut app, "show diff");
        assert!(matches!(&app.overlay, Overlay::Diff { title, .. } if title == "DIFF · Mina"));
        assert!(app.take_run_actions().is_empty());

        app.agents[0].command = Some("show".into());
        command(&mut app, "show diff");
        assert_eq!(
            app.take_run_actions(),
            [run("dev-claude", "show diff", false)]
        );
    }

    fn matched(phrase: &str) -> PlainLine {
        PlainLine::Matched {
            phrase: phrase.into(),
        }
    }

    fn unmatched(line: &str, reason: Misfit, commands: &[&str]) -> PlainLine {
        PlainLine::Unmatched {
            line: line.into(),
            reason,
            commands: commands.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn a_line_that_is_no_phrase_is_saved_with_the_commands_its_hint_named() {
        for (line, commands) in [
            ("shwo  the diff", &["/diff"][..]),
            ("ask @mina to stop", &["/cancel @mina"]),
            ("the login page is slow", &[]),
            ("@mina", &[]),
            // Not even a phrase with an unknown agent: it doesn't say what to do.
            ("@nobody", &[]),
        ] {
            let mut app = team();
            command(&mut app, line);
            let saved = unmatched(line, Misfit::NoPhrase, commands);
            assert_eq!(app.take_plain_lines(), [saved]);
            assert_eq!(app.take_plain_lines(), [], "it is handed on once");
        }
    }

    #[test]
    fn a_phrase_about_an_unknown_agent_is_saved_as_not_understood() {
        for line in [
            "show me  the diff",
            "stop working",
            "@nobody fix it",
            "resume @nobody fix it",
        ] {
            let mut app = team();
            command(&mut app, line);
            assert!(app.last_log().starts_with("[warn] Unknown agent"), "{line}");
            let saved = unmatched(line, Misfit::UnknownAgent, &[]);
            assert_eq!(app.take_plain_lines(), [saved]);
        }
    }

    #[test]
    fn an_understood_line_is_counted_under_its_phrase() {
        for (line, phrase) in [
            ("@mina fix the login", "@agent"),
            ("show MINA'S diff, please", "show @agent diff"),
            ("show diff", "show diff"),
            // Found by its name, as `/run @@mina` finds it.
            ("@@mina fix it", "@agent"),
            // Refused, but not for an unknown agent: two have this role, and Kai no harness.
            ("logs of reviewer", "logs of @agent"),
            ("@reviewer stop", "@agent stop"),
            ("@kai fix it", "@agent"),
            ("work on #67", "work on"),
        ] {
            let mut app = team();
            command(&mut app, line);
            assert_eq!(app.take_plain_lines(), [matched(phrase)], "{line}");
        }
    }

    #[test]
    fn a_phrase_that_asks_is_counted_once_whatever_the_answer() {
        for accepted in [true, false] {
            let mut app = team();
            command(&mut app, "stop mina");
            app.approve(accepted);
            assert_eq!(app.take_plain_lines(), [matched("stop @agent")]);
        }
    }

    #[test]
    fn commands_and_empty_lines_are_not_plain_lines() {
        let mut app = team();
        app.agents[0].command = Some("show".into());
        for line in [
            "/diff",
            "/hk:diff",
            "/nonsense @mina",
            "/",
            "show diff",
            "",
            "  ",
        ] {
            command(&mut app, line);
            assert_eq!(app.take_plain_lines(), [], "{line:?}");
        }
    }

    /// Says from the log alone, which says what happened, where each line belongs.
    #[test]
    fn law_a_plain_line_is_either_matched_or_unmatched_and_any_other_neither() {
        let (mut understood, mut strangers, mut misfits, mut others) = (0, 0, 0, 0);
        for line in crate::phrases::tests::random_lines(10_000) {
            let mut app = team();
            command(&mut app, &line);
            let saved = app.take_plain_lines();
            if line.is_empty() || line.starts_with('/') {
                assert_eq!(saved, [], "{line}");
                others += 1;
                continue;
            }
            let log = logged(&app);
            let is_phrase = log[0].starts_with(&format!("> {line} → /"));
            let stranger = log.iter().any(|l| l.contains("Unknown agent"));
            match &saved[..] {
                [PlainLine::Matched { .. }] => {
                    assert!(is_phrase && !stranger, "{line}");
                    understood += 1;
                }
                [
                    PlainLine::Unmatched {
                        line: l, reason, ..
                    },
                ] => {
                    assert_eq!(l, &line);
                    assert!(!is_phrase || stranger, "{line}");
                    let expected = [Misfit::NoPhrase, Misfit::UnknownAgent][usize::from(is_phrase)];
                    assert_eq!(*reason, expected, "{line}");
                    strangers += usize::from(is_phrase);
                    misfits += usize::from(!is_phrase);
                }
                _ => panic!("{line} is saved once, not as {saved:?}"),
            }
        }
        let reached = [understood, strangers, misfits, others];
        assert!(reached.iter().all(|n| *n > 50), "{reached:?}");
    }

    /// The requests in the approval bar, the one that `Y` answers first.
    fn questions(app: &App) -> Vec<&str> {
        app.waiting_requests().map(|r| &r.summary[..]).collect()
    }

    fn cancel_mina() -> RunAction {
        RunAction::Agent(AgentAction::Cancel {
            agent: "dev-claude".into(),
        })
    }

    #[test]
    fn a_phrase_that_stops_or_cleans_asks_and_only_y_runs_its_command() {
        for (line, short) in [
            ("stop mina", "/cancel @mina"),
            ("Cancel @mina!", "/cancel @mina"),
            ("@mina stop", "/cancel @mina"),
            ("@mina stop, please", "/cancel @mina"),
            ("@mina cancel", "/cancel @mina"),
            ("stop the pipeline", "/pipeline stop"),
            ("cancel pipeline", "/pipeline stop"),
            ("clean worktrees", "/pipeline clean"),
            ("please clean up the worktrees", "/pipeline clean"),
        ] {
            let ask = |answer: bool| {
                let mut app = pool_app("");
                app.agents[0].name = "Mina".into();
                command(&mut app, line);
                assert_eq!(questions(&app), [format!("Run {short}?")], "{line}");
                let said = [
                    format!("> {line} → {short}"),
                    format!("[GATE] Run {short}?"),
                ];
                assert!(logged(&app).ends_with(&[&said[0], &said[1]]), "{line}");
                assert!(app.take_run_actions().is_empty(), "{line}");
                assert!(app.approve(answer).is_none(), "nothing to record");
                assert_eq!(app.approval_count(), 0);
                app
            };
            let mut no = ask(false);
            assert_eq!(no.last_log(), format!("[REJECTED] Run {short}?"));
            assert!(did_nothing(&mut no), "{line}");

            let mut typed = pool_app("");
            typed.agents[0].name = "Mina".into();
            let before = typed.logs.len();
            command(&mut typed, short);
            let mut yes = ask(true);
            assert_eq!(yes.take_run_actions(), typed.take_run_actions(), "{line}");
            let approved = format!("[APPROVED] Run {short}?");
            let mut expected = vec![&approved[..]];
            expected.extend(typed.logs.iter().skip(before).map(|l| &l.text[..]));
            assert!(logged(&yes).ends_with(&expected), "{:?}", logged(&yes));
        }
    }

    #[test]
    fn a_phrase_about_issues_asks_and_only_y_starts_the_pipeline() {
        for (app, line, short) in [
            (
                ticket_app as fn() -> App,
                "work on #67",
                "/pipeline --from tdd #67",
            ),
            (
                ticket_app,
                "Implement #67 and #68, please",
                "/pipeline --from tdd #67 #68",
            ),
            (chain_app, "build issue 67", "/pipeline #67"),
        ] {
            let asked = || {
                let mut app = app();
                command(&mut app, line);
                assert_eq!(questions(&app), [format!("Run {short}?")]);
                assert!(app.chain.is_none() && app.take_run_actions().is_empty());
                app
            };
            let mut no = asked();
            no.approve(false);
            assert!(no.chain.is_none() && did_nothing(&mut no), "{line}");

            let (mut yes, mut typed) = (asked(), app());
            yes.approve(true);
            command(&mut typed, short);
            assert!(yes.chain.is_some(), "{line}");
            assert_eq!(statuses(&yes), statuses(&typed), "{line}");
            assert_eq!(yes.last_log(), typed.last_log(), "{line}");
            let started = |app: &App| app.chain.as_ref().map(|c| (c.first, c.input.clone()));
            assert_eq!(started(&yes), started(&typed), "{line}");
        }
    }

    #[test]
    fn a_phrases_question_gets_no_always_allow_rule() {
        let mut app = team();
        for agent in ["*", "dev-claude"] {
            app.allow_rules.push(AllowRule {
                agent: agent.into(),
                pattern: AllowPattern::WorkspaceEdits,
            });
        }
        command(&mut app, "stop mina");
        assert_eq!(questions(&app), ["Run /cancel @mina?"], "no rule answers");
        let req = app.current_approval().unwrap();
        assert!(!app.can_always_allow(req) && !app.can_change_scope(req));
        app.answer_key('s');
        assert_eq!(app.answer_key('a'), [], "nothing to record");
        assert_eq!(app.take_run_actions(), [cancel_mina()], "it runs once");
        assert_eq!(app.allow_rules.len(), 2, "no rule saved");
        command(&mut app, "stop mina");
        assert_eq!(app.approval_count(), 1, "asked again");
    }

    #[test]
    fn a_phrases_question_waits_behind_older_requests_and_a_new_one_replaces_it() {
        let mut app = team();
        for (id, before) in [
            ("r1", "(1 request comes before it)"),
            ("r2", "(2 requests come before it)"),
        ] {
            let line = format!(r#"{{"request_id":"{id}","agent":"qa-gemini","approval":"{id}"}}"#);
            app.apply_event(parse_jsonl_line(&line).unwrap().unwrap());
            command(&mut app, "stop mina");
            let asked = format!("[GATE] Run /cancel @mina? {before}");
            assert_eq!(app.last_log(), asked);
        }
        assert_eq!(questions(&app), ["r1", "r2", "Run /cancel @mina?"]);
        command(&mut app, "stop ren");
        assert_eq!(questions(&app), ["r1", "r2", "Run /cancel @ren?"]);
        let withdrawn = "[GATE] withdrawn: Run /cancel @mina?";
        assert!(logged(&app).contains(&withdrawn));
        // A name that is wrong asks nothing, so it replaces nothing.
        command(&mut app, "stop nobody");
        assert_eq!(app.approval_count(), 3);

        for id in ["r1", "r2"] {
            let decision = app.approve(true).unwrap();
            assert_eq!(decision.request_id.as_deref(), Some(id));
            assert!(app.take_run_actions().is_empty());
        }
        assert!(app.approve(true).is_none());
        let cancel = AgentAction::Cancel {
            agent: "qa-gemini".into(),
        };
        assert_eq!(app.take_run_actions(), [RunAction::Agent(cancel)]);
    }

    #[test]
    fn an_event_never_answers_a_phrases_question() {
        let mut app = team();
        let event =
            |app: &mut App, line: &str| app.apply_event(parse_jsonl_line(line).unwrap().unwrap());
        command(&mut app, "stop mina");
        assert!(event(&mut app, r#"{"resolve":true}"#).is_none());
        assert_eq!(questions(&app), ["Run /cancel @mina?"]);
        assert!(app.take_run_actions().is_empty());

        // It still answers the oldest of the others.
        event(&mut app, r#"{"request_id":"r1","approval":"Deploy"}"#);
        let decision = event(&mut app, r#"{"resolve":true}"#).unwrap();
        assert_eq!(decision.request_id.as_deref(), Some("r1"));
        assert_eq!(questions(&app), ["Run /cancel @mina?"]);
    }

    #[test]
    fn the_open_requests_scroll_to_the_top_only_when_the_first_one_is_answered() {
        let mut app = team();
        let event =
            |app: &mut App, line: &str| app.apply_event(parse_jsonl_line(line).unwrap().unwrap());
        let scroll = |app: &App| match app.overlay {
            Overlay::List { scroll, .. } => scroll,
            _ => None,
        };
        command(&mut app, "stop mina");
        for id in ["r1", "r2"] {
            let line = format!(r#"{{"request_id":"{id}","approval":"Deploy"}}"#);
            event(&mut app, &line);
        }
        app.open_requests();
        app.scroll_overlay(-3);
        event(&mut app, r#"{"resolve":true}"#).unwrap();
        assert_eq!(questions(&app), ["Run /cancel @mina?", "Deploy"]);
        assert_eq!(scroll(&app), Some(3), "r1 waited behind the question");
        app.approve(false);
        assert_eq!(scroll(&app), Some(0), "the question was the first");
    }

    #[test]
    fn y_on_a_phrases_question_meets_the_refusals_of_that_moment() {
        let mut app = pool_app("");
        command(&mut app, "clean worktrees");
        command(&mut app, "/pipeline build the parser");
        app.take_run_actions();
        app.approve(true);
        assert!(app.last_log().contains("can't clean while the chain runs"));
        assert!(app.take_run_actions().is_empty());

        let mut app = pool_app("");
        command(&mut app, "work on #67");
        command(&mut app, "/pipeline build the parser");
        app.take_run_actions();
        app.approve(true);
        let refused = "already running (spec); /pipeline stop first";
        assert!(app.last_log().ends_with(refused), "{}", app.last_log());
        assert!(app.take_run_actions().is_empty());
        assert_eq!(app.chain.as_ref().unwrap().input, "build the parser");
    }

    #[test]
    fn a_question_about_stopping_a_pipeline_goes_when_that_pipeline_ends() {
        // It is stopped, or its run fails.
        for ends in [
            (|app, _| command(app, "/pipeline stop")) as fn(&mut App, &str),
            |app, tag| finish(app, "dev", tag, false, "no"),
        ] {
            let mut app = chain_app();
            command(&mut app, "/pipeline fix login");
            let tag = runs_asked(&mut app)[0].2.clone();
            command(&mut app, "stop pipeline");
            assert_eq!(questions(&app), ["Run /pipeline stop?"]);
            ends(&mut app, &tag);
            assert!(app.chain.is_none());
            assert_eq!(app.approval_count(), 0);
            assert_eq!(app.last_log(), "[GATE] withdrawn: Run /pipeline stop?");
        }

        // Another question of a phrase stays.
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        command(&mut app, "clean worktrees");
        command(&mut app, "/pipeline stop");
        assert_eq!(questions(&app), ["Run /pipeline clean?"]);
    }

    #[test]
    fn a_question_about_stopping_goes_with_a_pipeline_that_never_started() {
        for ends in [
            (|app, _| command(app, "/pipeline stop")) as fn(&mut App, &str),
            |app, tag| app.apply_plans_ready(tag, Err("no git".into())),
        ] {
            let mut app = chain_app();
            app.start_after_plans("plans".into(), 0, "fix login");
            let tag = app.starting.as_ref().unwrap().tag.clone();
            command(&mut app, "stop pipeline");
            assert_eq!(app.approval_count(), 1);
            ends(&mut app, &tag);
            assert!(app.starting.is_none());
            assert_eq!(app.approval_count(), 0);
        }
    }

    #[test]
    fn a_phrases_question_and_the_pipelines_own_are_answered_apart() {
        const GATE: &str = "Pipeline: spec is done. Go on to tdd?";
        let at_gate = |app: &mut App| {
            let (agent, _, tag) = runs_asked(app)[0].clone();
            finish(app, &agent, &tag, true, PASS);
        };
        // The pipeline asked first.
        let mut app = replied("spec", "Spec.");
        at_gate(&mut app);
        command(&mut app, "stop pipeline");
        assert_eq!(questions(&app), [GATE, "Run /pipeline stop?"]);
        app.approve(true);
        assert_eq!(questions(&app), ["Run /pipeline stop?"]);
        assert_eq!(runs_asked(&mut app)[0].0, "dev", "on to tdd");
        app.approve(true);
        assert!(app.chain.is_none(), "stopped");

        // The phrase did.
        for (answer, left) in [(false, &[GATE][..]), (true, &[])] {
            let mut app = replied("spec", "Spec.");
            command(&mut app, "stop pipeline");
            at_gate(&mut app);
            assert_eq!(questions(&app), ["Run /pipeline stop?", GATE]);
            app.approve(answer);
            assert_eq!(questions(&app), left);
            assert!(runs_asked(&mut app).is_empty(), "the gate wasn't answered");
        }
    }

    #[test]
    fn law_every_command_a_phrase_stands_for_is_one_hakoniwa_takes() {
        let lines = crate::phrases::tests::random_lines(20_000);
        let commands = lines
            .iter()
            .filter_map(|l| crate::phrases::command_for(l, Some("tdd"), |_| true));
        let commands: HashSet<String> = commands.map(|c| c.line).collect();
        assert!(commands.len() > 50, "{commands:?}");
        for command in commands {
            let mut app = team();
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(app.run_builtin(&words), "{command}");
            assert!(!app.last_log().starts_with("[warn] usage:"), "{command}");
        }
    }

    #[test]
    fn any_other_slash_command_is_sent_to_the_agent_as_typed() {
        let mut app = team();
        command(&mut app, "/code-review the diff @dev");
        assert_eq!(
            app.take_run_actions(),
            [run("dev-claude", "/code-review the diff", false)]
        );
        command(&mut app, "/code-review");
        assert!(app.last_log().contains("Who should do /code-review?"));
        command(&mut app, "/code-review @Kai");
        assert!(app.last_log().contains("Kai has no harness"));
        command(&mut app, "just words");
        assert_eq!(logged(&app).iter().rev().nth(1), Some(&"> just words"));
        assert!(app.take_run_actions().is_empty());
    }

    fn texts_of(app: &App) -> Vec<String> {
        app.completions().into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn slash_completes_commands_and_skills_with_descriptions() {
        let mut app = with_skills(vec![
            skill("gate", true, false),
            skill("pocock:tdd", true, false),
            skill("review", true, true),
        ]);
        app.input.set("/");
        let all = app.completions();
        assert!(
            all.iter()
                .any(|c| c.text == "/run" && c.detail.contains("start an agent's work"))
        );
        assert!(
            all.iter().any(|c| c.text == "/hk:gate"),
            "a shadowed built-in shows its full name"
        );
        assert!(
            !all.iter()
                .any(|c| c.text == "/gate" && c.detail.contains("approval"))
        );
        assert!(
            all.iter()
                .any(|c| c.text == "/gate" && c.detail == "about gate")
        );
        assert!(
            all.iter()
                .any(|c| c.text == "/pocock:tdd" && c.detail == "about pocock:tdd")
        );

        app.input.set("/td");
        assert_eq!(
            texts_of(&app),
            ["/pocock:tdd"],
            "a plugin skill by its own name"
        );
        app.input.set("/RE");
        assert_eq!(texts_of(&app), ["/resume", "/reviews", "/review"]);
        app.input.set("/hk:");
        assert!(texts_of(&app).iter().all(|t| t.starts_with("/hk:")));
        app.input.set("/review");
        assert_eq!(
            texts_of(&app),
            ["/review", "/reviews"],
            "the typed one first"
        );
        app.input.set("/reviews");
        assert!(app.completions().is_empty(), "nothing left to complete");
        app.input.set("/review ");
        assert!(app.completions().is_empty());
        app.input.set("say /re");
        assert!(
            app.completions().is_empty(),
            "only the first word is a command"
        );
    }

    #[test]
    fn at_completes_agents_and_unique_roles() {
        let mut app = team();
        app.input.set("/run @");
        let all = texts_of(&app);
        for t in [
            "@dev-claude",
            "@qa-gemini",
            "@sec-claude",
            "@review-gemini",
            "@dev",
            "@qa",
        ] {
            assert!(all.contains(&t.to_string()), "{t} in {all:?}");
        }
        assert!(
            !all.contains(&"@reviewer".to_string()),
            "a shared role names nobody"
        );
        app.input.set("/run @mi");
        assert_eq!(texts_of(&app), ["@dev-claude"], "by name too");
    }

    #[test]
    fn at_completes_an_extra_role_that_names_just_one_agent() {
        let offered = |app: &mut App, typed: &str| -> Vec<(String, String)> {
            app.input.set(typed);
            let found = app.completions().into_iter();
            found.map(|c| (c.text, c.detail)).collect()
        };
        let mut app = team_with_extra_roles();
        let kai = ("@security".to_string(), "role · Kai".to_string());
        assert_eq!(offered(&mut app, "/run @sec"), [kai]);
        assert!(offered(&mut app, "/run @/t").is_empty(), "as for a `role`");

        app.agents[1].roles = vec!["security".into()];
        assert!(offered(&mut app, "/run @sec").is_empty(), "Ren or Kai?");

        // Typed, it would name the agent whose `role` it is.
        app.agents[1].roles.clear();
        app.agents[0].role = "security".into();
        let mina = ("@security".to_string(), "role · Mina".to_string());
        assert_eq!(offered(&mut app, "/run @sec"), [mina]);

        // The same for an agent with that name.
        app.agents[0].role = "dev".into();
        app.agents[1].name = "Security".into();
        let ren = ("@ren".to_string(), "Security · qa".to_string());
        assert_eq!(offered(&mut app, "/run @sec"), [ren]);
    }

    #[test]
    fn tab_takes_the_highlighted_completion() {
        let mut app = with_skills(vec![skill("review", true, true)]);
        for c in "/re".chars() {
            app.type_char(c);
        }
        app.move_completion(2);
        assert!(app.accept_completion());
        assert_eq!(app.input.text(), "/review ");
        assert!(
            !app.accept_completion(),
            "nothing to complete after a space"
        );

        for c in "now @q".chars() {
            app.type_char(c);
        }
        assert!(app.accept_completion());
        assert_eq!(app.input.text(), "/review now @qa-gemini ");

        app.move_completion(-1);
        app.input.set("/re");
        app.move_completion(-1);
        assert_eq!(
            app.completions()[app.completion_index(3)].text,
            "/review",
            "wraps around"
        );
    }

    fn chain_app() -> App {
        let cfg = StudioConfig::parse_toml(
            r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "gemini"

[[agents]]
id = "qa"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "spec"
role = "dev"
skill = "to-spec"
reviewers = ["security"]
gate = true

[[pipeline]]
name = "tdd"
role = "@dev"
skill = "/tdd"
station = "Whiteboard"

[[pipeline]]
name = "test"
role = "Ren"
"#,
        )
        .unwrap();
        App::from_config(&cfg)
    }

    /// The runs the app asked for: `(agent, prompt, tag)`.
    fn runs_asked(app: &mut App) -> Vec<(String, String, String)> {
        app.take_run_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Agent(AgentAction::Run {
                    agent, prompt, tag, ..
                }) => Some((agent, prompt, tag?)),
                RunAction::Agent(AgentAction::Cancel { .. })
                | RunAction::Agent(AgentAction::CancelRun { .. })
                | RunAction::Ticket(TicketAction::List { .. })
                | RunAction::Ticket(TicketAction::ReadyPlans { .. })
                | RunAction::Ticket(TicketAction::Prepare { .. })
                | RunAction::Ticket(TicketAction::Ship { .. })
                | RunAction::Worktree(WorktreeAction::Prepare { .. })
                | RunAction::CancelWorktree { .. }
                | RunAction::Worktree(WorktreeAction::Remove { .. })
                | RunAction::Worktree(WorktreeAction::Integrate { .. })
                | RunAction::Worktree(WorktreeAction::Clean { .. }) => None,
            })
            .collect()
    }

    fn finish(app: &mut App, agent: &str, tag: &str, ok: bool, text: &str) {
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(Box::new(
            crate::dispatch::RunRecord {
                v: 1,
                agent: agent.into(),
                run_id: None,
                prompt: String::new(),
                ok,
                cancelled: false,
                session_id: None,
                exit_code: Some(if ok { 0 } else { 1 }),
                is_error: None,
                subtype: None,
                result: ok.then(|| text.to_string()),
                cost_usd: None,
                cost_estimated: false,
                session_tokens: None,
                started_at_ms: None,
                duration_ms: None,
                queued_ms: None,
                error: (!ok).then(|| text.to_string()),
                tag: Some(tag.into()),
            },
        )));
    }

    /// A review that passes.
    const PASS: &str = "Fine.\nVerdict: pass";

    fn statuses(app: &App) -> Vec<StageStatus> {
        app.pipeline.iter().map(|s| s.status).collect()
    }

    use StageStatus::{Active, Done, Failed, Pending};

    #[test]
    fn quitting_a_pipeline_asks_even_when_no_agent_works() {
        let mut app = chain_app();
        assert_eq!(app.work_to_stop(), None);
        command(&mut app, "/pipeline fix login");
        let waits = app.work_to_stop().unwrap();
        assert!(waits.contains("pipeline waits"), "{waits}");
        app.ask_to_quit();
        assert!(!app.should_quit);
        app.ask_to_quit();
        assert!(app.should_quit);

        // Its agent at work is what quitting stops.
        app.run_status = vec![(true, 0)];
        let stops = app.work_to_stop().unwrap();
        assert!(stops.contains("an agent"), "{stops}");
    }

    #[test]
    fn a_pipeline_runs_each_stage_with_reviews_a_gate_and_the_last_result() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login timeouts");
        assert_eq!(statuses(&app), [Active, Pending, Pending]);
        let runs = runs_asked(&mut app);
        assert_eq!(runs.len(), 1);
        let (agent, prompt, tag) = &runs[0];
        assert_eq!(
            (agent.as_str(), prompt.as_str()),
            ("dev", "/to-spec fix login timeouts")
        );

        // The stage's agent finishes; its reviewer (Gemini) is asked next.
        finish(&mut app, "dev", tag, true, "Spec in docs/login.md");
        let runs = runs_asked(&mut app);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "sec");
        assert!(
            runs[0]
                .1
                .starts_with("Review the result of the spec stage, for: fix login timeouts")
        );
        assert!(runs[0].1.ends_with("Result:\nSpec in docs/login.md"));
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Review);

        // Reviews done: the gate opens, and nothing runs until Y.
        finish(
            &mut app,
            "sec",
            &runs[0].2,
            true,
            "Nit: rate-limit the endpoint.\nVerdict: pass",
        );
        assert!(runs_asked(&mut app).is_empty());
        let gate = app.current_approval().unwrap();
        assert_eq!(gate.summary, "Pipeline: spec is done. Go on to tdd?");
        assert!(app.agents[0].is_alert);
        assert_eq!(
            app.approve(true),
            None,
            "a pipeline gate isn't written to decisions.jsonl"
        );
        assert_eq!(statuses(&app), [Done, Active, Pending]);

        // The next stage gets its skill on the input, and what the last one handed on.
        let runs = runs_asked(&mut app);
        assert_eq!(runs[0].0, "dev");
        assert_eq!(
            runs[0].1,
            "/tdd fix login timeouts\n\nThe previous stage (spec) handed on:\nSpec in docs/login.md\n\nReview by Kai:\nNit: rate-limit the endpoint.\nVerdict: pass"
        );
        settle(&mut app, Instant::now());
        assert_eq!(
            app.agents[0].station,
            Station::Whiteboard,
            "the stage's station"
        );

        finish(&mut app, "dev", &runs[0].2, true, "Tests pass.");
        let runs = runs_asked(&mut app);
        assert_eq!(runs[0].0, "qa");
        assert_eq!(
            runs[0].1,
            "You do the test stage of a pipeline. Its goal: fix login timeouts\n\
             The earlier stages have done their part; do only the test stage's.\n\n\
             The previous stage (tdd) handed on:\nTests pass."
        );
        finish(&mut app, "qa", &runs[0].2, true, "Works.");
        assert_eq!(statuses(&app), [Done, Done, Done]);
        assert!(app.chain.is_none());
        assert!(
            app.last_log().contains("done: all 3 stages finished"),
            "{}",
            app.last_log()
        );
    }

    #[test]
    fn a_pipeline_started_from_a_stage_skips_the_ones_before_it() {
        let mut app = chain_app();
        command(&mut app, "/pipeline --from tdd fix login");
        assert_eq!(statuses(&app), [Pending, Active, Pending]);
        assert!(app.approvals.is_empty(), "the skipped stage doesn't gate");
        let runs = runs_asked(&mut app);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "dev");
        assert_eq!(runs[0].1, "/tdd fix login", "nothing was handed on");

        // The next stage gets what this one handed on.
        finish(&mut app, "dev", &runs[0].2, true, "Tests pass.");
        let runs = runs_asked(&mut app);
        assert!(
            runs[0]
                .1
                .ends_with("The previous stage (tdd) handed on:\nTests pass."),
            "{}",
            runs[0].1
        );
        finish(&mut app, "qa", &runs[0].2, true, "Works.");
        assert_eq!(statuses(&app), [Pending, Done, Done]);
        assert!(app.chain.is_none());
        assert!(
            app.last_log().contains("done: all 2 stages finished"),
            "{}",
            app.last_log()
        );
    }

    #[test]
    fn a_later_stage_started_first_is_still_told_which_stage_it_does() {
        let mut app = chain_app();
        command(&mut app, "/pipeline --from test fix login");
        assert_eq!(
            runs_asked(&mut app)[0].1,
            "You do the test stage of a pipeline. Its goal: fix login\n\
             The earlier stages have done their part; do only the test stage's."
        );
    }

    #[test]
    fn starting_from_the_first_stage_is_a_plain_start() {
        let started = |text: &str| {
            let mut app = chain_app();
            command(&mut app, text);
            (statuses(&app), runs_asked(&mut app), app.chain)
        };
        assert_eq!(
            started("/pipeline --from spec fix login"),
            started("/pipeline fix login")
        );
    }

    #[test]
    fn a_restart_goes_on_with_a_chain_started_from_a_stage() {
        let mut app = chain_app();
        command(&mut app, "/pipeline --from tdd fix login");
        let mut app = restarted(&mut app, chain_app, "from-stage");
        assert_eq!(
            statuses(&app),
            [Pending, Active, Pending],
            "a skipped stage isn't shown as done"
        );
        let runs = runs_asked(&mut app);
        assert_eq!(runs[0].1, "/tdd fix login");
        finish(&mut app, "dev", &runs[0].2, true, "Tests pass.");

        let mut app = restarted(&mut app, chain_app, "from-stage-later");
        assert_eq!(statuses(&app), [Pending, Done, Active]);
        let prompt = runs_asked(&mut app)[0].1.clone();
        assert!(prompt.ends_with("handed on:\nTests pass."), "{prompt}");
    }

    #[test]
    fn a_start_that_names_no_stage_or_no_goal_starts_nothing() {
        for (text, why) in [
            ("/pipeline --from", "usage: /pipeline"),
            ("/pipeline --from tdd", "usage: /pipeline"),
            ("/pipeline --form tdd fix login", "usage: /pipeline"),
            ("/pipeline --from=tdd fix login", "usage: /pipeline"),
            (
                "/pipeline --from build fix login",
                "no stage 'build'; the stages are spec, tdd, test",
            ),
        ] {
            let mut app = chain_app();
            command(&mut app, text);
            assert!(app.chain.is_none(), "{text}");
            assert!(runs_asked(&mut app).is_empty(), "{text}");
            assert_eq!(statuses(&app), [Pending; 3], "{text}");
            assert!(app.last_log().contains(why), "{text}: {}", app.last_log());
        }

        let mut app = chain_app();
        app.stages.clear();
        command(&mut app, "/pipeline --from tdd fix login");
        assert!(app.last_log().contains("no stages"), "{}", app.last_log());

        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        command(&mut app, "/pipeline --from tdd fix login");
        assert!(
            app.last_log().contains("already running (spec)"),
            "{}",
            app.last_log()
        );
    }

    #[test]
    fn only_the_stages_that_run_need_an_agent() {
        let mut app = chain_app();
        app.stages[0].role = Some("nobody".into());
        command(&mut app, "/pipeline fix login");
        assert!(app.last_log().contains("can't start"), "{}", app.last_log());
        command(&mut app, "/pipeline --from tdd fix login");
        assert_eq!(statuses(&app), [Pending, Active, Pending]);
    }

    /// `chain_app` started at `stage`, whose own run ended well and said `reply`.
    fn replied(stage: &str, reply: &str) -> App {
        let mut app = chain_app();
        command(&mut app, &format!("/pipeline --from {stage} fix login"));
        let (agent, _, tag) = runs_asked(&mut app)[0].clone();
        finish(&mut app, &agent, &tag, true, reply);
        app
    }

    #[test]
    fn a_stage_nobody_reviews_that_said_nothing_asks_you_though_it_has_no_gate() {
        let question = |app: &App| app.current_approval().map(|r| r.summary.clone());

        let mut app = replied("tdd", " \n");
        let asked = "Pipeline: tdd ended without a reply. Go on to test anyway?";
        assert_eq!(question(&app).as_deref(), Some(asked));
        assert!(runs_asked(&mut app).is_empty(), "nothing starts unasked");

        // A restart asks the same.
        let saved = app.take_chain_change().unwrap().unwrap();
        let mut again = chain_app();
        again.resume_pipeline(saved);
        assert_eq!(question(&again).as_deref(), Some(asked));

        app.approve(true);
        assert_eq!(runs_asked(&mut app)[0].0, "qa", "Y goes on");
        again.approve(false);
        assert!(again.chain.is_none(), "N stops the chain");

        // The last stage, as with a QA run that was cut off.
        let mut app = replied("test", "");
        assert_eq!(
            question(&app).as_deref(),
            Some("Pipeline: test ended without a reply. Finish the pipeline anyway?")
        );
        app.approve(true);
        assert!(app.chain.is_none());
    }

    #[test]
    fn the_question_names_the_tickets_that_ended_without_a_reply() {
        let (a, b) = (ticket(1, "A"), ticket(2, "B"));
        let note = |of: &[Option<&Ticket>]| unanswered_note("tdd", of);
        assert_eq!(note(&[]), None);
        assert_eq!(note(&[None]).as_deref(), Some("tdd ended without a reply"));
        assert_eq!(
            note(&[Some(&a), Some(&b)]).as_deref(),
            Some("tdd: #1 A; #2 B ended without a reply")
        );
    }

    #[test]
    fn a_reply_or_a_review_leaves_the_stage_as_it_was() {
        let mut app = replied("tdd", "Built.");
        assert_eq!(app.approval_count(), 0);
        assert_eq!(runs_asked(&mut app)[0].0, "qa");

        // The reviewer looks at the work itself, so its verdict decides.
        let mut app = replied("spec", "");
        let (agent, _, tag) = runs_asked(&mut app)[0].clone();
        assert_eq!(agent, "sec");
        finish(&mut app, "sec", &tag, true, PASS);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: spec is done. Go on to tdd?"
        );
    }

    #[test]
    fn a_run_that_said_nothing_is_logged_as_such() {
        for reply in ["", " \n"] {
            let app = replied("test", reply);
            let said = "[Ren] ✓ ended without a reply";
            assert!(app.logs.iter().any(|l| l.text == said), "{:?}", app.logs);
        }
    }

    #[test]
    fn no_at_the_gate_stops_the_chain() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", &tag, true, "Spec.");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "sec", &tag, true, PASS);
        assert_eq!(app.approve(false), None);
        assert!(app.chain.is_none());
        assert!(runs_asked(&mut app).is_empty(), "no next stage");
        assert_eq!(statuses(&app), [Done, Pending, Pending]);
        assert!(
            app.last_log()
                .contains("stopped: spec was rejected at the gate")
        );
        assert_eq!(app.take_chain_change(), Some(None), "the saved state goes");
    }

    #[test]
    fn a_stage_shows_who_works_on_it_then_who_reported_it_then_who_it_is_for() {
        let mut app = App::from_config(&StudioConfig::default());
        let names = |app: &App, i| -> Vec<String> {
            let people = app.stage_people(i).into_iter();
            people.map(|who| app.agents[who].name.clone()).collect()
        };
        assert_eq!(names(&app, 1), ["Mina"], "assigned");

        let event = |line: &str| crate::events::parse_jsonl_line(line).unwrap().unwrap();
        app.apply_event(event(r#"{"agent":"ren","stage":"/tdd","status":"active"}"#));
        assert_eq!(names(&app, 1), ["Ren"], "reported");
        app.apply_event(event(r#"{"stage":"/tdd","status":"done"}"#));
        assert_eq!(names(&app, 1), ["Ren"], "nobody else said so");
        app.apply_event(event(r#"{"stage":"/deploy","status":"active"}"#));
        assert!(names(&app, 4).is_empty(), "nobody known");
        assert!(names(&app, 99).is_empty());

        let mut app = chain_app();
        app.apply_event(event(r#"{"agent":"qa","stage":"spec","status":"active"}"#));
        command(&mut app, "/pipeline fix login");
        assert_eq!(names(&app, 0), ["Mina"], "at work, whatever the event said");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", &tag, true, "Spec.");
        assert_eq!(names(&app, 0), ["Kai"], "its reviewer");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "sec", &tag, true, PASS);
        assert_eq!(names(&app, 0), ["Mina"], "whose stage it is");
    }

    #[test]
    fn a_failed_run_fails_its_stage_and_stops_the_chain() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", &tag, false, "boom: no credit\nmore");
        assert_eq!(statuses(&app), [Failed, Pending, Pending]);
        assert!(app.chain.is_none());
        assert!(
            app.last_log()
                .contains("spec failed: Mina's run failed: boom: no credit"),
            "{}",
            app.last_log()
        );

        // A run that couldn't even start fails it too.
        command(&mut app, "/pipeline again");
        let tag = runs_asked(&mut app)[0].2.clone();
        app.apply_run_update(&crate::dispatch::RunUpdate::Failed {
            agent: "dev".into(),
            prompt: String::new(),
            error: "no harness".into(),
            tag: Some(tag),
        });
        assert_eq!(statuses(&app)[0], Failed);
        assert!(app.chain.is_none());
    }

    #[test]
    fn a_cancelled_run_fails_its_stage_and_says_so() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(Box::new(
            crate::dispatch::RunRecord {
                v: 1,
                agent: "dev".into(),
                run_id: None,
                prompt: String::new(),
                ok: false,
                cancelled: true,
                session_id: None,
                exit_code: None,
                is_error: None,
                subtype: None,
                result: None,
                cost_usd: None,
                cost_estimated: false,
                session_tokens: None,
                started_at_ms: None,
                duration_ms: None,
                queued_ms: None,
                error: None,
                tag: Some(tag),
            },
        )));
        assert_eq!(statuses(&app)[0], Failed);
        assert!(
            app.last_log().contains("Mina's run failed: cancelled"),
            "{}",
            app.last_log()
        );
    }

    #[test]
    fn only_the_chains_own_runs_move_it_on() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", "pipeline:0:999", true, "stale");
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(Box::new(
            crate::dispatch::RunRecord {
                v: 1,
                agent: "dev".into(),
                run_id: None,
                prompt: "a /run of its own".into(),
                ok: true,
                cancelled: false,
                session_id: None,
                exit_code: Some(0),
                is_error: None,
                subtype: None,
                result: Some("other".into()),
                cost_usd: None,
                cost_estimated: false,
                session_tokens: None,
                started_at_ms: None,
                duration_ms: None,
                queued_ms: None,
                error: None,
                tag: None,
            },
        )));
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Main);
        finish(&mut app, "dev", &tag, true, "Spec.");
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Review);
    }

    #[test]
    fn stop_cancels_the_chains_runs_and_its_gate() {
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        runs_asked(&mut app);
        command(&mut app, "/pipeline fix more");
        assert!(app.last_log().contains("already running (spec)"));
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("spec (1/3) is working: fix login"),
            "{}",
            app.last_log()
        );
        command(&mut app, "/pipeline stop");
        assert_eq!(
            app.take_run_actions(),
            [RunAction::Agent(AgentAction::CancelRun {
                tag: "pipeline:1:0:1".into()
            })]
        );
        assert!(app.chain.is_none());
        assert_eq!(statuses(&app), [Pending, Pending, Pending]);

        // Stopping at a gate takes the gate away.
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", &tag, true, "Spec.");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "sec", &tag, true, PASS);
        assert_eq!(app.approval_count(), 1);
        command(&mut app, "/pipeline stop");
        assert_eq!(app.approval_count(), 0);
        command(&mut app, "/pipeline stop");
        assert!(app.last_log().contains("nothing to stop"));
    }

    /// `ticket_app` on GitLab, with `studio` in `[studio]` and `tdd` in its second stage.
    fn gitlab_app(studio: &str, tdd: &str) -> App {
        let stages = TICKET_APP.replace("skill = \"tdd\"", &format!("skill = \"tdd\"\n{tdd}"));
        let toml = format!("[studio]\nforge = \"gitlab\"\n{studio}\n{stages}");
        App::from_config(&StudioConfig::parse_toml(&toml).unwrap())
    }

    const LOCAL: &str = "tickets = \"local\"";

    /// The forge whose issues `app` asks for next, and those it names.
    fn listing_asked(app: &mut App) -> (Forge, Vec<u64>) {
        let actions = app.take_run_actions();
        let asked = actions.into_iter().find_map(|a| match a {
            RunAction::Ticket(TicketAction::List {
                forge,
                named,
                local: None,
                ..
            }) => Some((forge, Vec::from_iter(named))),
            _ => None,
        });
        asked.expect("no issues asked for")
    }

    #[test]
    fn a_stage_without_a_ticket_source_lists_the_issues_of_the_projects_forge() {
        let link = "https://gitlab.example.org/g/r/-/work_items/67#note_123";
        for tdd in ["", "ship = true"] {
            let mut app = gitlab_app("", tdd);
            command(&mut app, &format!("/pipeline --from tdd {link}"));
            assert_eq!(listing_asked(&mut app), (Forge::Gitlab, vec![67]));
        }
        let mut app = ticket_app();
        command(&mut app, "/pipeline --from tdd go");
        assert_eq!(listing_asked(&mut app), (Forge::Github, vec![]));
    }

    #[test]
    fn a_gitlab_listing_that_failed_is_shown_whole() {
        let mut app = gitlab_app("", "");
        let list = up_to_tickets(&mut app);
        let said = "glab issue list failed: ERROR\n\n  401 Unauthorized.";
        app.apply_ticket_list(&list, Err(said.into()));
        let asked = "couldn't list tickets: glab issue list failed: ERROR 401 Unauthorized.";
        assert!(app.last_log().contains(asked), "{}", app.last_log());
    }

    #[test]
    fn a_pipeline_that_needs_no_issues_runs_on_gitlab() {
        // It starts after the stage that works issues.
        let mut app = gitlab_app("", "ship = true");
        command(&mut app, "/pipeline --from test check it");
        assert_eq!(runs_asked(&mut app).len(), 1);
        // Local tickets that don't ship.
        let mut app = gitlab_app(LOCAL, "");
        command(&mut app, "/pipeline auth");
        let RunAction::Ticket(TicketAction::ReadyPlans { tag, .. }) =
            app.take_run_actions().remove(0)
        else {
            panic!("the plans' folder comes first");
        };
        app.apply_plans_ready(&tag, Ok(()));
        assert_eq!(runs_asked(&mut app).len(), 1);
    }

    #[test]
    fn a_why_refers_to_no_other_gitlab_issue() {
        let mut app = gitlab_app("", "ship = true\nwhy = true");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        let tag = prepare_tag(&mut app);
        let ready = crate::ship::ShipAnswer::Prepared(Ok(prepared_on("main")));
        app.apply_ship_answer(&tag, ready);
        let run = runs_asked(&mut app).remove(0);
        let done = "Done.\n\n## Why\n\nCloses GL-5, [issue:6] and \
                    https://gitlab.com/g/r/-/work_items/7";
        finish(&mut app, "dev", &run.2, true, done);
        step(&mut app, "sec", PASS);
        let (_, request) = ship_asked(&mut app);
        assert!(request.body.starts_with("Closes #9."), "{}", request.body);
        for text in [request.why.as_deref().unwrap(), &request.body] {
            for reference in ["GL-5", "issue:6", "work_items/7"] {
                assert!(!text.contains(reference), "{text}");
            }
            assert!(text.replace('\u{200b}', "").contains("GL-5"), "{text}");
        }
    }

    /// `app` on `forge`, up to the ship step of its first ticket, a local one.
    fn shipping_local(mut app: App, forge: Forge) -> (App, String, ShipRequest) {
        app.set_forge(forge);
        let list = up_to_tickets(&mut app);
        // Only now, as getting the plans' folder ready would come first.
        app.plans = Some(".scratch".into());
        let mut tickets = vec![ticket(9, "Fix login"), ticket(12, "Add a parser")];
        for t in &mut tickets {
            t.local = Some(crate::pipeline::LocalTicket {
                feature: "auth".into(),
                file: format!("/p/.scratch/auth/issues/{}.md", t.number).into(),
                text: "Closes #5.".into(),
                waits_for: String::new(),
            });
        }
        app.apply_ticket_list(&list, Ok(tickets.into()));
        let tag = prepare_tag(&mut app);
        let ready = crate::ship::ShipAnswer::Prepared(Ok(prepared_on("main")));
        app.apply_ship_answer(&tag, ready);
        let run = runs_asked(&mut app).remove(0);
        assert!(
            run.1.contains(&crate::pipeline::ship_note(forge)),
            "{}",
            run.1
        );
        assert!(
            run.1.contains(&format!("not {} issues", forge.name())),
            "{}",
            run.1
        );
        finish(&mut app, "dev", &run.2, true, "Done.");
        step(&mut app, "sec", PASS);
        let (tag, request) = ship_asked(&mut app);
        (app, tag, request)
    }

    #[test]
    fn a_shipping_pipeline_speaks_the_language_of_its_forge() {
        for (forge, request, other) in [
            (Forge::Github, "pull request", "merge request"),
            (Forge::Gitlab, "merge request", "pull request"),
        ] {
            let (mut app, tag, asked) = shipping_local(ship_app(), forge);
            assert_eq!(asked.forge, forge);
            let said = |app: &App, text: String| {
                assert!(has_log(app, &text), "{text}: {:?}", app.logs);
            };
            said(
                &app,
                format!("[Pipeline] auth ticket 9: Fix login: opening its {request} into main"),
            );
            command(&mut app, "/pipeline");
            let status = format!(
                "opening the {request} for auth ticket 9: Fix login, 0/2 tickets have {request}s"
            );
            assert!(app.last_log().contains(&status), "{}", app.last_log());

            // It fails, waits for you, and is asked for again.
            app.apply_ship_answer(&tag, unshipped("no network"));
            said(
                &app,
                format!(
                    "[GATE] Pipeline: tdd: auth ticket 9: Fix login: couldn't open its {request}: no network. Try again?"
                ),
            );
            command(&mut app, "/pipeline");
            assert!(
                app.last_log().contains(&format!("on a ticket's {request}")),
                "{}",
                app.last_log()
            );
            app.approve(true);
            let (tag, _) = ship_asked(&mut app);
            app.apply_ship_answer(&tag, shipped(9, 1));
            said(
                &app,
                format!(
                    "[Pipeline] auth ticket 9: Fix login: {request} https://github.com/o/r/pull/1"
                ),
            );
            let handed_on = app.chain.as_ref().unwrap().tickets_result(forge);
            let label = format!("{}{}: https", request[..1].to_uppercase(), &request[1..]);
            assert!(handed_on.contains(&label), "{handed_on}");

            // The next one changes nothing.
            let run = runs_asked(&mut app).remove(0);
            finish(&mut app, "dev", &run.2, true, "Done.");
            step(&mut app, "sec", PASS);
            let (tag, _) = ship_asked(&mut app);
            let ticket = "ticket 12".into();
            let nothing = crate::ship::ShipError::NoChanges { ticket, forge };
            app.apply_ship_answer(&tag, crate::ship::ShipAnswer::Shipped(Err(nothing)));
            let why = format!("so there is no {request} to open");
            assert!(
                app.logs.iter().any(|l| l.text.ends_with(&why)),
                "{:?}",
                app.logs
            );
            let wrong = [
                other,
                if forge == Forge::Gitlab {
                    "GitHub"
                } else {
                    "GitLab"
                },
            ];
            for line in &app.logs {
                assert!(
                    !wrong.iter().any(|w| line.text.contains(w)),
                    "{}",
                    line.text
                );
            }
        }
    }

    #[test]
    fn a_saved_pipeline_goes_on_with_the_issues_of_the_forge() {
        let mut before = ticket_app();
        up_to_tickets(&mut before);
        let saved = before.chain.clone().unwrap();
        let mut app = gitlab_app("", "");
        app.resume_pipeline(saved);
        assert_eq!(listing_asked(&mut app).0, Forge::Gitlab);
    }

    #[test]
    fn a_pipeline_needs_an_agent_that_can_run_every_stage() {
        let cfg = StudioConfig::parse_toml(
            "[[agents]]\nid = \"dev\"\nharness = \"claude\"\n\n[[agents]]\nid = \"art\"\n\n[[pipeline]]\nname = \"a\"\nrole = \"dev\"\n\n[[pipeline]]\nname = \"b\"\nrole = \"art\"\n",
        )
        .unwrap();
        let mut app = App::from_config(&cfg);
        command(&mut app, "/pipeline go");
        assert!(
            app.last_log()
                .contains("can't start: stage b: art has no harness"),
            "{}",
            app.last_log()
        );
        assert!(app.chain.is_none() && app.take_run_actions().is_empty());

        let cfg = StudioConfig::parse_toml(
            "[[agents]]\nid = \"dev\"\nharness = \"claude\"\n\n[[pipeline]]\nname = \"a\"\n",
        )
        .unwrap();
        let mut app = App::from_config(&cfg);
        command(&mut app, "/pipeline go");
        assert!(
            app.last_log().contains("stage a has no role"),
            "{}",
            app.last_log()
        );
    }

    #[test]
    fn a_restart_picks_the_chain_up_where_it_was() {
        // Saved mid-review: the review that was out runs again.
        let mut app = chain_app();
        command(&mut app, "/pipeline fix login");
        let tag = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "dev", &tag, true, "Spec.");
        let review = runs_asked(&mut app)[0].clone();
        let saved = app.take_chain_change().unwrap().unwrap();

        let mut app = chain_app();
        app.resume_pipeline(saved.clone());
        assert_eq!(statuses(&app), [Active, Pending, Pending]);
        let runs = runs_asked(&mut app);
        assert_eq!(
            (runs[0].0.as_str(), runs[0].1.as_str()),
            (review.0.as_str(), review.1.as_str())
        );
        assert_ne!(runs[0].2, review.2, "a new tag");
        finish(&mut app, "sec", &runs[0].2, true, PASS);
        assert_eq!(app.approval_count(), 1, "on to the gate as before");

        // Saved at the gate: the gate opens again.
        let at_gate = app.take_chain_change().unwrap().unwrap();
        assert_eq!(at_gate.phase, Phase::Gate);
        let mut app = chain_app();
        app.resume_pipeline(at_gate);
        assert_eq!(app.approval_count(), 1);
        assert!(runs_asked(&mut app).is_empty());
        app.approve(true);
        assert_eq!(runs_asked(&mut app)[0].0, "dev");
        assert_eq!(statuses(&app), [Done, Active, Pending]);

        // A saved chain that doesn't fit the stages any more is dropped.
        let mut app = chain_app();
        app.resume_pipeline(PipelineState { stage: 7, ..saved });
        assert!(app.chain.is_none());
        assert!(app.last_log().contains("doesn't fit"));
    }

    /// A chain whose `tdd` stage runs once per ready ticket, reviewed and gated.
    const TICKET_APP: &str = r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "gemini"

[[agents]]
id = "qa"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "spec"
role = "dev"
skill = "to-spec"

[[pipeline]]
name = "tdd"
role = "dev"
skill = "tdd"
per_ticket = true
reviewers = ["security"]
gate = true

[[pipeline]]
name = "test"
role = "qa"
"#;

    fn ticket_app() -> App {
        App::from_config(&StudioConfig::parse_toml(TICKET_APP).unwrap())
    }

    /// The tag of the ticket list the app asked for, if it asked.
    fn list_asked(app: &mut App) -> Option<String> {
        let actions = app.take_run_actions();
        let mut tags = actions.iter().filter_map(|a| match a {
            RunAction::Ticket(TicketAction::List { tag, .. }) => Some(tag.clone()),
            _ => None,
        });
        let tag = tags.next();
        assert!(tags.next().is_none(), "{actions:?}");
        // Put back the runs asked for meanwhile, for `runs_asked`.
        app.run_actions = actions
            .into_iter()
            .filter(|a| !matches!(a, RunAction::Ticket(TicketAction::List { .. })))
            .collect();
        tag
    }

    /// `ticket_app`, with its `tdd` stage shipping each ticket.
    fn ship_app() -> App {
        let mut app = ticket_app();
        app.stages[1].ship = true;
        app
    }

    /// The git work the app asked for, leaving its runs for `runs_asked`.
    fn git_asked(app: &mut App) -> Vec<RunAction> {
        let (git, rest): (Vec<_>, Vec<_>) = app.take_run_actions().into_iter().partition(|a| {
            matches!(
                a,
                RunAction::Ticket(TicketAction::Prepare { .. })
                    | RunAction::Ticket(TicketAction::Ship { .. })
            )
        });
        app.run_actions = rest;
        git
    }

    fn prepare_tag(app: &mut App) -> String {
        match git_asked(app).as_slice() {
            [RunAction::Ticket(TicketAction::Prepare { tag, agent })] => {
                assert_eq!(agent, "dev");
                tag.clone()
            }
            other => panic!("expected one PrepareTickets, got {other:?}"),
        }
    }

    fn ship_asked(app: &mut App) -> (String, ShipRequest) {
        match git_asked(app).as_slice() {
            [
                RunAction::Ticket(TicketAction::Ship {
                    tag,
                    agent,
                    request,
                    folder: None,
                }),
            ] => {
                assert_eq!(agent, "dev");
                (tag.clone(), request.clone())
            }
            other => panic!("expected one ShipTicket, got {other:?}"),
        }
    }

    fn shipped(n: u64, pr: u64) -> crate::ship::ShipAnswer {
        crate::ship::ShipAnswer::Shipped(Ok(crate::ship::Shipped {
            branch: format!("hakoniwa/issue-{n}"),
            url: format!("https://github.com/o/r/pull/{pr}"),
            warning: None,
        }))
    }

    /// Runs a ship stage up to its first ticket's run; returns that run.
    fn up_to_first_ticket(app: &mut App) -> (String, String, String) {
        let list = up_to_tickets(app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(12, "Add a parser"), ticket(9, "Fix login")].into()),
        );
        let tag = prepare_tag(app);
        assert!(
            runs_asked(app).is_empty(),
            "no run before the folder is ready"
        );
        app.apply_ship_answer(
            &tag,
            crate::ship::ShipAnswer::Prepared(Ok(prepared_on("main"))),
        );
        let runs = runs_asked(app);
        assert_eq!(runs.len(), 1, "one ticket at a time: {runs:?}");
        runs.into_iter().next().unwrap()
    }

    #[test]
    fn a_ship_stage_takes_each_ticket_to_a_stacked_pull_request_before_the_next() {
        let mut app = ship_app();
        let first = up_to_first_ticket(&mut app);
        assert_eq!(first.0, "dev");
        assert!(first.1.starts_with("/tdd #9 Fix login\n\n"), "{}", first.1);
        assert!(
            first
                .1
                .ends_with(&crate::pipeline::ship_note(Forge::Github)),
            "{}",
            first.1
        );

        finish(&mut app, "dev", &first.2, true, "Login fixed.");
        let review = runs_asked(&mut app);
        assert_eq!(review[0].0, "sec");
        assert!(
            review[0]
                .1
                .contains(&crate::pipeline::ship_review_note("main"))
        );
        command(&mut app, "/pipeline");
        assert!(
            app.last_log()
                .contains("reviewing #9 Fix login, 0/2 tickets have pull requests"),
            "{}",
            app.last_log()
        );

        // Passed: shipped into main before the next ticket starts.
        finish(&mut app, "sec", &review[0].2, true, PASS);
        let (tag, req) = ship_asked(&mut app);
        assert!(
            runs_asked(&mut app).is_empty(),
            "#12 waits for #9's pull request"
        );
        assert_eq!(
            (req.ticket, req.title.as_str()),
            ("#9".to_string(), "Fix login")
        );
        assert_eq!(req.base_branch, "main");
        assert!(
            req.body
                .starts_with("Closes #9.\n\nPart of: build the parser"),
            "{}",
            req.body
        );
        assert!(req.body.contains("Login fixed."));
        assert!(req.body.contains("Review by Kai:\nFine."));
        assert!(!req.body.contains("Stacked on"));
        command(&mut app, "/pipeline");
        assert!(
            app.last_log()
                .contains("opening the pull request for #9 Fix login")
        );

        app.apply_ship_answer(&tag, shipped(9, 1));
        assert!(app.logs.iter().any(
            |l| l.text == "[Pipeline] #9 Fix login: pull request https://github.com/o/r/pull/1"
        ));
        let second = runs_asked(&mut app);
        assert_eq!(second.len(), 1);
        assert!(second[0].1.starts_with("/tdd #12 Add a parser"));

        // The second stacks on the first: reviewed against its branch, and its PR goes into it.
        finish(&mut app, "dev", &second[0].2, true, "Parser added.");
        let review = runs_asked(&mut app);
        assert!(
            review[0]
                .1
                .contains(&crate::pipeline::ship_review_note("hakoniwa/issue-9"))
        );
        finish(&mut app, "sec", &review[0].2, true, PASS);
        let (tag, req) = ship_asked(&mut app);
        assert_eq!(req.base_branch, "hakoniwa/issue-9");
        assert!(
            req.body
                .contains("Stacked on https://github.com/o/r/pull/1 (`hakoniwa/issue-9`)")
        );
        app.apply_ship_answer(&tag, shipped(12, 2));

        // Every ticket has its pull request: the stage's gate, then the next stage.
        assert_eq!(app.approval_count(), 1);
        app.approve(true);
        let test = runs_asked(&mut app);
        assert_eq!(test[0].0, "qa");
        assert!(
            test[0]
                .1
                .contains("Pull request: https://github.com/o/r/pull/1")
        );
        assert!(
            test[0]
                .1
                .contains("Pull request: https://github.com/o/r/pull/2")
        );
    }

    #[test]
    fn a_held_ticket_on_a_ship_stage_asks_you_at_once() {
        for accept in [true, false] {
            let mut app = ship_app();
            let first = up_to_first_ticket(&mut app);
            finish(&mut app, "dev", &first.2, true, "Login fixed.");
            let review = runs_asked(&mut app);
            finish(&mut app, "sec", &review[0].2, true, "Looks odd.");
            // No verdict: you decide now, before #12 starts on top of it.
            assert_eq!(app.approval_count(), 1);
            assert!(
                app.current_approval()
                    .unwrap()
                    .summary
                    .contains("#9 Fix login")
            );
            assert!(git_asked(&mut app).is_empty());
            app.approve(accept);
            if accept {
                let (_, req) = ship_asked(&mut app);
                assert_eq!(req.ticket, "#9");
                assert!(app.chain.is_some());
            } else {
                assert!(git_asked(&mut app).is_empty());
                assert!(app.chain.is_none());
            }
        }
    }

    #[test]
    fn a_held_ticket_you_ship_reads_accepted_not_passed() {
        let mut app = ship_app();
        let first = up_to_first_ticket(&mut app);
        finish(&mut app, "dev", &first.2, true, "Login fixed.");
        let review = runs_asked(&mut app);
        finish(&mut app, "sec", &review[0].2, true, "Looks odd.");
        app.approve(true);
        let (_, req) = ship_asked(&mut app);
        assert_eq!(req.ticket, "#9");
        assert_eq!(app.approval_count(), 0, "not asked again");

        let stages = app.review_threads();
        let review = &stages[0].threads[0].review;
        assert_eq!(
            (review.accepted, review.passed, &review.held),
            (true, false, &None)
        );
        assert_eq!(app.reviews()[0].standing, Standing::Accepted);
    }

    fn prepared_on(branch: &str) -> crate::ship::Prepared {
        crate::ship::Prepared {
            default_branch: branch.into(),
            stashed: None,
        }
    }

    #[test]
    fn leftovers_stashed_before_the_first_ticket_are_logged_and_the_stage_goes_on() {
        use crate::ship::{Prepared, ShipAnswer, Stashed};
        let mut app = ship_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        let tag = prepare_tag(&mut app);
        app.apply_ship_answer(
            &tag,
            ShipAnswer::Prepared(Ok(Prepared {
                default_branch: "main".into(),
                stashed: Some(Stashed {
                    commit: "0123456789abcdef0123".into(),
                    files: ["spec.md", "notes.txt", "a", "b"]
                        .map(String::from)
                        .to_vec(),
                    dir: "/w".into(),
                }),
            })),
        );
        assert!(app.chain.is_some(), "the stage goes on");
        assert_eq!(runs_asked(&mut app).len(), 1, "the first ticket starts");
        let texts: Vec<_> = app.logs.iter().map(|l| l.text.clone()).collect();
        assert!(
            texts.iter().any(|t| t.contains(
                "Stashed 4 uncommitted files left in the folder (spec.md, notes.txt, a and 1 more)"
            ) && t
                .ends_with("To get them back: git -C /w stash apply 0123456789ab")),
            "{texts:?}"
        );
    }

    #[test]
    fn a_ship_stage_fails_when_its_git_work_fails() {
        use crate::ship::ShipAnswer;
        let mut app = ship_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        let tag = prepare_tag(&mut app);
        app.apply_ship_answer(
            "pipeline:1:99",
            ShipAnswer::Prepared(Ok(prepared_on("main"))),
        );
        assert!(
            runs_asked(&mut app).is_empty(),
            "an answer for another request is ignored"
        );
        app.apply_ship_answer(
            &tag,
            ShipAnswer::Prepared(Err("couldn't tell origin's default branch".into())),
        );
        assert!(app.chain.is_none());
        assert_eq!(statuses(&app), [Done, Failed, Pending]);
        assert!(app.logs.iter().any(|l| {
            l.text
                .contains("tdd failed: couldn't get the folder ready: couldn't tell origin's")
        }));

        // A ticket without changes has nothing to open, however often you try.
        let (mut app, tag) = shipping_in_turn();
        app.apply_ship_answer(
            &tag,
            ShipAnswer::Shipped(Err(crate::ship::ShipError::NoChanges {
                ticket: "#9".into(),
                forge: Forge::Github,
            })),
        );
        assert!(app.chain.is_none());
        assert_eq!(app.approval_count(), 0, "nothing to try again");
        assert_eq!(statuses(&app), [Done, Failed, Pending]);
        assert!(has_log(
            &app,
            "[Pipeline] tdd failed: #9 Fix login: couldn't open its pull request: #9 left no \
             changes, so there is no pull request to open"
        ));
        assert!(
            runs_asked(&mut app).is_empty(),
            "#12 doesn't start on a failed ticket"
        );
    }

    /// `ship_app` with #9 worked and reviewed, and the tag of the ship step it waits for.
    fn shipping_in_turn() -> (App, String) {
        let mut app = ship_app();
        let tag = ship_first_in_turn(&mut app);
        (app, tag)
    }

    fn ship_first_in_turn(app: &mut App) -> String {
        let first = up_to_first_ticket(app);
        finish(app, "dev", &first.2, true, "Login fixed.");
        let review = runs_asked(app);
        finish(app, "sec", &review[0].2, true, PASS);
        ship_asked(app).0
    }

    fn ship_pool_app() -> App {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        app
    }

    /// `ship_pool_app` with #1 and #2 integrated, and the tag of #1's ship step.
    fn shipping_a_pool() -> (App, String) {
        let mut app = ship_pool_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 2], None, Some(Ok(()))));
        let tag = ships_asked(&mut app)[0].0.clone();
        (app, tag)
    }

    const RATE_LIMIT: &str = "gh pr failed: GraphQL: API rate limit already exceeded";

    fn unshipped(why: &str) -> crate::ship::ShipAnswer {
        crate::ship::ShipAnswer::Shipped(Err(why.to_string().into()))
    }

    /// Both ways a stage ships, each with its app, its first ticket and that ticket's heading.
    type Shipping = (fn() -> (App, String), fn() -> App, u64, &'static str);
    const SHIPPING: [Shipping; 2] = [
        (shipping_in_turn, ship_app, 9, "#9 Fix login"),
        (shipping_a_pool, ship_pool_app, 1, "#1 A"),
    ];

    #[test]
    fn a_ship_step_that_fails_asks_you_and_your_y_repeats_only_that_step() {
        for (start, _, n, heading) in SHIPPING {
            let (mut app, tag) = start();
            app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
            assert_eq!(statuses(&app), [Done, Active, Pending]);
            assert_eq!(app.approval_count(), 1);
            assert_eq!(
                app.current_approval().unwrap().summary,
                format!(
                    "Pipeline: tdd: {heading}: couldn't open its pull request: {RATE_LIMIT}. \
                     Try again?"
                )
            );
            assert!(app.take_run_actions().is_empty(), "not before you answer");
            command(&mut app, "/pipeline");
            assert!(
                app.last_log()
                    .contains("is waiting for you on a ticket's pull request"),
                "{}",
                app.last_log()
            );
            // A late answer to the step that failed changes nothing.
            app.apply_ship_answer(&tag, shipped(n, 1));
            assert_eq!(app.approval_count(), 1);

            app.approve(true);
            let actions = app.take_run_actions();
            assert!(
                matches!(
                    actions.as_slice(),
                    [RunAction::Ticket(TicketAction::Ship { request, .. })] if request.ticket == format!("#{n}")
                ),
                "no agent runs again: {actions:?}"
            );
            assert_eq!(app.approval_count(), 0);
        }
    }

    #[test]
    fn however_often_shipping_fails_your_y_asks_for_the_same_pull_request_and_goes_on() {
        for (start, _, n, _) in SHIPPING {
            let after = |failures: usize| {
                let (mut app, mut tag) = start();
                let mut asked = Vec::new();
                for i in 0..failures {
                    app.apply_ship_answer(&tag, unshipped(&format!("failure {i}")));
                    let summary = &app.current_approval().unwrap().summary;
                    assert!(summary.contains(&format!("failure {i}")), "{summary}");
                    app.approve(true);
                    let mut ships = ships_asked(&mut app);
                    assert_eq!(ships.len(), 1);
                    let ship = ships.remove(0);
                    tag = ship.0;
                    asked.push((ship.1, ship.2, ship.3, ship.4));
                }
                assert!(asked.windows(2).all(|w| w[0] == w[1]), "{asked:?}");
                app.apply_ship_answer(&tag, shipped(n, 1));
                let next: Vec<_> = ships_asked(&mut app).into_iter().map(|s| s.1).collect();
                let runs: Vec<_> = runs_asked(&mut app)
                    .into_iter()
                    .map(|(agent, prompt, _)| (agent, prompt))
                    .collect();
                (runs, next)
            };
            let straight = after(0);
            assert_eq!(straight.0.len() + straight.1.len(), 1, "the next ticket");
            for failures in 1..5 {
                assert_eq!(after(failures), straight, "after {failures} failures");
            }
        }
    }

    #[test]
    fn your_n_on_a_ship_step_that_failed_fails_the_stage() {
        for (start, _, _, heading) in SHIPPING {
            let (mut app, tag) = start();
            app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
            app.approve(false);
            assert!(app.chain.is_none());
            assert_eq!(statuses(&app), [Done, Failed, Pending]);
            assert!(has_log(
                &app,
                &format!(
                    "[Pipeline] tdd failed: {heading}: couldn't open its pull request: {RATE_LIMIT}"
                )
            ));
            assert!(app.take_run_actions().is_empty());

            // `/pipeline stop` takes the question back.
            let (mut app, tag) = start();
            app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
            command(&mut app, "/pipeline stop");
            assert!(app.chain.is_none());
            assert_eq!(app.approval_count(), 0);
        }
    }

    #[test]
    fn a_restart_asks_again_about_a_ship_step_that_failed_and_starts_nothing() {
        for (start, new_app, n, _) in SHIPPING {
            let (mut app, tag) = start();
            app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
            let question = app.current_approval().unwrap().summary.clone();

            let mut app = restarted(&mut app, new_app, &format!("unshipped-{n}"));
            assert_eq!(app.approval_count(), 1);
            assert_eq!(app.current_approval().unwrap().summary, question);
            assert!(app.take_run_actions().is_empty(), "nothing starts");
            app.approve(true);
            assert_eq!(ships_asked(&mut app)[0].1, n);
            assert!(runs_asked(&mut app).is_empty(), "no agent runs again");

            // Answered, the saved chain is one that an older Hakoniwa reads too.
            let saved = app.take_chain_change().unwrap().unwrap();
            let saved = serde_json::to_string(&saved).unwrap();
            assert!(!saved.contains("unshipped"), "{saved}");
            assert!(!saved.contains("ship_error"), "{saved}");
        }
    }

    /// Ends a run with a reply its harness reported as a success, and exit code 1.
    fn reply_and_exit(app: &mut App, agent: &str, tag: &str, text: &str) {
        end_with_exit_1(app, agent, tag, text, false);
    }

    fn end_with_exit_1(app: &mut App, agent: &str, tag: &str, text: &str, is_error: bool) {
        let rec = serde_json::json!({
            "v": 1, "agent": agent, "prompt": "", "ok": false, "exit_code": 1,
            "is_error": is_error, "subtype": "success", "result": text, "tag": tag,
            "error": "[claude-code:unrecognized_model]",
        });
        let rec = serde_json::from_value(rec).unwrap();
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(Box::new(rec)));
    }

    #[test]
    fn a_run_that_exited_after_its_reply_asks_and_your_y_reviews_and_ships_its_work() {
        let mut app = ship_app();
        let work = up_to_first_ticket(&mut app);
        reply_and_exit(&mut app, "dev", &work.2, "Login fixed.\nAll of it.");
        assert_eq!(statuses(&app), [Done, Active, Pending]);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: #9 Fix login: Mina replied, but the program exited with code 1. \
             Go on with the reply? It starts: Login fixed."
        );
        assert!(app.take_run_actions().is_empty(), "not before you answer");
        command(&mut app, "/pipeline");
        let status = "is waiting for you on how Mina's run ended";
        assert!(app.last_log().contains(status), "{}", app.last_log());

        app.approve(true);
        assert_eq!(app.approval_count(), 0);
        let review = runs_asked(&mut app);
        assert!(review[0].1.contains("All of it."), "the whole reply");
        // The same for its review: the verdict in the reply counts.
        reply_and_exit(&mut app, "sec", &review[0].2, PASS);
        assert!(git_asked(&mut app).is_empty());
        app.approve(true);
        assert_eq!(ship_asked(&mut app).1.ticket, "#9");
    }

    #[test]
    fn your_y_on_any_run_of_the_loop_goes_on_as_if_it_had_exited_with_0() {
        let replies = [
            ("dev", "Done."),
            ("sec", "Too slow.\nVerdict: block"),
            ("dev", "Faster now."),
            ("sec", "A typo.\nVerdict: pass with nits"),
            ("dev", "Typo fixed."),
            ("sec", PASS),
            ("qa", "Tested."),
        ];
        // The runs started and what the pipeline recorded, but for the question itself.
        let loop_with_exit_at = |exits: Option<usize>| {
            let mut app = loop_app(r#"["security"]"#, "nit_round = true");
            command(&mut app, "/pipeline add login");
            let mut asked = Vec::new();
            for (i, (agent, text)) in replies.into_iter().enumerate() {
                let runs = runs_asked(&mut app);
                assert_eq!(runs.len(), 1, "{exits:?} {i}");
                if exits == Some(i) {
                    reply_and_exit(&mut app, agent, &runs[0].2, text);
                    assert_eq!(app.approval_count(), 1, "{i}");
                    app.approve(true);
                } else {
                    finish(&mut app, agent, &runs[0].2, true, text);
                }
                asked.extend(runs.into_iter().map(|(agent, prompt, _)| (agent, prompt)));
            }
            assert!(app.chain.is_none(), "{exits:?}");
            let mut story = story(&mut app);
            story.retain(|s| !s.ends_with(" Exited") && s != "answered Yes");
            (asked, story, statuses(&app))
        };
        let straight = loop_with_exit_at(None);
        for i in 0..replies.len() {
            assert_eq!(loop_with_exit_at(Some(i)), straight, "at run {i}");
        }
    }

    #[test]
    fn your_n_on_a_run_that_exited_after_its_reply_fails_the_stage() {
        let mut app = at_exited();
        app.approve(false);
        assert!(app.chain.is_none());
        assert_eq!(statuses(&app), [Failed, Pending]);
        assert!(has_log(
            &app,
            "[Pipeline] build failed: Mina's run failed: the program exited with code 1"
        ));
        assert!(app.take_run_actions().is_empty());
    }

    #[test]
    fn a_usage_limit_fails_the_stage_without_a_question() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        let work = runs_asked(&mut app);
        let limit = "You've hit your 5-hour limit";
        end_with_exit_1(&mut app, "dev", &work[0].2, limit, true);
        assert_eq!(app.approval_count(), 0);
        assert_eq!(statuses(&app), [Failed, Pending]);
    }

    #[test]
    fn a_restart_asks_again_about_a_run_that_exited_after_its_reply_and_starts_nothing() {
        /// A new app, and how one gets to a work run, whose tag it gives.
        type UpToWork = (fn() -> App, fn(&mut App) -> String);
        let apps: [UpToWork; 2] = [
            (gated_app, |app| {
                command(app, "/pipeline add login");
                runs_asked(app)[0].2.clone()
            }),
            (ship_app, |app| up_to_first_ticket(app).2),
        ];
        for (i, (new_app, up_to_work)) in apps.into_iter().enumerate() {
            let mut app = new_app();
            let work = up_to_work(&mut app);
            reply_and_exit(&mut app, "dev", &work, "Done.");
            let question = app.current_approval().unwrap().summary.clone();

            let mut app = restarted(&mut app, new_app, &format!("exited-{i}"));
            assert_eq!(app.approval_count(), 1);
            assert_eq!(app.current_approval().unwrap().summary, question);
            assert!(app.take_run_actions().is_empty(), "the work isn't redone");
            app.approve(true);
            assert_eq!(runs_asked(&mut app)[0].0, "sec", "its review is next");
            let saved = app.take_chain_change().unwrap().unwrap();
            let saved = serde_json::to_string(&saved).unwrap();
            assert!(!saved.contains("exited"), "{saved}");
        }
    }

    #[test]
    fn two_runs_that_exited_after_their_replies_are_asked_about_one_at_a_time() {
        let new_app = || loop_app(r#"["security", "qa"]"#, "");
        let start = || {
            let mut app = new_app();
            command(&mut app, "/pipeline add login");
            step(&mut app, "dev", "Done.");
            let runs = runs_asked(&mut app);
            // The one asked second exits first.
            reply_and_exit(&mut app, "qa", &runs[1].2, PASS);
            (app, runs[0].2.clone())
        };
        let about = |app: &App, who: &str| {
            assert_eq!(app.approval_count(), 1);
            let summary = &app.current_approval().unwrap().summary;
            assert!(summary.contains(&format!("{who} replied")), "{summary}");
        };
        let (mut app, kai) = start();
        about(&app, "Ren");
        reply_and_exit(&mut app, "sec", &kai, PASS);
        about(&app, "Ren");
        let mut app = restarted(&mut app, new_app, "exited-two");
        about(&app, "Ren");
        app.approve(true);
        about(&app, "Kai");
        assert!(runs_asked(&mut app).is_empty(), "Kai's review isn't in yet");
        app.approve(true);
        assert_eq!(app.approval_count(), 0);
        assert_eq!(runs_asked(&mut app)[0].0, "qa", "the next stage");

        // A restart starts the review that was still out again, next to the question.
        let (mut app, _) = start();
        let mut app = restarted(&mut app, new_app, "exited-one-out");
        about(&app, "Ren");
        step(&mut app, "sec", PASS);
        about(&app, "Ren");
        app.approve(true);
        assert_eq!(runs_asked(&mut app)[0].0, "qa", "the next stage");

        // Another run that fails ends the stage, and takes the question back.
        let (mut app, kai) = start();
        story(&mut app);
        finish(&mut app, "sec", &kai, false, "no credit");
        assert_eq!(app.approval_count(), 0);
        assert_eq!(story(&mut app), ["answered Stopped", "ended Failed"]);
    }

    #[test]
    fn in_a_pool_a_run_that_exited_after_its_reply_holds_up_only_its_ticket() {
        for accept in [true, false] {
            let mut app = pool_app("");
            let list = up_to_tickets(&mut app);
            let tickets = vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")];
            app.apply_ticket_list(&list, Ok(tickets.into()));
            ready_all(&mut app);
            let runs = runs_with_folders(&mut app);
            reply_and_exit(&mut app, "kai", &run_of(&runs, "kai").0, "Did B.");
            assert_eq!(app.approval_count(), 1);
            assert!(app.take_run_actions().is_empty(), "#3 waits for an agent");

            // Mina's ticket goes on to its review meanwhile.
            finish(&mut app, "dev", &run_of(&runs, "dev").0, true, "Did A.");
            let review = runs_with_folders(&mut app);
            finish(&mut app, "rev", &run_of(&review, "rev").0, true, PASS);
            assert_eq!(app.approval_count(), 1);
            assert_eq!(ready_all(&mut app), [3], "Mina is free for it");
            runs_with_folders(&mut app);

            app.approve(accept);
            let next: Vec<_> = runs_asked(&mut app).into_iter().map(|r| r.0).collect();
            let failed = app.ticket(2).unwrap().failed.clone();
            if accept {
                assert_eq!(next, ["rev"]);
                assert_eq!(failed, None);
            } else {
                assert!(next.is_empty(), "{next:?}");
                let why = "Kai's run failed: the program exited with code 1";
                assert_eq!(failed.as_deref(), Some(why));
            }
            assert!(app.chain.is_some(), "#3 is still out");
        }
    }

    #[test]
    fn a_ship_step_that_failed_after_a_failed_suite_asks_about_the_pull_request() {
        let (mut app, tag) = shipping_a_pool();
        let ig = app.chain.as_mut().unwrap().integration.as_mut().unwrap();
        ig.test = Some("failed: 1 failed".into());
        app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
        command(&mut app, "/pipeline");
        assert!(app.last_log().contains("on a ticket's pull request"));
        let mut app = restarted(&mut app, ship_pool_app, "unshipped-suite");
        let summary = &app.current_approval().unwrap().summary;
        assert!(summary.contains(RATE_LIMIT), "{summary}");
        app.approve(true);
        assert_eq!(app.approval_count(), 0, "not asked about the suite again");
        assert_eq!(ships_asked(&mut app)[0].1, 1);
    }

    #[test]
    fn neither_auto_mode_nor_an_always_allow_rule_ships_again() {
        let cfg = format!("[studio]\npermission_mode = \"auto\"\n{TICKET_APP}");
        let mut app = App::from_config(&StudioConfig::parse_toml(&cfg).unwrap());
        app.stages[1].ship = true;
        for agent in ["dev", "*"] {
            app.allow_rules.push(AllowRule {
                agent: agent.into(),
                pattern: AllowPattern::WorkspaceEdits,
            });
        }
        let rules = app.allow_rules.len();
        let tag = ship_first_in_turn(&mut app);
        app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
        app.on_tick_at(Instant::now() + Duration::from_secs(24 * 3600));
        assert!(app.take_run_actions().is_empty(), "nothing starts");
        assert_eq!(app.approval_count(), 1, "the question stays open");

        // `[A]` tries once, and the next failure asks again.
        assert!(!app.can_always_allow(app.current_approval().unwrap()));
        app.approve_always();
        assert_eq!(app.allow_rules.len(), rules, "no rule saved");
        let (tag, _) = ship_asked(&mut app);
        app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
        assert_eq!(app.approval_count(), 1);
        assert!(git_asked(&mut app).is_empty());
    }

    #[test]
    fn a_rejected_push_is_asked_about_with_git_s_reason() {
        let (mut app, tag) = shipping_in_turn();
        app.apply_ship_answer(
            &tag,
            unshipped(
                "git push failed: To github.com:o/r.git\n \
                 ! [rejected] hakoniwa/issue-9 -> hakoniwa/issue-9 (fetch first)\n\
                 error: failed to push some refs to 'github.com:o/r.git'\n\
                 hint: Updates were rejected because the remote contains work",
            ),
        );
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd: #9 Fix login: couldn't open its pull request: git push failed: To \
             github.com:o/r.git ! [rejected] hakoniwa/issue-9 -> hakoniwa/issue-9 (fetch first) \
             error: failed to push some refs to 'github.com:o/r.git'. Try again?"
        );
    }

    #[test]
    fn a_ship_stage_resumes_where_it_was() {
        // Stopped while #9's pull request was being opened: it is asked for again.
        let mut app = ship_app();
        let first = up_to_first_ticket(&mut app);
        finish(&mut app, "dev", &first.2, true, "Login fixed.");
        let review = runs_asked(&mut app);
        finish(&mut app, "sec", &review[0].2, true, PASS);
        let _ = ship_asked(&mut app);
        let saved = app.chain.clone().unwrap();
        assert!(saved.shipping.is_some());
        let saved: PipelineState =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();

        let mut app = ship_app();
        app.resume_pipeline(saved.clone());
        let (tag, req) = ship_asked(&mut app);
        assert_eq!(
            (req.ticket, req.base_branch.as_str()),
            ("#9".to_string(), "main")
        );
        app.apply_ship_answer(&tag, shipped(9, 1));
        assert!(
            runs_asked(&mut app)[0]
                .1
                .starts_with("/tdd #12 Add a parser")
        );

        // Stopped before the folder was ready: the tickets are listed again.
        let mut app = ship_app();
        app.resume_pipeline(PipelineState {
            default_branch: None,
            ..saved
        });
        assert!(list_asked(&mut app).is_some());
    }

    fn ticket(number: u64, title: &str) -> Ticket {
        Ticket {
            number,
            title: title.into(),
            parents: Vec::new(),
            unlabelled: false,
            open_blockers: Some(Default::default()),
            local: None,
        }
    }

    /// A ticket filed under issue `parent`.
    fn child(number: u64, title: &str, parent: u64) -> Ticket {
        Ticket {
            parents: vec![parent],
            ..ticket(number, title)
        }
    }

    /// Runs `/pipeline` up to the `tdd` stage asking for its tickets; returns the list's tag.
    fn up_to_tickets(app: &mut App) -> String {
        up_to_tickets_of(app, "build the parser")
    }

    fn up_to_tickets_of(app: &mut App, input: &str) -> String {
        command(app, &format!("/pipeline {input}"));
        let spec = runs_asked(app);
        finish(app, "dev", &spec[0].2, true, "Filed #12 and #9.");
        list_asked(app).expect("the tdd stage lists its tickets")
    }

    /// `ticket_app`, with `[worktrees]` and a setup step, in project `/work`.
    fn worktree_app() -> App {
        let mut app = ticket_app();
        app.worktrees = Some(crate::config::WorktreesConfig {
            setup: Some("make deps".into()),
            ..Default::default()
        });
        app.set_project_dir(PathBuf::from("/work"));
        app
    }

    /// The worktrees the app asked for, leaving the rest of what it asked for.
    fn worktrees_asked(app: &mut App) -> Vec<(String, crate::worktrees::WorktreeRequest)> {
        let (asked, rest): (Vec<_>, Vec<_>) = app
            .take_run_actions()
            .into_iter()
            .partition(|a| matches!(a, RunAction::Worktree(WorktreeAction::Prepare { .. })));
        app.run_actions = rest;
        asked
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Worktree(WorktreeAction::Prepare { tag, request }) => {
                    Some((tag, request))
                }
                _ => None,
            })
            .collect()
    }

    fn worktree_ready(path: &str) -> crate::worktrees::WorktreeAnswer {
        crate::worktrees::WorktreeAnswer::Ready(Ok(crate::worktrees::Ready {
            path: path.into(),
            default_branch: Some("main".into()),
            notes: vec!["made on a new branch hakoniwa/issue-9 from origin/main".into()],
        }))
    }

    #[test]
    fn with_worktrees_a_tickets_runs_wait_for_its_worktree_and_a_restart_checks_it_again() {
        use crate::worktrees::Base;
        const WT: &str = "/work/.worktrees/issue-9";
        let wt = Some(PathBuf::from(WT));
        let mut app = worktree_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        let first = worktrees_asked(&mut app);
        assert_eq!(first.len(), 1);
        let req = &first[0].1;
        assert_eq!(req.path, PathBuf::from(WT));
        assert_eq!(req.project, PathBuf::from("/work"));
        assert_eq!(req.base, Base::Default { or_head: true });
        assert_eq!(req.setup.as_deref(), Some("make deps"));
        assert!(!req.setup_completed);
        assert!(
            runs_asked(&mut app).is_empty(),
            "no work before its worktree is ready"
        );

        // Stopped while it was being set up: asked for again, still not set up.
        let saved = app.take_chain_change().unwrap().unwrap();
        assert_eq!(saved.parked.len(), 1);
        let mut app = worktree_app();
        app.resume_pipeline(saved);
        let again = worktrees_asked(&mut app);
        assert_eq!(again.len(), 1);
        assert!(!again[0].1.setup_completed);
        app.apply_worktree_answer(&first[0].0, worktree_ready(WT));
        assert!(
            runs_asked(&mut app).is_empty(),
            "an answer to the stopped app is ignored"
        );
        app.apply_worktree_answer(&again[0].0, worktree_ready(WT));
        assert!(has_log(
            &app,
            "[Pipeline] #9 Fix login: .worktrees/issue-9 made on a new branch hakoniwa/issue-9 from origin/main"
        ));
        let work = runs_with_folders(&mut app);
        assert_eq!(work.len(), 1);
        assert_eq!((work[0].0.as_str(), &work[0].2), ("dev", &wt));

        // The review runs there too; stopped during it, the worktree is checked first,
        // as set up, and the review runs there again.
        finish(&mut app, "dev", &work[0].1, true, "Fixed.");
        let review = runs_with_folders(&mut app);
        assert_eq!(review.len(), 1);
        assert_eq!((review[0].0.as_str(), &review[0].2), ("sec", &wt));
        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = worktree_app();
        app.resume_pipeline(saved);
        let check = worktrees_asked(&mut app);
        assert_eq!(check.len(), 1);
        assert!(check[0].1.setup_completed);
        assert!(runs_asked(&mut app).is_empty());
        app.apply_worktree_answer(&check[0].0, worktree_ready(WT));
        let rerun = runs_with_folders(&mut app);
        assert_eq!(rerun.len(), 1);
        assert_eq!((rerun[0].0.as_str(), &rerun[0].2), ("sec", &wt));
    }

    /// The runs the app asked for, with the env each was given.
    /// A run seen by the tests: its agent, its folder and its env.
    type SeenRun = (String, String, Vec<(String, String)>);

    fn runs_with_env(app: &mut App) -> Vec<SeenRun> {
        app.take_run_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Agent(AgentAction::Run {
                    agent, tag, env, ..
                }) => Some((agent, tag?, env)),
                _ => None,
            })
            .collect()
    }

    fn env_of<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn with_worktrees_each_ticket_gets_a_slot_its_runs_get_its_env_and_a_busy_slot_is_skipped() {
        use crate::worktrees::{Failure, WorktreeAnswer};
        let mut app = worktree_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(9, "Fix login"), ticket(12, "Add a parser")].into()),
        );
        let asked = worktrees_asked(&mut app);
        assert_eq!(asked.len(), 2);
        let slot = |req: &crate::worktrees::WorktreeRequest| {
            env_of(&req.env, "HAKONIWA_SLOT").map(str::to_string)
        };
        assert_eq!(slot(&asked[0].1).as_deref(), Some("0"));
        assert_eq!(
            slot(&asked[1].1).as_deref(),
            Some("1"),
            "the lowest slot not held"
        );
        assert_eq!(asked[0].1.probe, Some((20_000, 10)));
        assert_eq!(asked[1].1.probe, Some((20_010, 10)));
        assert_eq!(
            env_of(&asked[0].1.env, "HAKONIWA_DB_NAME"),
            Some("work_issue_9")
        );

        // Something else listens in slot 0: #9 moves to the lowest slot left, 2.
        app.apply_worktree_answer(
            &asked[0].0,
            WorktreeAnswer::Ready(Err(Failure::PortBusy(20_003))),
        );
        assert!(has_log(
            &app,
            "[Pipeline] #9 Fix login: port 20003 of slot 0 is in use by another program; trying the next slot"
        ));
        let retry = worktrees_asked(&mut app);
        assert_eq!(retry.len(), 1);
        assert_eq!(slot(&retry[0].1).as_deref(), Some("2"));
        assert_eq!(retry[0].1.probe, Some((20_020, 10)));

        // Its runs all get its env.
        app.apply_worktree_answer(&retry[0].0, worktree_ready("/work/.worktrees/issue-9"));
        let work = runs_with_env(&mut app);
        assert_eq!(work.len(), 1);
        assert_eq!(env_of(&work[0].2, "HAKONIWA_TICKET"), Some("9"));
        assert_eq!(env_of(&work[0].2, "HAKONIWA_PORT_BASE"), Some("20020"));
        finish(&mut app, "dev", &work[0].1, true, "Fixed.");
        let review = runs_with_env(&mut app);
        assert_eq!(review[0].0, "sec");
        assert_eq!(
            review[0].2, work[0].2,
            "the reviewer gets the ticket's env too"
        );

        // Saved with the ticket; a restart keeps the slot and doesn't probe a set-up one.
        let saved = app.take_chain_change().unwrap().unwrap();
        let t9 = &saved.tickets.as_ref().unwrap()[0];
        assert_eq!(t9.slot, Some(2));
        assert_eq!(
            t9.env.get("HAKONIWA_PORT_BASE").map(String::as_str),
            Some("20020")
        );
        assert_eq!(saved.busy_slots, [0]);
        let mut app = worktree_app();
        // Even with hakoniwa.toml changed meanwhile, a set-up ticket keeps its env.
        app.worktrees.as_mut().unwrap().port_base = 30_000;
        app.resume_pipeline(saved);
        let check = worktrees_asked(&mut app);
        let nine = check.iter().find(|(_, r)| r.ticket == 9).unwrap();
        assert_eq!(slot(&nine.1).as_deref(), Some("2"));
        assert_eq!(env_of(&nine.1.env, "HAKONIWA_PORT_BASE"), Some("20020"));
        assert_eq!(nine.1.probe, None);
    }

    /// A `tdd` stage worked by a pool of Mina (`dev`) and Kai (`kai`), reviewed by Ren,
    /// with `[worktrees]`, in project `/work`.
    fn pool_app(extra: &str) -> App {
        let cfg = StudioConfig::parse_toml(&format!(
            r#"
[studio]
{extra}

[worktrees]
setup = "make deps"
test = "make test"

[[agents]]
id = "dev"
name = "Mina"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
harness = "claude"

[[agents]]
id = "rev"
name = "Ren"
role = "review"
harness = "claude"

[[pipeline]]
name = "spec"
role = "dev"

[[pipeline]]
name = "tdd"
role = ["dev", "kai"]
skill = "tdd"
per_ticket = true
reviewers = ["review"]
max_fix_rounds = 1

[[pipeline]]
name = "test"
role = "rev"
"#
        ))
        .unwrap();
        let mut app = App::from_config(&cfg);
        app.set_project_dir(PathBuf::from("/work"));
        app
    }

    fn wt_of(n: u64) -> String {
        format!("/work/.worktrees/issue-{n}")
    }

    /// Answers every worktree the app asked for as ready; returns the tickets, in order.
    fn ready_all(app: &mut App) -> Vec<u64> {
        let asked = worktrees_asked(app);
        for (tag, req) in &asked {
            app.apply_worktree_answer(tag, worktree_ready(&wt_of(req.ticket)));
        }
        asked.iter().map(|(_, r)| r.ticket).collect()
    }

    /// The runs the app asked for: `(agent, tag, folder)`, by agent.
    fn run_of(runs: &[(String, String, Option<PathBuf>)], agent: &str) -> (String, PathBuf) {
        let r = runs
            .iter()
            .find(|r| r.0 == agent)
            .unwrap_or_else(|| panic!("no run for {agent}: {runs:?}"));
        (r.1.clone(), r.2.clone().unwrap())
    }

    #[test]
    fn a_pool_works_tickets_in_parallel_a_failed_one_only_fails_itself_and_fixes_go_back_to_who_did_it()
     {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        // Two agents, so two tickets at once, each in its worktree with its own slot.
        let asked = worktrees_asked(&mut app);
        let tickets: Vec<u64> = asked.iter().map(|(_, r)| r.ticket).collect();
        assert_eq!(tickets, [1, 2]);
        let slots: Vec<_> = asked
            .iter()
            .map(|(_, r)| env_of(&r.env, "HAKONIWA_SLOT").unwrap().to_string())
            .collect();
        assert_eq!(slots, ["0", "1"]);
        app.run_actions.extend(
            asked.into_iter().map(|(tag, request)| {
                RunAction::Worktree(WorktreeAction::Prepare { tag, request })
            }),
        );
        assert_eq!(ready_all(&mut app), [1, 2]);
        let runs = runs_with_folders(&mut app);
        assert_eq!(runs.len(), 2);
        let (one, wt1) = run_of(&runs, "dev");
        let (two, wt2) = run_of(&runs, "kai");
        assert_eq!(wt1, PathBuf::from(wt_of(1)));
        assert_eq!(wt2, PathBuf::from(wt_of(2)));
        assert!(has_log(&app, "[Pipeline] #1 A → Mina"));
        assert!(has_log(&app, "[Pipeline] #2 B → Kai"));

        // Kai's run fails: only #2 is out, and Kai takes #3.
        finish(&mut app, "kai", &two, false, "boom");
        assert!(app.chain.is_some(), "the stage goes on");
        assert_eq!(statuses(&app), [Done, Active, Pending]);
        assert!(has_log(
            &app,
            "[warn] [Pipeline] #2 B failed: Kai's run failed: boom"
        ));
        assert_eq!(ready_all(&mut app), [3]);
        let runs = runs_with_folders(&mut app);
        let (three, wt3) = run_of(&runs, "kai");
        assert_eq!(wt3, PathBuf::from(wt_of(3)));

        // Ren blocks Kai's #3: the fix goes back to Kai, not to the stage's first agent.
        finish(&mut app, "kai", &three, true, "Did C.");
        let review = runs_with_folders(&mut app);
        let (r3, at) = run_of(&review, "rev");
        assert_eq!(at, wt3);
        finish(
            &mut app,
            "rev",
            &r3,
            true,
            "Missing a test.\nVerdict: block",
        );
        let fix = runs_with_folders(&mut app);
        assert_eq!(fix.len(), 1);
        let (f3, at) = run_of(&fix, "kai");
        assert_eq!(at, wt3, "in the ticket's worktree");
        assert!(has_log(
            &app,
            "[Pipeline] #3 C: blocked by Ren; back to Kai (fix round 1/1)"
        ));
        finish(&mut app, "kai", &f3, true, "Added it.");
        let (r3, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r3, true, "Good.\nVerdict: pass");
        assert_eq!(app.approval_count(), 0, "#1 is still out");

        // Mina's #1 passes: everything is in, and you decide about the failed one.
        finish(&mut app, "dev", &one, true, "Did A.");
        let (r1, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r1, true, "Fine.\nVerdict: pass");
        assert_eq!(app.approval_count(), 1);
        let gate = app.current_approval().unwrap().summary.clone();
        assert!(
            gate.contains("Pipeline: tdd needs you. #2 B: Kai's run failed: boom.")
                && gate.ends_with("Go on without what failed?"),
            "{gate}"
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        let t2 = &saved.tickets.as_ref().unwrap()[1];
        assert_eq!(t2.failed.as_deref(), Some("Kai's run failed: boom"));
        assert_eq!(t2.agent.as_deref(), Some("kai"));
        app.approve(true);
        // The tickets done are integrated first; the next stage runs where they were merged.
        let asked = integration_asked(&mut app);
        let merging: Vec<u64> = asked[0].1.tickets.iter().map(|(n, _)| *n).collect();
        assert_eq!(merging, [1, 3], "not the failed one");
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 3], None, Some(Ok(()))));
        let test = runs_asked(&mut app);
        assert_eq!(test[0].0, "rev");
        assert!(
            test[0]
                .1
                .contains("## #2 B\nNot done: Kai's run failed: boom"),
            "{}",
            test[0].1
        );
        assert!(
            test[0].1.contains("merged #1, #3 in that order"),
            "{}",
            test[0].1
        );
    }

    #[test]
    fn in_a_pool_your_y_accepts_the_held_ticket_and_leaves_the_failed_one_failed() {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        finish(&mut app, "dev", &run_of(&runs, "dev").0, true, "Did A.");
        finish(&mut app, "kai", &run_of(&runs, "kai").0, true, "Did B.");
        let in_folder = |runs: &[(String, String, Option<PathBuf>)], n: u64| {
            let wt = Some(PathBuf::from(wt_of(n)));
            runs.iter().find(|r| r.2 == wt).unwrap().1.clone()
        };
        let reviews = runs_with_folders(&mut app);
        finish(&mut app, "rev", &in_folder(&reviews, 1), true, "Looks odd.");
        let block = "Missing a test.\nVerdict: block";
        finish(&mut app, "rev", &in_folder(&reviews, 2), true, block);
        let fix = runs_with_folders(&mut app);
        finish(&mut app, "kai", &run_of(&fix, "kai").0, false, "boom");
        assert_eq!(app.approval_count(), 1);
        app.approve(true);

        let stages = app.review_threads();
        let outcome: Vec<_> = stages[0]
            .threads
            .iter()
            .map(|t| {
                let r = &t.review;
                (
                    t.ticket.as_ref().unwrap().number,
                    r.accepted,
                    r.held.is_some(),
                    t.failed.is_some(),
                )
            })
            .collect();
        assert_eq!(outcome, [(1, true, false, false), (2, false, false, true)]);
        let standings: Vec<_> = app.reviews().iter().map(|t| t.standing).collect();
        assert_eq!(standings, [Standing::Accepted, Standing::Failed]);
    }

    const IG: &str = "/work/.worktrees/integration";

    /// The integrations the app asked for; leaves its other actions.
    fn integration_asked(app: &mut App) -> Vec<(String, crate::worktrees::IntegrateRequest)> {
        let (asked, rest): (Vec<_>, Vec<_>) = app
            .take_run_actions()
            .into_iter()
            .partition(|a| matches!(a, RunAction::Worktree(WorktreeAction::Integrate { .. })));
        app.run_actions = rest;
        asked
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Worktree(WorktreeAction::Integrate { tag, request }) => {
                    Some((tag, request))
                }
                _ => None,
            })
            .collect()
    }

    fn integrated(
        merged: &[u64],
        conflict: Option<(u64, &str)>,
        test: Option<Result<(), String>>,
    ) -> crate::worktrees::WorktreeAnswer {
        crate::worktrees::WorktreeAnswer::Integrated(Ok(crate::worktrees::Integrated {
            ready: crate::worktrees::Ready {
                path: IG.into(),
                default_branch: Some("main".into()),
                notes: Vec::new(),
            },
            merged: merged.to_vec(),
            conflict: conflict.map(|(ticket, path)| crate::pipeline::Conflict {
                ticket,
                paths: vec![path.into()],
            }),
            test,
            sha: "0123456789abcdef".into(),
        }))
    }

    /// Works every ticket of a pool stage through, each review passing, until the stage
    /// moves on from its tickets.
    fn work_all(app: &mut App) {
        loop {
            if app.chain.as_ref().is_some_and(|c| c.phase != Phase::Main) {
                return;
            }
            ready_all(app);
            let runs = runs_with_folders(app);
            if runs.is_empty() {
                return;
            }
            for (agent, tag, _) in runs {
                let text = if agent == "rev" {
                    "Fine.\nVerdict: pass"
                } else {
                    "Done."
                };
                finish(app, &agent, &tag, true, text);
            }
        }
    }

    #[test]
    fn a_pool_stage_integrates_its_tickets_in_order_and_holds_on_a_conflict_or_a_failed_suite() {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        assert_eq!(asked.len(), 1);
        let (tag, req) = &asked[0];
        let merging: Vec<_> = req.tickets.iter().map(|(n, p)| (*n, p.clone())).collect();
        assert_eq!(
            merging,
            [1, 2, 3].map(|n| (n, PathBuf::from(wt_of(n)))),
            "in ticket order, each from its worktree"
        );
        assert_eq!(req.worktree.path, PathBuf::from(IG));
        assert_eq!(
            req.worktree.branch.as_deref(),
            Some(crate::worktrees::INTEGRATION_BRANCH)
        );
        assert_eq!(req.test.as_deref(), Some("make test"));
        assert_eq!(req.worktree.setup.as_deref(), Some("make deps"));
        let env = &req.worktree.env;
        assert_eq!(env_of(env, "HAKONIWA_TICKET"), Some("integration"));
        assert_eq!(
            env_of(env, "HAKONIWA_SLOT"),
            Some("3"),
            "a slot no ticket holds"
        );
        assert_eq!(
            env_of(env, "COMPOSE_PROJECT_NAME"),
            Some("work-integration")
        );
        assert!(has_log(
            &app,
            "[Pipeline] tdd: integrating #1, #2, #3 in .worktrees/integration (slot 3)"
        ));
        app.pipeline_status();
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("is integrating its tickets"))
        );

        // #2 conflicts with #1: you decide.
        app.apply_worktree_answer(tag, integrated(&[1], Some((2, "src/app.rs")), None));
        let req = app.current_approval().unwrap();
        assert!(!app.reviews().is_empty());
        assert!(app.reviews_to_decide(req).is_empty(), "not about a review");
        let gate = req.summary.clone();
        assert_eq!(
            gate,
            "Pipeline: tdd needs you. #2 B conflicts with #1 in src/app.rs. Go on without #2? \
             Its issue stays open and its worktree and branch stay."
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        assert_eq!(saved.phase, Phase::Hold);
        let ig = saved.integration.unwrap();
        assert_eq!(ig.conflict.unwrap().ticket, 2);
        assert_eq!(ig.slot, Some(3));

        // Y: integrated again from the start, without #2.
        app.approve(true);
        assert!(has_log(
            &app,
            "[Pipeline] tdd: integrating again without #2"
        ));
        let again = integration_asked(&mut app);
        let merging: Vec<u64> = again[0].1.tickets.iter().map(|(n, _)| *n).collect();
        assert_eq!(merging, [1, 3]);
        assert_eq!(env_of(&again[0].1.worktree.env, "HAKONIWA_SLOT"), Some("3"));

        // The suite fails: you decide again.
        app.apply_worktree_answer(
            &again[0].0,
            integrated(
                &[1, 3],
                None,
                Some(Err("test 'make test' failed: 1 failed".into())),
            ),
        );
        let gate = app.current_approval().unwrap().summary.clone();
        assert_eq!(
            gate,
            "Pipeline: tdd needs you. The integration suite failed: test 'make test' failed: \
             1 failed. Go on anyway?"
        );

        // Y: the next stage, which works no tickets, runs in the integration worktree.
        app.approve(true);
        assert!(has_log(
            &app,
            "[Pipeline] tdd: going on although the integration suite failed"
        ));
        let actions = app.take_run_actions();
        // Not shipping: the integrated tickets' worktrees go; #2's, left out, stays.
        let removed: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                RunAction::Worktree(WorktreeAction::Remove { removal, .. }) => {
                    Some(removal.path.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(removed, [1, 3].map(|n| PathBuf::from(wt_of(n))));
        let runs: Vec<_> = actions
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Agent(AgentAction::Run {
                    agent,
                    prompt,
                    folder,
                    env,
                    ..
                }) => Some((agent, prompt, folder, env)),
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 1);
        let (agent, prompt, folder, env) = &runs[0];
        assert_eq!(agent, "rev");
        assert_eq!(folder.as_deref(), Some(std::path::Path::new(IG)));
        assert_eq!(env_of(env, "HAKONIWA_TICKET"), Some("integration"));
        assert!(has_log(
            &app,
            "[Pipeline] test: working in the integration worktree .worktrees/integration"
        ));
        for part in [
            "## Integration\nOn hakoniwa/integration at 0123456789ab: merged #1, #3 in that order.",
            "Left out, as they conflicted: #2. Their issues stay open",
            "The suite failed: test 'make test' failed: 1 failed. You chose to go on anyway.",
        ] {
            assert!(prompt.contains(part), "{part:?} not in {prompt}");
        }

        // That stage's own hold is about its own work, not the suite you already answered.
        app.chain.as_mut().unwrap().result = Some("QA: 2 bugs".into());
        app.open_hold();
        let hold = app.current_approval().unwrap().summary.clone();
        assert!(!hold.contains("integration"), "{hold}");
        app.pipeline_status();
        assert!(
            app.logs
                .back()
                .is_some_and(|l| l.text.contains("waiting for you on its review"))
        );
        app.approve(true);
        assert!(!has_log(
            &app,
            "[Pipeline] test: going on although the integration suite failed"
        ));
    }

    #[test]
    fn a_stage_whose_every_ticket_conflicted_still_says_which_were_left_out() {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        // #1 conflicts with what is on main already; then #2 does too.
        for n in [1, 2] {
            let asked = integration_asked(&mut app);
            app.apply_worktree_answer(&asked[0].0, integrated(&[], Some((n, "x.rs")), None));
            app.approve(true);
        }
        assert!(has_log(&app, "[Pipeline] tdd: no tickets to integrate"));
        // The next stage hears what was left out.
        let prompt = app
            .take_run_actions()
            .into_iter()
            .find_map(|a| match a {
                RunAction::Agent(AgentAction::Run { prompt, .. }) => Some(prompt),
                _ => None,
            })
            .unwrap();
        assert!(
            prompt
                .contains("## Integration\nnothing merged.\nLeft out, as they conflicted: #1, #2."),
            "{prompt}"
        );
    }

    /// The pull requests the app asked to open: `(tag, ticket, base, folder, body)`.
    fn ships_asked(app: &mut App) -> Vec<(String, u64, String, Option<PathBuf>, String)> {
        git_asked(app)
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Ticket(TicketAction::Ship {
                    tag,
                    request,
                    folder,
                    ..
                }) => Some((
                    tag,
                    request.ticket.trim_start_matches('#').parse().unwrap(),
                    request.base_branch,
                    folder,
                    request.body,
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_pool_works_an_unlabelled_ticket_after_your_y_and_its_pull_request_keeps_its_labels() {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        let list = up_to_tickets_of(&mut app, "#1 and #2");
        let tickets = vec![ticket(1, "A"), unlabelled(2, "B")];
        app.apply_ticket_list(&list, Ok(tickets.into()));
        assert!(
            app.take_run_actions().is_empty(),
            "no worktree before you answer"
        );
        app.approve(true);
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        assert_eq!(asked[0].1.tickets.len(), 2, "both integrated");
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 2], None, Some(Ok(()))));
        let mut removes = Vec::new();
        for (n, pr) in [(1, 1), (2, 2)] {
            let ship = app.take_run_actions().into_iter().find_map(|a| match a {
                RunAction::Ticket(TicketAction::Ship { tag, request, .. }) => Some((tag, request)),
                _ => None,
            });
            let (tag, req) = ship.expect("a pull request opened");
            removes.push(req.afterwards);
            app.apply_ship_answer(&tag, shipped(n, pr));
        }
        assert_eq!(
            removes,
            [Afterwards::RemoveLabel(1), Afterwards::KeepLabels]
        );
    }

    #[test]
    fn with_worktrees_an_unlabelled_ticket_gets_its_worktree_only_after_your_y() {
        let mut app = worktree_app();
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        assert!(worktrees_asked(&mut app).is_empty());
        app.approve(true);
        let asked = worktrees_asked(&mut app);
        assert_eq!(
            asked.iter().map(|(_, r)| r.ticket).collect::<Vec<_>>(),
            [42]
        );
    }

    #[test]
    fn a_shipping_pool_opens_each_integrated_tickets_pull_request_in_order_into_main() {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 3], Some((2, "x.rs")), None));
        app.approve(true);
        let again = integration_asked(&mut app);
        app.apply_worktree_answer(&again[0].0, integrated(&[1, 3], None, Some(Ok(()))));

        // #1 first, into main, from its worktree, with the order and the suite in its body.
        let ships = ships_asked(&mut app);
        assert_eq!(ships.len(), 1, "one at a time");
        let (tag, n, base, folder, body) = &ships[0];
        assert_eq!((*n, base.as_str()), (1, "main"));
        assert_eq!(folder.as_deref(), Some(std::path::Path::new(&wt_of(1))));
        assert!(
            body.starts_with("Closes #1.\n\nWorked in parallel"),
            "{body}"
        );
        assert!(
            body.contains(
                "Merge in this order: #1, #3. The full suite passed on all of them together."
            ),
            "{body}"
        );
        app.pipeline_status();
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("opening pull requests (0/2 open)"))
        );

        // A restart while shipping opens what isn't open yet, without integrating again.
        app.apply_ship_answer(tag, shipped(1, 1));
        let removed = app
            .take_run_actions()
            .iter()
            .filter(|a| matches!(a, RunAction::Worktree(WorktreeAction::Remove { removal, .. }) if removal.path == wt_of(1)))
            .count();
        assert_eq!(
            removed, 1,
            "#1's worktree goes once its pull request is open"
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = pool_app("");
        app.stages[1].ship = true;
        app.resume_pipeline(saved);
        let ships = ships_asked(&mut app);
        assert_eq!(ships.iter().map(|s| s.1).collect::<Vec<_>>(), [3]);
        assert!(integration_asked(&mut app).is_empty());
        app.apply_ship_answer(&ships[0].0, shipped(3, 3));

        // All open: the stage hands on, each ticket with its pull request; #2 has none.
        let runs = runs_asked(&mut app);
        assert_eq!(runs[0].0, "rev");
        for part in [
            "Pull request: https://github.com/o/r/pull/1",
            "Pull request: https://github.com/o/r/pull/3",
        ] {
            assert!(runs[0].1.contains(part), "{part:?} not in {}", runs[0].1);
        }
        assert!(!runs[0].1.contains("pull/2"));
    }

    #[test]
    fn a_shipping_pool_told_to_go_on_past_a_failed_suite_isnt_asked_again_after_a_restart() {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        // Only the integration says what the default branch is; the hold must keep it.
        app.chain.as_mut().unwrap().default_branch = None;
        let asked = integration_asked(&mut app);
        let failed = Err("test 'make test' failed: 1 failed\nmore output".to_string());
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 2], None, Some(failed)));
        app.approve(true);
        let ships = ships_asked(&mut app);
        assert_eq!((ships[0].1, ships[0].2.as_str()), (1, "main"));
        assert!(
            ships[0].4.contains(
                "The full suite failed on all of them together (test 'make test' failed: \
                 1 failed); the pipeline was told to go on anyway."
            ),
            "{}",
            ships[0].4
        );
        app.pipeline_status();
        assert!(
            app.logs
                .back()
                .is_some_and(|l| l.text.contains("opening pull requests (0/2 open)"))
        );

        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = pool_app("");
        app.stages[1].ship = true;
        app.resume_pipeline(saved);
        assert!(app.current_approval().is_none(), "you answered already");
        assert_eq!(ships_asked(&mut app)[0].1, 1);
    }

    #[test]
    fn pipeline_clean_runs_only_when_no_chain_does() {
        let mut app = pool_app("");
        command(&mut app, "/pipeline build the parser");
        app.take_run_actions();
        command(&mut app, "/pipeline clean");
        assert!(has_log(
            &app,
            "[Pipeline] can't clean while the chain runs (spec); /pipeline stop first"
        ));
        command(&mut app, "/pipeline stop");
        app.take_run_actions();
        command(&mut app, "/pipeline clean --force");
        let asked: Vec<_> = app
            .take_run_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Worktree(WorktreeAction::Clean { request, .. }) => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].force);
        assert_eq!(asked[0].dir, PathBuf::from(".worktrees"));
        assert_eq!(asked[0].teardown, None);
        app.apply_worktree_answer(
            "pipeline-clean",
            crate::worktrees::WorktreeAnswer::Cleaned(Ok(crate::worktrees::Cleaned {
                removed: vec![PathBuf::from(IG), PathBuf::from(wt_of(4))],
                kept: vec!["kept /work/.worktrees/issue-5: has changes".into()],
                warnings: vec!["removed issue-4, but teardown 'x' failed".into()],
            })),
        );
        assert!(has_log(
            &app,
            "[Pipeline] clean: removed 2 worktrees: .worktrees/integration, .worktrees/issue-4"
        ));
        assert!(has_log(
            &app,
            "[warn] [Pipeline] clean: kept /work/.worktrees/issue-5: has changes"
        ));

        assert!(has_log(
            &app,
            "[warn] [Pipeline] clean: removed issue-4, but teardown 'x' failed"
        ));

        // -f is --force; another flag starts neither a clean nor a chain; words are a goal.
        command(&mut app, "/pipeline clean -f");
        assert!(matches!(
            app.take_run_actions().as_slice(),
            [RunAction::Worktree(WorktreeAction::Clean { request, .. })] if request.force
        ));
        command(&mut app, "/pipeline clean --forse");
        assert!(app.chain.is_none() && app.take_run_actions().is_empty());
        assert!(has_log(&app, "[Pipeline] usage: /pipeline clean [--force]"));
        command(&mut app, "/pipeline clean up the parser");
        assert!(app.chain.is_some());

        let mut plain = ticket_app();
        command(&mut plain, "/pipeline clean");
        assert!(has_log(
            &plain,
            "[Pipeline] nothing to clean: hakoniwa.toml has no [worktrees] section"
        ));
    }

    #[test]
    fn a_restart_while_integrating_asks_again_and_a_stop_or_n_ends_it() {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let first = integration_asked(&mut app);
        let saved = app.take_chain_change().unwrap().unwrap();
        assert_eq!(saved.phase, Phase::Integrate);

        let mut app = pool_app("");
        app.resume_pipeline(saved);
        let again = integration_asked(&mut app);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].1.tickets, first[0].1.tickets);
        assert_eq!(
            again[0].1.worktree.env, first[0].1.worktree.env,
            "the same slot"
        );
        // An answer to the integration from before the restart is ignored.
        app.apply_worktree_answer(&first[0].0, integrated(&[1, 2], None, Some(Ok(()))));
        assert!(
            app.chain
                .as_ref()
                .is_some_and(|c| c.phase == Phase::Integrate)
        );

        app.stop_pipeline();
        let cancelled: Vec<_> = app
            .take_run_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::CancelWorktree { tag } => Some(tag),
                _ => None,
            })
            .collect();
        assert_eq!(cancelled, [again[0].0.clone()]);

        // N at a conflict stops the chain; the worktrees and branches stay.
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        app.apply_worktree_answer(&asked[0].0, integrated(&[1], Some((2, "a.rs")), None));
        app.approve(false);
        assert!(app.chain.is_none());
        assert!(app.take_run_actions().iter().all(|a| !matches!(
            a,
            RunAction::Worktree(WorktreeAction::Remove { .. })
                | RunAction::Worktree(WorktreeAction::Integrate { .. })
        )));
    }

    #[test]
    fn a_failed_setup_or_review_in_a_pool_takes_out_only_that_ticket() {
        use crate::worktrees::{Failure, WorktreeAnswer};
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        let asked = worktrees_asked(&mut app);
        app.apply_worktree_answer(
            &asked[0].0,
            WorktreeAnswer::Ready(Err(Failure::Error("setup 'make deps' failed".into()))),
        );
        assert!(app.chain.is_some());
        assert!(has_log(
            &app,
            "[warn] [Pipeline] #1 A failed: couldn't get its worktree ready: setup 'make deps' failed"
        ));
        app.apply_worktree_answer(&asked[1].0, worktree_ready(&wt_of(2)));
        let (two, _) = run_of(&runs_with_folders(&mut app), "kai");
        finish(&mut app, "kai", &two, true, "Did B.");
        // A review run that fails gives no verdict: you decide.
        let (r2, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r2, false, "rate limited");
        let gate = app.current_approval().unwrap().summary.clone();
        assert!(
            gate.contains("#1 A: couldn't get its worktree ready"),
            "{gate}"
        );
        assert!(gate.contains("#2 B: no verdict from Ren"), "{gate}");
    }

    #[test]
    fn once_the_budget_is_spent_a_pool_starts_no_new_ticket_or_fix_round() {
        let usd = crate::usage::Usd::parse(1.5).unwrap();
        for cost in [Cost::Reported(usd), Cost::Estimated(usd)] {
            a_pool_stops_once_it_spent(
                pool_app("budget_usd = 1.0"),
                cost,
                "blocked by Ren; no fix round, the budget is spent",
                "budget spent: 1 ticket not started",
                "not started: the budget ($1.00) is spent",
            );
        }
    }

    #[test]
    fn a_pool_stopped_by_the_budget_says_which_harnesses_that_leaves_out() {
        let mut app = budget_app_with_codex();
        codex_works_unpriced(&mut app);
        a_pool_stops_once_it_spent(
            app,
            Cost::reported(Some(1.5)),
            "blocked by Ren; no fix round, the budget (excl. Codex) is spent",
            "budget spent (excl. Codex): 1 ticket not started",
            "not started: the budget ($1.00, excl. Codex) is spent",
        );
    }

    /// A pool with a budget of $1, and a Codex agent outside the pipeline.
    fn budget_app_with_codex() -> App {
        pool_app(
            "budget_usd = 1.0\n\n[[agents]]\nid = \"cody\"\nname = \"Cody\"\nharness = \"codex\"",
        )
    }

    /// Codex says it used a lot, without a cost.
    fn codex_works_unpriced(app: &mut App) {
        app.apply_run_update(&crate::dispatch::RunUpdate::Usage {
            agent: "cody".into(),
            usage: UsageDelta {
                tokens: Tokens::new(900_000_000, 0, 90_000_000),
                cost: Cost::Unpriced,
            },
        });
    }

    /// Runs `app`, a pool with a budget of $1, whose first run says it used `cost`, which is
    /// more. Expects these messages: why a blocked review is `held`, the `log` line about the
    /// tickets not started, and the `note` on each of them.
    fn a_pool_stops_once_it_spent(mut app: App, cost: Cost, held: &str, log: &str, note: &str) {
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        let (one, _) = run_of(&runs, "dev");
        let (two, _) = run_of(&runs, "kai");
        app.apply_run_update(&crate::dispatch::RunUpdate::Usage {
            agent: "dev".into(),
            usage: UsageDelta {
                cost,
                ..Default::default()
            },
        });
        // Kai is free, but #3 doesn't start; a block gets no fix round.
        finish(&mut app, "kai", &two, true, "Did B.");
        assert!(worktrees_asked(&mut app).is_empty(), "no new ticket");
        let (r2, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r2, true, "Broken.\nVerdict: block");
        assert!(runs_with_folders(&mut app).is_empty(), "no fix round");
        assert!(has_log(
            &app,
            &format!("[Pipeline] #2 B: {held}; you decide")
        ));
        // What was out finishes; then you decide, told what didn't start.
        finish(&mut app, "dev", &one, true, "Did A.");
        let (r1, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r1, true, "Fine.\nVerdict: pass");
        assert!(has_log(&app, &format!("[Pipeline] {log}")));
        let gate = app.current_approval().unwrap().summary.clone();
        assert!(gate.contains(&format!("#3 C: {note}")), "{gate}");
        assert!(gate.contains(&format!("#2 B: {held}")), "{gate}");
        app.approve(false);
        assert!(app.chain.is_none());
    }

    #[test]
    fn in_a_pool_nits_go_back_to_who_did_the_ticket_until_the_budget_is_spent() {
        let mut app = pool_app("budget_usd = 1.0");
        app.stages[1].nit_round = true;
        app.stages[1].max_parallel = Some(2);
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        let (one, _) = run_of(&runs, "dev");
        let (two, _) = run_of(&runs, "kai");
        finish(&mut app, "dev", &one, true, "Did A.");
        let (r1, at) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r1, true, NITS);

        // Back to Mina, in #1's worktree.
        let (n1, folder) = run_of(&runs_with_folders(&mut app), "dev");
        assert_eq!(folder, at);
        assert!(has_log(&app, "[Pipeline] #1 A: nits → Mina"));

        // #2 passes: #3 starts, with Kai, as Mina is answering nits.
        finish(&mut app, "kai", &two, true, "Did B.");
        let (r2, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r2, true, PASS);
        let three = worktrees_asked(&mut app);
        assert_eq!(three.len(), 1);
        app.apply_worktree_answer(&three[0].0, worktree_ready(&wt_of(3)));
        let (w3, _) = run_of(&runs_with_folders(&mut app), "kai");

        finish(&mut app, "dev", &n1, true, "Renamed it.");
        let (r1, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r1, true, PASS);
        assert!(has_log(&app, "[Pipeline] #1 A: review passed"));

        // Once the budget is spent, nits pass with no nit round.
        app.apply_run_update(&crate::dispatch::RunUpdate::Usage {
            agent: "dev".into(),
            usage: UsageDelta {
                cost: Cost::reported(Some(1.5)),
                ..Default::default()
            },
        });
        finish(&mut app, "kai", &w3, true, "Did C.");
        let (r3, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r3, true, NITS);
        assert!(has_log(&app, "[Pipeline] #3 C: review passed"));
        assert!(!has_log(&app, "[Pipeline] #3 C: nits → Kai"));
    }

    #[test]
    fn a_failed_review_of_the_last_ticket_in_flight_still_starts_the_next() {
        let mut app = pool_app("");
        app.stages[1].max_parallel = Some(1);
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        assert_eq!(ready_all(&mut app), [1]);
        let (one, _) = run_of(&runs_with_folders(&mut app), "dev");
        finish(&mut app, "dev", &one, true, "Did A.");
        let (r1, _) = run_of(&runs_with_folders(&mut app), "rev");
        finish(&mut app, "rev", &r1, false, "rate limited");
        assert_eq!(ready_all(&mut app), [2], "#1 waits for you; #2 starts");
    }

    #[test]
    fn a_pool_stage_reached_with_the_budget_spent_asks_you_at_once() {
        let mut app = pool_app("budget_usd = 1.0");
        let list = up_to_tickets(&mut app);
        app.apply_run_update(&crate::dispatch::RunUpdate::Usage {
            agent: "dev".into(),
            usage: UsageDelta {
                cost: Cost::reported(Some(1.5)),
                ..Default::default()
            },
        });
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        assert!(worktrees_asked(&mut app).is_empty());
        assert!(has_log(
            &app,
            "[Pipeline] budget spent: 2 tickets not started"
        ));
        let gate = app.current_approval().unwrap().summary.clone();
        assert!(
            gate.contains("#1 A: not started: the budget ($1.00) is spent"),
            "{gate}"
        );
    }

    #[test]
    fn a_pool_stage_reached_with_the_budget_spent_says_what_that_leaves_out() {
        let mut app = budget_app_with_codex();
        let list = up_to_tickets(&mut app);
        codex_works_unpriced(&mut app);
        app.apply_run_update(&crate::dispatch::RunUpdate::Usage {
            agent: "dev".into(),
            usage: UsageDelta {
                cost: Cost::reported(Some(1.5)),
                ..Default::default()
            },
        });
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        assert!(worktrees_asked(&mut app).is_empty());
        assert!(has_log(
            &app,
            "[Pipeline] budget spent (excl. Codex): 2 tickets not started"
        ));
        let gate = app.current_approval().unwrap().summary.clone();
        assert!(
            gate.contains("#1 A: not started: the budget ($1.00, excl. Codex) is spent"),
            "{gate}"
        );
    }

    #[test]
    fn unpriced_usage_alone_never_spends_the_budget() {
        let mut app = budget_app_with_codex();
        let list = up_to_tickets(&mut app);
        codex_works_unpriced(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        assert_eq!(worktrees_asked(&mut app).len(), 2, "both tickets start");
    }

    /// A `tdd` stage with this `role`, and `more` at the end of the config. The agents are
    /// Mina (`dev`), Kai (`/dev`, and `/qa` as an extra role) and Ren (`qa`), the reviewer.
    fn role_pool_app(role: &str, more: &str) -> App {
        let toml = format!(
            r#"
[worktrees]

[[agents]]
id = "mina"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
role = "/dev"
roles = ["/qa"]
harness = "claude"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "tdd"
role = {role}
skill = "tdd"
per_ticket = true
reviewers = ["ren"]
{more}"#
        );
        let mut app = App::from_config(&StudioConfig::parse_toml(&toml).unwrap());
        app.set_project_dir(PathBuf::from("/work"));
        app
    }

    /// Starts the pipeline of a `role_pool_app` on tickets #1 to #`count`.
    fn list_tickets_up_to(app: &mut App, count: u64) {
        command(app, "/pipeline the backlog");
        let list = list_asked(app).unwrap_or_else(|| panic!("no list: {}", app.last_log()));
        let tickets: Vec<Ticket> = (1..=count).map(|n| ticket(n, "Work")).collect();
        app.apply_ticket_list(&list, Ok(tickets.into()));
    }

    /// Who took each ticket, by id, in the order of the tickets.
    fn takers(app: &App) -> Vec<Option<&str>> {
        let tickets = app.chain.as_ref().unwrap().tickets.iter().flatten();
        tickets.map(|t| t.agent.as_deref()).collect()
    }

    #[test]
    fn a_pool_given_as_a_role_works_a_ticket_with_each_agent_that_has_it() {
        let mut app = role_pool_app(r#"["dev"]"#, "");
        list_tickets_up_to(&mut app, 3);
        assert_eq!(ready_all(&mut app), [1, 2], "two devs, two tickets");
        assert_eq!(takers(&app), [Some("mina"), Some("kai"), None]);
    }

    #[test]
    fn a_pool_given_as_a_role_leaves_out_an_agent_without_a_harness() {
        let art = "[[agents]]\nid = \"art\"\nname = \"Art\"\nrole = \"dev\"\n";
        let mut app = role_pool_app(r#"["dev"]"#, art);
        list_tickets_up_to(&mut app, 4);
        assert_eq!(ready_all(&mut app), [1, 2], "Art takes no ticket");
        assert_eq!(takers(&app), [Some("mina"), Some("kai"), None, None]);
    }

    #[test]
    fn an_agent_a_pool_leads_to_twice_counts_once() {
        for role in [r#"["mina", "Mina "]"#, r#"["qa", "/qa"]"#] {
            let toml = format!(
                "[worktrees]\n[[pipeline]]\nname = \"a\"\nper_ticket = true\nrole = {role}"
            );
            let said = StudioConfig::parse_toml(&toml).unwrap_err().to_string();
            assert!(said.contains("twice"), "the same entry again: {said}");
        }
        let mut app = role_pool_app(r#"["kai", "dev"]"#, "");
        list_tickets_up_to(&mut app, 3);
        assert_eq!(ready_all(&mut app), [1, 2]);
        assert_eq!(takers(&app), [Some("kai"), Some("mina"), None]);
    }

    #[test]
    fn the_first_agent_of_the_expanded_pool_stands_for_the_stage() {
        let mut app = role_pool_app(r#"["/QA", "dev"]"#, "gate = true");
        command(&mut app, "/pipeline the backlog");
        assert!(has_log(&app, "[Pipeline] tdd → Kai"), "{}", app.last_log());
        let list = list_asked(&mut app).unwrap();
        app.apply_ticket_list(&list, Ok(vec![].into()));
        assert_eq!(app.approvals[0].agent_idx, Some(1), "Kai asks at the gate");
    }

    #[test]
    fn a_pool_entry_that_nobody_can_work_for_stops_the_start() {
        let more = "[[agents]]\nid = \"art\"\nname = \"Art\"\nrole = \"design\"\n";
        for (role, why) in [
            (
                r#"["dev", "ops"]"#,
                "'ops' in its role list is no agent, nor a role of one with a harness",
            ),
            (
                r#"["dev", "design"]"#,
                "'design' in its role list is no agent, nor a role of one with a harness",
            ),
            (
                r#"["dev", "Art"]"#,
                "'Art' in its role list has no harness to run it",
            ),
        ] {
            let mut app = role_pool_app(role, more);
            command(&mut app, "/pipeline the backlog");
            assert!(app.chain.is_none());
            let said = format!("[Pipeline] can't start: stage tdd: {why}");
            assert!(has_log(&app, &said), "{}", app.last_log());
        }
    }

    #[test]
    fn a_role_two_agents_share_is_one_stage_agent_only_as_a_list() {
        let shared =
            "[[agents]]\nid = \"tara\"\nname = \"Tara\"\nrole = \"qa\"\nharness = \"claude\"\n";
        let mut app = role_pool_app(r#""qa""#, shared);
        command(&mut app, "/pipeline the backlog");
        assert!(app.chain.is_none());
        let why = "[Pipeline] can't start: stage tdd: 'qa' matches Ren, Tara; name one of them";
        assert!(has_log(
            &app,
            &format!("{why}, or all with role = [\"qa\"]")
        ));

        // A stage that is one run can't have a list.
        app.stages[0].per_ticket = false;
        command(&mut app, "/pipeline the backlog");
        assert!(has_log(&app, why), "{}", app.last_log());
    }

    #[test]
    fn the_next_ticket_goes_to_an_idle_agent_before_one_busy_with_a_review() {
        let mut app = role_pool_app(r#"["dev"]"#, "");
        app.stages[0].reviewers = vec!["mina".into()];
        list_tickets_up_to(&mut app, 3);
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        finish(&mut app, "mina", &run_of(&runs, "mina").0, true, "Did 1.");
        let (review, _) = run_of(&runs_with_folders(&mut app), "mina");
        finish(&mut app, "kai", &run_of(&runs, "kai").0, true, "Did 2.");
        // Both devs are free once #1 has passed, but Mina still has #2 to review.
        finish(&mut app, "mina", &review, true, "Fine.\nVerdict: pass");
        assert_eq!(takers(&app), [Some("mina"), Some("kai"), Some("kai")]);
    }

    #[test]
    fn a_new_role_label_during_a_pipeline_doesnt_change_the_pool() {
        let mut app = role_pool_app(r#"["dev"]"#, "");
        app.apply_event(event(r#"{"agent":"kai","role":"resting"}"#));
        app.apply_event(event(r#"{"agent":"ren","role":"dev"}"#));
        list_tickets_up_to(&mut app, 3);
        app.apply_event(event(r#"{"agent":"mina","role":"resting"}"#));
        assert_eq!(takers(&app), [Some("mina"), Some("kai"), None]);
        ready_all(&mut app);
        let (one, _) = run_of(&runs_with_folders(&mut app), "mina");
        finish(&mut app, "mina", &one, true, "Did 1.");
        let (review, _) = run_of(&runs_with_folders(&mut app), "ren");
        finish(&mut app, "ren", &review, true, "Fine.\nVerdict: pass");
        assert_eq!(takers(&app), [Some("mina"), Some("kai"), Some("mina")]);
    }

    #[test]
    fn a_pipelines_start_records_the_ids_of_the_expanded_pool() {
        let agents = |app: &mut App| {
            command(app, "/pipeline --from tdd the backlog");
            match app.take_pipeline_events().remove(0).event {
                Event::Started { stages, .. } => stages.into_iter().map(|s| s.agents).collect(),
                other => panic!("{other:?}"),
            }
        };
        let mut app = role_pool_app(r#"["qa", "Kai", "dev"]"#, "");
        let recorded: Vec<Vec<String>> = agents(&mut app);
        assert_eq!(recorded, [["kai", "ren", "mina"]]);

        // On a skipped stage, an entry that leads to nobody stays as the config has it.
        let mut app = role_pool_app(r#"["dev"]"#, "");
        let mut skipped = app.stages[0].clone();
        skipped.name = "old".into();
        skipped.pool = vec!["ops".into(), "dev".into()];
        app.stages.insert(0, skipped);
        let recorded: Vec<Vec<String>> = agents(&mut app);
        assert_eq!(recorded[0], ["ops", "mina", "kai"]);
    }

    /// The team of a `role_pool_app` and Tara (`qa`, and `security` as an extra role), with one
    /// stage: `tdd`, whose `[[pipeline]]` entry goes on with `stage`.
    fn slot_app(stage: &str) -> App {
        let tara = "[[agents]]\nid = \"tara\"\nname = \"Tara\"\nrole = \"qa\"\n\
                    roles = [\"security\"]\nharness = \"claude\"\n";
        let stage = format!("[[pipeline]]\nname = \"tdd\"\n{stage}");
        let mut app = role_pool_app(r#""mina""#, &format!("{tara}{stage}"));
        app.stages.remove(0);
        app.pipeline.remove(0);
        app
    }

    /// A review slot without a prompt.
    fn slot(role: &str) -> ReviewSlot {
        ReviewSlot {
            role: role.into(),
            prompt: None,
        }
    }

    /// Who the runs the app asked for go to, by id, in the order it asked.
    fn asked(app: &mut App) -> Vec<String> {
        runs_asked(app).into_iter().map(|run| run.0).collect()
    }

    /// A restart of the pipeline in `app`, with the config edited to `new_app` meanwhile. The
    /// state goes through JSON, as in `pipeline.json`, so a field that isn't saved is lost here
    /// too.
    fn restarted_with(app: &mut App, mut new_app: App) -> App {
        let saved = serde_json::to_string(&app.take_chain_change().unwrap().unwrap()).unwrap();
        new_app.resume_pipeline(serde_json::from_str(&saved).unwrap());
        new_app
    }

    #[test]
    fn review_slots_go_to_others_than_the_author_the_fixed_reviewers_and_each_other() {
        let mut app = slot_app(
            r#"
role = "mina"
reviewers = [{ role = "/Dev" }, "ren", { role = "qa" }]
"#,
        );
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        assert_eq!(asked(&mut app), ["ren", "kai", "tara"]);
        for line in [
            "[Pipeline] tdd review → Ren",
            "[Pipeline] tdd review (Dev) → Kai",
            "[Pipeline] tdd review (qa) → Tara",
        ] {
            assert!(has_log(&app, line), "{line}");
        }
    }

    #[test]
    fn two_tickets_under_review_at_once_go_to_two_idle_reviewers() {
        let mut app = slot_app(
            r#"
role = ["dev"]
per_ticket = true
reviewers = [{ role = "qa" }]
"#,
        );
        // Kai is `qa` too, but at work on #2 when #1 needs its review, and then its author.
        list_tickets_up_to(&mut app, 2);
        ready_all(&mut app);
        let work = runs_with_folders(&mut app);
        finish(&mut app, "mina", &run_of(&work, "mina").0, true, "Did 1.");
        finish(&mut app, "kai", &run_of(&work, "kai").0, true, "Did 2.");
        assert!(has_log(&app, "[Pipeline] #1 Work review (qa) → Ren"));
        assert!(has_log(&app, "[Pipeline] #2 Work review (qa) → Tara"));
        assert_eq!(asked(&mut app), ["ren", "tara"]);
    }

    #[test]
    fn devs_of_a_pool_review_each_others_tickets() {
        let mut app = slot_app(
            r#"
role = ["dev"]
per_ticket = true
reviewers = [{ role = "dev" }]
"#,
        );
        list_tickets_up_to(&mut app, 2);
        ready_all(&mut app);
        let work = runs_with_folders(&mut app);
        finish(&mut app, "mina", &run_of(&work, "mina").0, true, "Did 1.");
        assert_eq!(asked(&mut app), ["kai"]);
        finish(&mut app, "kai", &run_of(&work, "kai").0, true, "Did 2.");
        assert_eq!(asked(&mut app), ["mina"]);
    }

    #[test]
    fn a_stage_where_an_author_would_leave_a_slot_empty_doesnt_start() {
        for (stage, author, role) in [
            // Tara is the only one for security, so she can't review her own ticket.
            (
                "role = [\"mina\", \"tara\"]\nper_ticket = true\n\
                 reviewers = [{ role = \"security\" }]",
                "Tara",
                "security",
            ),
            (
                "role = \"mina\"\nreviewers = [\"tara\", { role = \"qa\" }, { role = \"security\" }]",
                "Mina",
                "security",
            ),
            (
                "role = \"mina\"\nreviewers = [{ role = \"ops\" }]",
                "Mina",
                "ops",
            ),
        ] {
            let mut app = slot_app(stage);
            command(&mut app, "/pipeline add login");
            assert!(app.chain.is_none(), "{stage}");
            let said = format!(
                "[Pipeline] can't start: stage tdd: when {author} does the work, \
                 nobody is left to review it as {role}"
            );
            assert!(has_log(&app, &said), "{}", app.last_log());
        }
    }

    #[test]
    fn a_slot_nobody_can_fill_after_a_config_edit_holds_the_work_for_you() {
        let edited = r#"
role = "mina"
reviewers = ["ren", "tara", { role = "security" }]
"#;
        let mut app = slot_app("role = \"mina\"\nreviewers = [{ role = \"security\" }]");
        command(&mut app, "/pipeline add login");
        let mut app = restarted_with(&mut app, slot_app(edited));
        step(&mut app, "mina", "Login added.");
        assert!(runs_asked(&mut app).is_empty(), "nobody is asked");
        let why = "nobody left to review it as security";
        assert!(has_log(&app, &format!("[Pipeline] tdd: {why}; you decide")));
        let asks = app.current_approval().unwrap().summary.clone();
        assert!(asks.contains(why), "{asks}");
        app.approve(true);
        assert!(app.chain.is_none(), "your Y goes on");
        assert_eq!(statuses(&app), [Done]);
    }

    #[test]
    fn a_ticket_nobody_can_review_after_a_config_edit_is_held_while_others_go_on() {
        let stage = |slot: &str| {
            slot_app(&format!(
                "role = [\"mina\", \"tara\"]\nper_ticket = true\nreviewers = [{{ role = \"{slot}\" }}]"
            ))
        };
        let mut app = stage("qa");
        list_tickets_up_to(&mut app, 2);
        ready_all(&mut app);
        let mut app = restarted_with(&mut app, stage("security"));
        ready_all(&mut app);
        let work = runs_with_folders(&mut app);
        finish(&mut app, "tara", &run_of(&work, "tara").0, true, "Did 2.");
        assert!(asked(&mut app).is_empty());
        assert_eq!(app.approval_count(), 0, "#1 is still out");
        finish(&mut app, "mina", &run_of(&work, "mina").0, true, "Did 1.");
        step(&mut app, "tara", PASS);
        let asks = app.current_approval().unwrap().summary.clone();
        assert!(
            asks.contains("#2 Work: nobody left to review it as security"),
            "{asks}"
        );
    }

    #[test]
    fn whoever_did_the_work_doesnt_review_it_after_a_config_edit_gives_the_stage_to_another() {
        let stage = |who: &str| {
            slot_app(&format!(
                "role = \"{who}\"\nreviewers = [{{ role = \"qa\" }}]"
            ))
        };
        let mut app = stage("ren");
        command(&mut app, "/pipeline add login");
        // Ren's run goes on, though the stage is Kai's now.
        let mut app = restarted_with(&mut app, stage("kai"));
        step(&mut app, "ren", "Login added.");
        assert_eq!(asked(&mut app), ["tara"]);
    }

    #[test]
    fn slots_work_on_a_ship_stage_without_a_pool() {
        let mut app = ship_app();
        app.stages[1].reviewers.clear();
        app.stages[1].review_slots = vec![slot("security")];
        let work = up_to_first_ticket(&mut app);
        finish(&mut app, "dev", &work.2, true, "Login fixed.");
        step(&mut app, "sec", "No test.\nVerdict: block");
        assert!(has_log(
            &app,
            "[Pipeline] #9 Fix login review (security) → Kai"
        ));
        step(&mut app, "dev", "Test added.");
        step(&mut app, "sec", PASS);
        assert_eq!(ship_asked(&mut app).1.ticket, "#9");
    }

    #[test]
    fn a_fixed_reviewer_in_the_pool_reviews_every_ticket_their_own_too() {
        let mut app = slot_app(
            r#"
role = ["mina", "kai"]
per_ticket = true
reviewers = ["kai"]
"#,
        );
        list_tickets_up_to(&mut app, 2);
        ready_all(&mut app);
        let work = runs_with_folders(&mut app);
        finish(&mut app, "mina", &run_of(&work, "mina").0, true, "Did 1.");
        finish(&mut app, "kai", &run_of(&work, "kai").0, true, "Did 2.");
        assert_eq!(asked(&mut app), ["kai", "kai"]);
        assert!(has_log(&app, "[Pipeline] #2 Work review → Kai"));
    }

    #[test]
    fn a_fixed_reviewers_role_that_two_share_is_an_error_that_suggests_a_slot() {
        let mut app = slot_app("role = \"mina\"\nreviewers = [\"qa\"]");
        command(&mut app, "/pipeline add login");
        assert!(app.chain.is_none());
        let said = "[Pipeline] can't start: stage tdd reviewer: 'qa' matches Ren, Tara; \
                    name one of them, or have one picked with { role = \"qa\" }";
        assert!(has_log(&app, said), "{}", app.last_log());

        let mut app = slot_app("role = \"mina\"\nreviewers = [\" @qa \"]");
        command(&mut app, "/pipeline add login");
        let slot = "have one picked with { role = \"qa\" }";
        assert!(app.last_log().contains(slot), "{}", app.last_log());

        let mut app = slot_app("role = \"mina\"\nreviewers = [\"nobody\"]");
        command(&mut app, "/pipeline add login");
        assert!(!app.last_log().contains("{ role"), "{}", app.last_log());
    }

    /// Has each of `reviewers` answer the run it was just asked for with `text`.
    fn answer_all(app: &mut App, reviewers: &[&str], text: &str) {
        let runs = runs_asked(app);
        let asked: Vec<&str> = runs.iter().map(|run| run.0.as_str()).collect();
        assert_eq!(asked, reviewers);
        for (who, _, tag) in &runs {
            finish(app, who, tag, true, text);
        }
    }

    const BLOCK: &str = "No test.\nVerdict: block";

    #[test]
    fn whoever_filled_a_slot_looks_again_after_a_fix_round_a_nit_round_and_a_restart() {
        let stage = |slot: &str| {
            slot_app(&format!(
                "role = [\"mina\", \"kai\"]\nper_ticket = true\nnit_round = true\n\
                 reviewers = [{{ role = \"{slot}\" }}]"
            ))
        };
        let mut app = stage("qa");
        list_tickets_up_to(&mut app, 2);
        ready_all(&mut app);
        let work = runs_with_folders(&mut app);
        // Kai comes first for `qa`, but is at work on #2.
        finish(&mut app, "mina", &run_of(&work, "mina").0, true, "Did 1.");
        let (review, _) = run_of(&runs_with_folders(&mut app), "ren");
        finish(&mut app, "kai", &run_of(&work, "kai").0, true, "Did 2.");
        step(&mut app, "tara", PASS);
        // Kai is idle from here on, so filling the slot again would pick Kai.
        finish(&mut app, "ren", &review, true, BLOCK);
        step(&mut app, "mina", "Test added.");
        step(&mut app, "ren", "Typo.\nVerdict: pass with nits");
        step(&mut app, "mina", "Renamed.");
        step(&mut app, "ren", BLOCK);
        // The slot in the edited config is only for work not reviewed yet.
        let mut app = restarted_with(&mut app, stage("security"));
        ready_all(&mut app);
        step(&mut app, "mina", "Fixed again.");
        step(&mut app, "ren", PASS);
        assert!(has_log(&app, "[Pipeline] #1 Work: review passed"));
    }

    /// A pipeline whose first review, by Kai (`qa`) and Tara (`security`), blocked Mina's
    /// work, restarted during her fix with the config changed by `edit`. The fix is done.
    fn fixed_after_an_edit(edit: impl Fn(&mut App)) -> App {
        let slots = "role = \"mina\"\nreviewers = [{ role = \"qa\" }, { role = \"security\" }]";
        let mut app = slot_app(slots);
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        answer_all(&mut app, &["kai", "tara"], BLOCK);
        let mut edited = slot_app(slots);
        // Nobody is `ops`: were the config's slots used, the work would be held.
        edited.stages[0].review_slots = vec![slot("ops")];
        edit(&mut edited);
        let mut app = restarted_with(&mut app, edited);
        step(&mut app, "mina", "Test added.");
        app
    }

    /// Whom the app just asked to review, by id, each with the paragraph of their prompt that
    /// says what to look at.
    fn focuses(app: &mut App) -> Vec<(String, Option<String>)> {
        let focus = |prompt: &str| {
            let mut paragraphs = prompt.split("\n\n");
            let focus = paragraphs.find(|p| p.starts_with("Review it as "));
            focus.map(String::from)
        };
        let runs = runs_asked(app).into_iter();
        runs.map(|(who, prompt, _)| (who, focus(&prompt))).collect()
    }

    /// `agent` was asked to look at what `focus` says, or at nothing in particular.
    fn told(agent: &str, focus: Option<&str>) -> (String, Option<String>) {
        (agent.into(), focus.map(String::from))
    }

    #[test]
    fn each_slots_reviewer_is_told_what_their_own_slot_asks_for() {
        let mut app = slot_app(
            r#"
role = "mina"
reviewers = [
  "ren",
  { role = "dev", prompt = "Check the tests." },
  { role = "security", prompt = "Check paths." },
]
"#,
        );
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        let dev = "Review it as dev: Check the tests. \
                   Something else that must be fixed still blocks.";
        let security = "Review it as security: Check paths. \
                        Something else that must be fixed still blocks.";
        assert_eq!(
            focuses(&mut app),
            [
                told("ren", None),
                told("kai", Some(dev)),
                told("tara", Some(security))
            ]
        );
    }

    #[test]
    fn the_cookbooks_cross_functional_team_loads_and_each_ticket_gets_its_three_reviews() {
        let cookbook = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/cookbook.md");
        let cookbook = std::fs::read_to_string(cookbook).unwrap();
        let example = cookbook
            .split("### A cross-functional team\n")
            .nth(1)
            .unwrap();
        let toml = example.split("```toml\n").nth(1).unwrap();
        let toml = toml.split("```").next().unwrap();
        let mut app = App::from_config(&StudioConfig::parse_toml(toml).unwrap());

        list_tickets_up_to(&mut app, 1);
        ready_all(&mut app);
        step(&mut app, "mina", "Did 1.");
        let told = focuses(&mut app);
        let who: Vec<&str> = told.iter().map(|(who, _)| who.as_str()).collect();
        assert_eq!(who, ["kai", "ren", "tara"]);
        for ((_, focus), role) in told.iter().zip(["dev", "qa", "security"]) {
            let focus = focus.as_deref().unwrap();
            assert!(
                focus.starts_with(&format!("Review it as {role}: ")),
                "{focus}"
            );
        }
        assert!(app.stages[0].ship);
    }

    #[test]
    fn a_slots_reviewer_is_told_the_same_after_a_fix_a_nit_round_and_a_restart() {
        let stage = |prompt: &str| {
            slot_app(&format!(
                "role = \"mina\"\nnit_round = true\n\
                 reviewers = [{{ role = \"security\", prompt = \"{prompt}\" }}]"
            ))
        };
        let same = "Review it as security: Check paths. \
                    Something else that must be fixed still blocks.";
        let mut app = stage("Check paths.");
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        // The config is edited before each restart: during a review, a fix and a nit round.
        let edited = || stage("Check spelling.");
        for (verdict, answer) in [
            (BLOCK, "Test added."),
            ("Typo.\nVerdict: pass with nits", "Renamed."),
        ] {
            let mut again = restarted_with(&mut app, edited());
            assert_eq!(focuses(&mut again), [told("tara", Some(same))]);
            app = restarted_with(&mut again, edited());
            step(&mut app, "tara", verdict);
            app = restarted_with(&mut app, edited());
            step(&mut app, "mina", answer);
        }
        assert_eq!(focuses(&mut app), [told("tara", Some(same))]);
    }

    #[test]
    fn a_slot_filled_again_keeps_its_prompt() {
        let stage = "role = \"mina\"\n\
                     reviewers = [{ role = \"qa\", prompt = \"Check the criteria.\" }]";
        let mut app = slot_app(stage);
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        step(&mut app, "kai", BLOCK);
        let mut without_kai = slot_app(&stage.replace("criteria", "spelling"));
        without_kai.agents[1].harness = None;
        let mut app = restarted_with(&mut app, without_kai);
        step(&mut app, "mina", "Test added.");
        let same = "Review it as qa: Check the criteria. \
                    Something else that must be fixed still blocks.";
        assert_eq!(focuses(&mut app), [told("ren", Some(same))]);
    }

    #[test]
    fn slots_saved_before_they_had_prompts_load_without_one() {
        let mut app = slot_app("role = \"mina\"\nreviewers = [{ role = \"security\" }]");
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        step(&mut app, "tara", BLOCK);
        let saved = app.take_chain_change().unwrap().unwrap();
        let json = serde_json::to_value(saved).unwrap();
        // As the version before wrote it, which a slot without a prompt still is.
        let before = serde_json::json!([{ "role": "security", "agent": "tara" }]);
        assert_eq!(json["assigned"], before);
        let mut app = slot_app(
            "role = \"mina\"\n\
             reviewers = [{ role = \"security\", prompt = \"Check paths.\" }]",
        );
        app.resume_pipeline(serde_json::from_value(json).unwrap());
        step(&mut app, "mina", "Test added.");
        assert_eq!(focuses(&mut app), [told("tara", None)]);
    }

    #[test]
    fn only_a_slot_whose_agent_cant_review_any_more_is_filled_again() {
        type Edit = fn(&mut App);
        let cases: [(&str, Edit, &[&str]); 5] = [
            ("nothing changed", |_| {}, &["kai", "tara"]),
            ("gone", |app| drop(app.agents.remove(1)), &["ren", "tara"]),
            (
                "no harness",
                |app| app.agents[1].harness = None,
                &["ren", "tara"],
            ),
            (
                "now a fixed reviewer",
                |app| app.stages[0].reviewers = vec!["kai".into()],
                &["kai", "ren", "tara"],
            ),
            (
                "now the author",
                |app| app.stages[0].role = Some("kai".into()),
                &["ren", "tara"],
            ),
        ];
        for (what, edit, reviewers) in cases {
            let mut app = fixed_after_an_edit(edit);
            assert_eq!(asked(&mut app), reviewers, "{what}");
        }
    }

    #[test]
    fn a_slot_filled_again_is_kept_too() {
        let mut app = fixed_after_an_edit(|app| app.agents[1].harness = None);
        answer_all(&mut app, &["ren", "tara"], BLOCK);
        let same_config = slot_app("role = \"mina\"\nreviewers = [{ role = \"qa\" }]");
        // Kai can review again, but Ren has seen the work.
        let mut app = restarted_with(&mut app, same_config);
        step(&mut app, "mina", "Fixed again.");
        assert_eq!(asked(&mut app), ["ren", "tara"]);
    }

    #[test]
    fn work_is_held_when_nobody_can_fill_a_slot_again() {
        let mut app =
            fixed_after_an_edit(|app| app.stages[0].reviewers = vec!["ren".into(), "tara".into()]);
        assert!(asked(&mut app).is_empty(), "nobody is asked");
        let why = "nobody left to review it as security";
        assert!(has_log(&app, &format!("[Pipeline] tdd: {why}; you decide")));
        assert!(app.current_approval().unwrap().summary.contains(why));
    }

    /// Mina's work, blocked by Ren as a fixed reviewer and fixed after a restart with
    /// `reviewers` in the config.
    fn fixed_after_ren_blocked(reviewers: &str) -> App {
        let stage = |list: &str| slot_app(&format!("role = \"mina\"\nreviewers = {list}"));
        let mut app = stage("[\"ren\"]");
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        step(&mut app, "ren", BLOCK);
        let mut app = restarted_with(&mut app, stage(reviewers));
        step(&mut app, "mina", "Test added.");
        app
    }

    #[test]
    fn a_slot_added_before_a_restart_is_not_for_work_already_reviewed() {
        let mut app = fixed_after_ren_blocked("[\"ren\", \"kai\", { role = \"security\" }]");
        assert_eq!(asked(&mut app), ["ren", "kai"], "fixed reviewers do change");
    }

    #[test]
    fn reviewed_work_left_with_no_reviewer_by_a_config_edit_is_held() {
        let mut app = fixed_after_ren_blocked("[{ role = \"security\" }]");
        assert!(asked(&mut app).is_empty());
        let why = "[Pipeline] tdd: nobody left to review it; you decide";
        assert!(has_log(&app, why), "{}", app.last_log());
        assert_eq!(app.approval_count(), 1);
    }

    #[test]
    fn work_under_review_saved_before_slots_were_kept_gets_its_slots_filled() {
        let stage = "role = \"mina\"\nreviewers = [{ role = \"security\" }]";
        let mut app = slot_app(stage);
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        step(&mut app, "tara", BLOCK);
        let saved = app.take_chain_change().unwrap().unwrap();
        let mut json = serde_json::to_value(saved).unwrap();
        let fields = json.as_object_mut().unwrap();
        assert!(fields.remove("assigned").is_some());
        assert!(fields.remove("slots_filled").is_some());
        let mut app = slot_app(stage);
        app.resume_pipeline(serde_json::from_value(json).unwrap());
        step(&mut app, "mina", "Test added.");
        step(&mut app, "tara", PASS);
        assert_eq!(statuses(&app), [Done]);
    }

    #[test]
    fn a_pipeline_records_its_slots_and_the_role_each_agent_reviewed_as() {
        let stage =
            "role = \"mina\"\nreviewers = [{ role = \"security\" }, \"ren\", { role = \"/Dev\" }]";
        let mut app = slot_app(stage);
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        // Reviews that were out start again under new tags, still for their slots.
        let mut again = restarted_with(&mut app, slot_app(stage));
        let mut events = app.take_pipeline_events();
        let Event::Started { stages, .. } = events.remove(0).event else {
            panic!("no start");
        };
        assert_eq!(stages[0].review_roles, ["security", "Dev"]);
        let roles = |events: Vec<Entry>| -> Vec<(String, Option<String>)> {
            let runs = events.into_iter().filter_map(|e| match e.event {
                Event::Run {
                    agent, review_role, ..
                } => Some((agent, review_role)),
                _ => None,
            });
            runs.collect()
        };
        let as_role = |who: &str, role: Option<&str>| (who.to_string(), role.map(String::from));
        let reviews = [
            as_role("ren", None),
            as_role("tara", Some("security")),
            as_role("kai", Some("Dev")),
        ];
        let first = roles(events);
        assert_eq!(first[0], as_role("mina", None));
        assert_eq!(first[1..], reviews);
        assert_eq!(roles(again.take_pipeline_events()), reviews);
    }

    #[test]
    fn each_stage_fills_slots_of_its_own() {
        let two = "role = \"mina\"\nreviewers = [{ role = \"qa\" }]\n\
                   [[pipeline]]\nname = \"docs\"\nrole = \"mina\"\n\
                   reviewers = [{ role = \"security\" }]";
        let mut app = slot_app(two);
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        answer_all(&mut app, &["kai"], PASS);
        step(&mut app, "mina", "Docs written.");
        assert_eq!(asked(&mut app), ["tara"]);
        assert!(has_log(&app, "[Pipeline] docs review (security) → Tara"));
    }

    #[test]
    fn a_fix_by_an_agent_who_filled_a_slot_isnt_recorded_as_a_review() {
        // Kai reviewed the work, and after the edit is the stage's agent, so the fix is Kai's.
        let slots = |role: &str| {
            slot_app(&format!(
                "role = \"{role}\"\nreviewers = [{{ role = \"qa\" }}, {{ role = \"security\" }}]"
            ))
        };
        let mut app = slots("mina");
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        let reviews = runs_asked(&mut app);
        assert_eq!(reviews[0].0, "kai");
        finish(&mut app, "kai", &reviews[0].2, true, BLOCK);
        let mut app = restarted_with(&mut app, slots("kai"));
        app.take_pipeline_events();
        step(&mut app, "tara", BLOCK);
        let fixes: Vec<Event> = app
            .take_pipeline_events()
            .into_iter()
            .map(|e| e.event)
            .collect();
        let is_fix = |e: &&Event| {
            matches!(
                e,
                Event::Run {
                    run_kind: RunKind::Fix,
                    ..
                }
            )
        };
        let fix = fixes.iter().find(is_fix).expect("a fix");
        assert!(
            matches!(fix, Event::Run { agent, review_role: None, .. } if agent == "kai"),
            "{fix:?}"
        );
    }

    #[test]
    fn a_new_role_label_during_a_pipeline_doesnt_change_who_reviews() {
        let stage = "role = \"dev\"\nreviewers = [\"security\", { role = \"qa\" }]";
        let mut app = slot_app(stage);
        // One dev, so the stage can name the role.
        app.agents[1].configured_role = "ops".into();
        app.agents[1].role = "ops".into();
        for (agent, label) in [
            ("mina", "resting"),
            ("kai", "dev"),
            ("ren", "security"),
            ("tara", "resting"),
        ] {
            app.apply_event(event(&format!(r#"{{"agent":"{agent}","role":"{label}"}}"#)));
        }
        command(&mut app, "/pipeline add login");
        step(&mut app, "mina", "Login added.");
        // Kai, `/qa` as an extra role, comes before Ren in the team.
        assert_eq!(asked(&mut app), ["tara", "kai"]);
    }

    #[test]
    fn a_pipelines_start_records_only_the_fixed_reviewers() {
        let mut app = slot_app("role = \"mina\"\nreviewers = [{ role = \"dev\" }, \"REN\"]");
        command(&mut app, "/pipeline add login");
        let Event::Started { stages, .. } = app.take_pipeline_events().remove(0).event else {
            panic!("no start");
        };
        assert_eq!(stages[0].reviewers, ["ren"]);
    }

    #[test]
    fn max_parallel_caps_the_tickets_in_flight_whatever_the_pool() {
        let mut app = pool_app("");
        app.stages[1].max_parallel = Some(1);
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        assert_eq!(ready_all(&mut app), [1], "one at a time");
        let (one, _) = run_of(&runs_with_folders(&mut app), "dev");
        finish(&mut app, "dev", &one, true, "Did A.");
        // In review it is still in flight.
        let (r1, _) = run_of(&runs_with_folders(&mut app), "rev");
        assert!(worktrees_asked(&mut app).is_empty());
        finish(&mut app, "rev", &r1, true, "Fine.\nVerdict: pass");
        assert_eq!(ready_all(&mut app), [2]);
        let (_, at) = run_of(&runs_with_folders(&mut app), "dev");
        assert_eq!(at, PathBuf::from(wt_of(2)), "the first free agent takes it");
    }

    #[test]
    fn a_pool_picks_up_after_a_restart_with_each_ticket_on_its_own_agent() {
        let mut app = pool_app("");
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        let (one, _) = run_of(&runs, "dev");
        finish(&mut app, "dev", &one, true, "Did A.");
        let _ = runs_with_folders(&mut app); // #1's review
        let saved = app.take_chain_change().unwrap().unwrap();

        // Both tickets' runs go round again, each in its worktree, set up as it was; #3
        // waits, since two are in flight.
        let mut app = pool_app("");
        app.resume_pipeline(saved);
        let asked = worktrees_asked(&mut app);
        let mut tickets: Vec<u64> = asked.iter().map(|(_, r)| r.ticket).collect();
        tickets.sort_unstable();
        assert_eq!(tickets, [1, 2]);
        assert!(asked.iter().all(|(_, r)| r.setup_completed));
        app.run_actions.extend(
            asked.into_iter().map(|(tag, request)| {
                RunAction::Worktree(WorktreeAction::Prepare { tag, request })
            }),
        );
        ready_all(&mut app);
        let runs = runs_with_folders(&mut app);
        assert_eq!(runs.len(), 2);
        let (r1, at) = run_of(&runs, "rev");
        assert_eq!(at, PathBuf::from(wt_of(1)));
        let (two, at) = run_of(&runs, "kai");
        assert_eq!(at, PathBuf::from(wt_of(2)));
        // #1 passes and leaves the pool: Mina takes #3.
        finish(&mut app, "rev", &r1, true, "Fine.\nVerdict: pass");
        assert_eq!(ready_all(&mut app), [3]);
        let (_, at) = run_of(&runs_with_folders(&mut app), "dev");
        assert_eq!(at, PathBuf::from(wt_of(3)));
        let _ = two;
    }

    #[test]
    fn with_worktrees_a_stop_or_a_failed_setup_cancels_the_worktrees_still_queued() {
        let cancelled = |app: &mut App| -> Vec<String> {
            app.take_run_actions()
                .into_iter()
                .filter_map(|a| match a {
                    RunAction::CancelWorktree { tag } => Some(tag),
                    _ => None,
                })
                .collect()
        };
        let mut app = worktree_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "A"), ticket(12, "B")].into()));
        let asked = worktrees_asked(&mut app);
        assert_eq!(asked.len(), 2);
        command(&mut app, "/pipeline stop");
        let tags: Vec<String> = asked.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(cancelled(&mut app), tags);

        let mut app = worktree_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "A"), ticket(12, "B")].into()));
        let asked = worktrees_asked(&mut app);
        app.apply_worktree_answer(
            &asked[0].0,
            crate::worktrees::WorktreeAnswer::Ready(Err(crate::worktrees::Failure::Error(
                "setup 'make deps' failed".into(),
            ))),
        );
        assert!(app.chain.is_none());
        assert_eq!(
            cancelled(&mut app),
            [asked[1].0.clone()],
            "#12's isn't made"
        );
    }

    #[test]
    fn with_worktrees_a_failed_setup_fails_the_stage_and_says_why() {
        let mut app = worktree_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        let asked = worktrees_asked(&mut app);
        app.apply_worktree_answer(
            &asked[0].0,
            crate::worktrees::WorktreeAnswer::Ready(Err(crate::worktrees::Failure::Error(
                "setup 'make deps' failed (exit status: 2): make: *** No rule".into(),
            ))),
        );
        assert!(app.chain.is_none());
        assert!(runs_asked(&mut app).is_empty());
        assert!(has_log(
            &app,
            "[Pipeline] tdd failed: #9 Fix login: couldn't get its worktree ready: \
             setup 'make deps' failed (exit status: 2): make: *** No rule"
        ));
    }

    #[test]
    fn with_worktrees_a_ship_stage_skips_preparing_the_agents_folder_and_ships_from_the_worktree() {
        use crate::worktrees::Base;
        let mut app = worktree_app();
        app.stages[1].ship = true;
        app.stages[1].reviewers.clear();
        app.stages[1].gate = false;
        if let Some(wt) = &mut app.worktrees {
            wt.teardown = Some("docker compose down".into());
        }
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(9, "Fix login"), ticket(12, "Add a parser")].into()),
        );
        let asked = worktrees_asked(&mut app);
        assert!(
            git_asked(&mut app).is_empty(),
            "the agent's folder isn't prepared"
        );
        assert_eq!(asked.len(), 1, "one ticket at a time");
        assert_eq!(asked[0].1.base, Base::Default { or_head: false });
        app.apply_worktree_answer(&asked[0].0, worktree_ready("/work/.worktrees/issue-9"));
        let work = runs_with_folders(&mut app);
        finish(&mut app, "dev", &work[0].1, true, "Fixed.");
        let ship = match git_asked(&mut app).as_slice() {
            [
                RunAction::Ticket(TicketAction::Ship {
                    tag,
                    request,
                    folder,
                    ..
                }),
            ] => {
                assert_eq!(request.base_branch, "main", "from the worktree's answer");
                assert_eq!(
                    folder.as_deref(),
                    Some(std::path::Path::new("/work/.worktrees/issue-9"))
                );
                tag.clone()
            }
            other => panic!("expected one ShipTicket, got {other:?}"),
        };
        app.apply_ship_answer(
            &ship,
            crate::ship::ShipAnswer::Shipped(Ok(crate::ship::Shipped {
                branch: "hakoniwa/issue-9".into(),
                url: "https://github.com/o/r/pull/1".into(),
                warning: None,
            })),
        );
        let actions = app.take_run_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            RunAction::Worktree(WorktreeAction::Remove { removal, .. })
                if removal.path == std::path::Path::new("/work/.worktrees/issue-9")
                    && removal.teardown.as_deref() == Some("docker compose down")
                    && env_of(&removal.env, "HAKONIWA_TICKET") == Some("9")
        )));
        let next: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                RunAction::Worktree(WorktreeAction::Prepare { request, .. }) => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].ticket, 12);
        assert_eq!(
            next[0].base,
            Base::Branch("hakoniwa/issue-9".into()),
            "stacked"
        );
        assert_eq!(
            env_of(&next[0].env, "HAKONIWA_SLOT"),
            Some("1"),
            "#9's slot is held until its worktree, and what ran in it, is gone"
        );
        app.apply_worktree_answer(
            "removed",
            crate::worktrees::WorktreeAnswer::Removed(Ok("/work/.worktrees/issue-9".into())),
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        let slots: Vec<_> = saved.tickets.unwrap().iter().map(|t| t.slot).collect();
        assert_eq!(slots, [None, Some(1)], "then it is free again");
    }

    #[test]
    fn a_per_ticket_stage_runs_once_per_ready_ticket_then_reviews_and_gates_once() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        assert!(runs_asked(&mut app).is_empty(), "no run before the list");
        assert!(
            app.last_log()
                .contains("tdd: listing ready-for-agent tickets")
        );
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("listing tickets"),
            "{}",
            app.last_log()
        );

        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(12, "Add a parser"), ticket(9, "Fix login")].into()),
        );
        let runs = runs_asked(&mut app);
        // Oldest first, each on its own ticket, with what the spec stage handed on.
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|r| r.0 == "dev"));
        assert_eq!(
            runs[0].1,
            "/tdd #9 Fix login\n\nThe previous stage (spec) handed on:\nFiled #12 and #9."
        );
        assert!(runs[1].1.starts_with("/tdd #12 Add a parser\n\n"));
        let log: Vec<&str> = app.logs.iter().map(|l| l.text.as_str()).collect();
        assert!(
            log.contains(&"[Pipeline] tdd: 2 ready-for-agent tickets"),
            "{log:?}"
        );
        assert!(log.contains(&"[Pipeline] #9 Fix login → Mina"), "{log:?}");

        // Each ticket is reviewed as soon as it is done.
        finish(&mut app, "dev", &runs[0].2, true, "Login fixed.");
        let review = runs_asked(&mut app);
        assert_eq!(review.len(), 1);
        assert_eq!(review[0].0, "sec");
        assert!(
            review[0].1.starts_with(
                "Review the result of the tdd stage, for: #9 Fix login (part of: build the parser)"
            ),
            "{}",
            review[0].1
        );
        assert!(review[0].1.contains("`Verdict: block`"));
        assert!(review[0].1.ends_with("Result:\nLogin fixed."));
        assert_eq!(statuses(&app), [Done, Active, Pending]);
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("(0/2 tickets done)"),
            "in review isn't done: {}",
            app.last_log()
        );
        finish(&mut app, "sec", &review[0].2, true, PASS);
        assert!(
            app.logs
                .iter()
                .any(|l| l.text == "[Pipeline] #9 Fix login: review passed")
        );
        assert!(
            runs_asked(&mut app).is_empty(),
            "the stage waits for every ticket"
        );
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("(1/2 tickets done)"),
            "{}",
            app.last_log()
        );

        finish(&mut app, "dev", &runs[1].2, true, "Parser added.");
        let review = runs_asked(&mut app);
        assert!(review[0].1.contains("for: #12 Add a parser"));
        finish(&mut app, "sec", &review[0].2, true, PASS);
        // Every ticket passed: one gate for the stage.
        assert_eq!(app.approval_count(), 1);
        app.approve(true);
        let test = runs_asked(&mut app);
        assert_eq!(test[0].0, "qa");
        assert!(
            test[0]
                .1
                .contains("The previous stage (tdd) handed on:\n## #9 Fix login\nLogin fixed.\n\nReview by Kai:\nFine."),
            "{}",
            test[0].1
        );
    }

    #[test]
    fn a_per_ticket_stage_with_no_ready_tickets_is_done() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(TicketList::default()));
        assert!(
            app.logs
                .iter()
                .any(|l| l.text == "[Pipeline] tdd: no ready-for-agent tickets")
        );
        // Nothing to review: on to the stage's gate.
        assert!(runs_asked(&mut app).is_empty());
        assert_eq!(app.approval_count(), 1);
        app.approve(true);
        let test = runs_asked(&mut app);
        assert!(test[0].1.contains("handed on:\nno ready-for-agent tickets"));
    }

    /// The prompts of the runs `/pipeline <input>` starts on `tickets`.
    fn prompts_for(input: &str, tickets: Vec<Ticket>) -> Vec<String> {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, input);
        app.apply_ticket_list(&list, Ok(tickets.into()));
        let runs = runs_asked(&mut app).into_iter();
        runs.map(|(_, prompt, _)| prompt.lines().next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_pipeline_that_names_an_issue_works_it_and_its_tickets_only() {
        let backlog = || {
            vec![
                child(145, "Keep reviews", 143),
                child(152, "Count tokens", 67),
                child(153, "Name unpriced usage", 67),
            ]
        };
        // Older tickets of another issue are ready too: they aren't what was asked for.
        assert_eq!(
            prompts_for("start issue 67", backlog()),
            ["/tdd #152 Count tokens", "/tdd #153 Name unpriced usage"]
        );
        assert_eq!(
            prompts_for("do #153", backlog()),
            ["/tdd #153 Name unpriced usage"]
        );
        assert_eq!(prompts_for("work the backlog", backlog()).len(), 3);
    }

    /// A ticket list with these ready tickets, and these named issues skipped for these reasons.
    fn listed(tickets: Vec<Ticket>, skips: &[(u64, &str)]) -> TicketList {
        let skip = |&(number, reason): &(u64, &str)| Skip {
            number,
            reason: reason.into(),
        };
        TicketList {
            tickets,
            skips: skips.iter().map(skip).collect(),
            ..TicketList::default()
        }
    }

    #[test]
    fn the_list_asks_about_the_issues_the_input_names() {
        for (input, named) in [("#9 and #12", &[9, 12][..]), ("build the parser", &[])] {
            let mut app = ticket_app();
            command(&mut app, &format!("/pipeline {input}"));
            let spec = runs_asked(&mut app);
            finish(&mut app, "dev", &spec[0].2, true, "Filed #12 and #9.");
            let asked: Vec<BTreeSet<u64>> = app
                .take_run_actions()
                .into_iter()
                .filter_map(|a| match a {
                    RunAction::Ticket(TicketAction::List { named, .. }) => Some(named),
                    _ => None,
                })
                .collect();
            assert_eq!(asked, [named.iter().copied().collect()], "{input}");
        }
    }

    #[test]
    fn a_named_issue_with_no_ready_ticket_asks_you_why_and_starts_nothing_else() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "start issues 67 and 70");
        let skips = [
            (67, "#67 has or had sub-issues (4 total)"),
            (70, "#70 is labelled wontfix"),
        ];
        let tickets = vec![ticket(145, "Keep reviews")];
        app.apply_ticket_list(&list, Ok(listed(tickets, &skips)));
        assert!(runs_asked(&mut app).is_empty());
        assert_eq!(statuses(&app), [Done, Active, Pending]);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd found nothing to work for #67, #70: #67 has or had sub-issues \
             (4 total); #70 is labelled wontfix. Try again?"
        );
        // Labelled since: your Y finds it.
        app.approve(true);
        let again = list_asked(&mut app).expect("listed again");
        app.apply_ticket_list(
            &again,
            Ok(vec![ticket(67, "Price Codex"), ticket(70, "K")].into()),
        );
        let runs = runs_asked(&mut app);
        assert_eq!(runs.len(), 2);
        assert!(
            runs[0].1.starts_with("/tdd #67 Price Codex"),
            "{}",
            runs[0].1
        );
    }

    #[test]
    fn a_named_issue_that_is_refused_is_logged_with_its_reason_while_the_others_are_worked() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#9 and #12");
        let tickets = vec![ticket(9, "Fix login"), ticket(3, "A")];
        let skips = [(12, "#12 is blocked by 1 open issue")];
        app.apply_ticket_list(&list, Ok(listed(tickets, &skips)));
        assert_eq!(runs_asked(&mut app).len(), 1);
        for line in [
            "[Pipeline] [warn] tdd: #12 is blocked by 1 open issue",
            "[Pipeline] tdd: 1 ready-for-agent ticket for #9, #12",
        ] {
            assert!(
                app.logs.iter().any(|l| l.text == line),
                "{line}: {:?}",
                app.logs
            );
        }
    }

    /// `ticket_app` on `input` with the list a stand-in `gh` gives it: `ready` is what `gh
    /// issue list` answers for the `ready-for-agent` issues.
    fn listed_by_gh(test: &str, input: &str, ready: &str) -> App {
        let dir = std::env::temp_dir().join(format!("hakoniwa-app-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gh = crate::tickets::tests::fake_gh(&dir, &format!("printf '%s' '{ready}'"));
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, input);
        let named = crate::issues::named_issues(input);
        let tickets = crate::tickets::list_tickets(&gh, &dir, &named);
        std::fs::remove_dir_all(&dir).unwrap();
        app.apply_ticket_list(&list, tickets);
        app
    }

    /// #216, labelled `ready-for-agent` and blocked by the open #193, as `gh` lists it.
    const BLOCKED_216: &str = r#"[{"number":216,"title":"Show times","url":"https://github.com/o/r/issues/216","blockedBy":{"nodes":[{"number":193,"state":"OPEN","url":"https://github.com/o/r/issues/193"}],"totalCount":1}}]"#;

    #[test]
    fn a_named_labelled_ticket_with_an_open_blocker_isnt_started() {
        let mut app = listed_by_gh("named-blocked", "#216", BLOCKED_216);
        assert!(runs_asked(&mut app).is_empty());
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd found nothing to work for #216: #216 is blocked by 1 open issue. \
             Try again?"
        );
    }

    #[test]
    fn a_backlog_works_its_unblocked_tickets_and_says_what_blocks_the_others() {
        let free = r#"{"number":220,"title":"Fix login","url":"https://github.com/o/r/issues/220","blockedBy":{"nodes":[{"number":7,"state":"CLOSED","url":"https://github.com/o/r/issues/7"}],"totalCount":1}},"#;
        let both = BLOCKED_216.replacen('[', &format!("[{free}"), 1);
        let mut app = listed_by_gh("backlog-blocked", "the backlog", &both);
        assert_eq!(prompts_asked(&mut app), ["/tdd #220 Fix login"]);
        for line in [
            "[Pipeline] [warn] tdd: #216 is blocked by 1 open issue",
            "[Pipeline] tdd: 1 ready-for-agent ticket",
        ] {
            assert!(has_log(&app, line), "{line}: {:?}", app.logs);
        }
    }

    #[test]
    fn a_backlog_whose_every_ticket_is_blocked_is_done_and_says_why() {
        let mut app = listed_by_gh("all-blocked", "the backlog", BLOCKED_216);
        assert!(runs_asked(&mut app).is_empty());
        let none = "no ready-for-agent tickets to start: #216 is blocked by 1 open issue";
        assert!(has_log(&app, &format!("[Pipeline] tdd: {none}")));
        app.approve(true);
        let test = runs_asked(&mut app);
        assert!(test[0].1.contains(none), "{}", test[0].1);
    }

    /// `t`, blocked by the open issues `by`.
    fn blocked(t: Ticket, by: &[u64]) -> Ticket {
        Ticket {
            open_blockers: Some(crate::pipeline::OpenBlockers {
                here: by.to_vec(),
                elsewhere: 0,
            }),
            ..t
        }
    }

    #[test]
    fn a_blocker_in_the_same_run_lets_a_ticket_start_only_where_tickets_stack() {
        let worktrees = || Some(crate::config::WorktreesConfig::default());
        // (ship, worktrees, max_parallel, whether #12 is worked after #9)
        let cases = [
            (false, None, None, true),
            (true, None, None, true),
            (true, worktrees(), None, true),
            (false, worktrees(), None, false),
            (false, worktrees(), Some(2), false),
            (true, worktrees(), Some(2), false),
        ];
        for (ship, worktrees, max_parallel, worked) in cases {
            let case = format!("ship {ship}, {worktrees:?}, {max_parallel:?}");
            let mut app = ticket_app();
            app.worktrees = worktrees;
            app.stages[1].ship = ship;
            app.stages[1].max_parallel = max_parallel;
            let list = up_to_tickets(&mut app);
            let tickets = vec![blocked(ticket(12, "B"), &[9]), ticket(9, "A")];
            app.apply_ticket_list(&list, Ok(tickets.into()));
            let started = app.chain.as_ref().unwrap().tickets.as_ref().unwrap();
            let numbers: Vec<u64> = started.iter().map(|t| t.ticket.number).collect();
            assert_eq!(
                numbers,
                if worked { vec![9, 12] } else { vec![9] },
                "{case}"
            );
            let why = "[Pipeline] [warn] tdd: #12 is blocked by 1 open issue";
            assert_eq!(has_log(&app, why), !worked, "{case}");
        }
    }

    #[test]
    fn leaving_out_an_unlabelled_blocker_leaves_out_what_it_blocks() {
        let asked = |others: Vec<Ticket>| {
            let mut app = ticket_app();
            let list = up_to_tickets_of(&mut app, "#5, #12 and #14");
            let mut tickets = vec![unlabelled(5, "A"), blocked(ticket(12, "B"), &[5])];
            tickets.extend(others);
            app.apply_ticket_list(&list, Ok(tickets.into()));
            app
        };
        let why = "#12 is blocked by 1 open issue";

        let mut app = asked(vec![ticket(14, "C")]);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd: #5 A isn't labelled ready-for-agent. Work it anyway? N works only #14."
        );
        app.approve(false);
        assert_eq!(prompts_asked(&mut app), ["/tdd #14 C"]);
        assert!(has_log(&app, &format!("[Pipeline] [warn] tdd: {why}")));

        let mut app = asked(vec![]);
        app.approve(true);
        assert_eq!(prompts_asked(&mut app), ["/tdd #5 A", "/tdd #12 B"]);

        let mut app = asked(vec![]);
        app.approve(false);
        assert!(runs_asked(&mut app).is_empty());
        assert!(app.chain.is_none(), "the stage failed");
        assert!(
            app.logs.iter().any(|l| l.text.contains(why)),
            "{:?}",
            app.logs
        );
    }

    #[test]
    fn a_blocked_ticket_is_logged_even_when_a_ticket_filed_under_it_is_worked() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#10");
        let tickets = vec![blocked(ticket(10, "A"), &[3]), child(11, "B", 10)];
        app.apply_ticket_list(&list, Ok(tickets.into()));
        assert_eq!(prompts_asked(&mut app), ["/tdd #11 B"]);
        assert!(has_log(
            &app,
            "[Pipeline] [warn] tdd: #10 is blocked by 1 open issue"
        ));
    }

    #[test]
    fn a_ticket_whose_blockers_arent_known_is_worked_with_a_warning() {
        let old = r#"[{"number":9,"title":"Fix login"}]"#;
        let mut app = listed_by_gh("unknown-blockers", "the backlog", old);
        assert_eq!(prompts_asked(&mut app), ["/tdd #9 Fix login"]);
        assert!(has_log(
            &app,
            "[Pipeline] [warn] tdd: couldn't tell whether #9 is blocked; working it anyway"
        ));
    }

    /// A ticket its input named, picked up without the `ready-for-agent` label.
    fn unlabelled(number: u64, title: &str) -> Ticket {
        Ticket {
            unlabelled: true,
            ..ticket(number, title)
        }
    }

    #[test]
    fn a_named_unlabelled_issue_is_asked_about_before_anything_starts() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        assert!(app.take_run_actions().is_empty(), "nothing starts");
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd: #42 Fix the login isn't labelled ready-for-agent. Work it anyway?"
        );
        let chain = app.chain.as_ref().unwrap();
        assert_eq!(chain.phase, Phase::Unlabelled);
        assert_eq!(
            chain.tickets, None,
            "waiting tickets aren't the stage's tickets"
        );
    }

    /// `ticket_app` up to the question about #42 and #45, named with the ready #67.
    fn asked_about_two_of_three() -> App {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#42, #45 and #67");
        let tickets = vec![
            ticket(67, "Price Codex"),
            unlabelled(45, "Fix login"),
            unlabelled(42, "Fix the login"),
        ];
        app.apply_ticket_list(&list, Ok(tickets.into()));
        app
    }

    /// The first line of each prompt of the runs the app asked for.
    fn prompts_asked(app: &mut App) -> Vec<String> {
        let runs = runs_asked(app).into_iter();
        runs.map(|(_, prompt, _)| prompt.lines().next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn beside_a_ready_ticket_y_works_every_ticket_and_n_only_the_ready_one() {
        let mut app = asked_about_two_of_three();
        assert!(app.take_run_actions().is_empty(), "nothing starts");
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd: #42 Fix the login, #45 Fix login aren't labelled ready-for-agent. \
             Work them anyway? N works only #67."
        );
        app.approve(true);
        assert_eq!(
            prompts_asked(&mut app),
            [
                "/tdd #42 Fix the login",
                "/tdd #45 Fix login",
                "/tdd #67 Price Codex"
            ]
        );
        assert!(has_log(
            &app,
            "[Pipeline] tdd: 3 tickets for #42, #45, #67 (2 not labelled ready-for-agent)"
        ));
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Main);

        let mut app = asked_about_two_of_three();
        app.approve(false);
        assert_eq!(prompts_asked(&mut app), ["/tdd #67 Price Codex"]);
        for line in [
            "[Pipeline] tdd: left out #42 Fix the login, not labelled ready-for-agent",
            "[Pipeline] tdd: left out #45 Fix login, not labelled ready-for-agent",
            "[Pipeline] tdd: 1 ready-for-agent ticket for #42, #45, #67",
        ] {
            assert!(has_log(&app, line), "{line}");
        }
    }

    #[test]
    fn always_allow_works_an_unlabelled_issue_once_and_saves_no_rule() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        assert!(!app.can_always_allow(app.current_approval().unwrap()));
        app.approve_always();
        assert_eq!(prompts_asked(&mut app), ["/tdd #42 Fix the login"]);
        assert!(app.allow_rules.is_empty());

        // So the next unlabelled issue is asked about again.
        command(&mut app, "/pipeline stop");
        let list = up_to_tickets_of(&mut app, "#43");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(43, "Add a parser")].into()));
        assert!(app.take_run_actions().is_empty());
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Unlabelled);
    }

    #[test]
    fn neither_auto_mode_nor_an_always_allow_rule_answers_the_question() {
        let cfg = format!("[studio]\npermission_mode = \"auto\"\n{TICKET_APP}");
        let mut app = App::from_config(&StudioConfig::parse_toml(&cfg).unwrap());
        for agent in ["dev", "*"] {
            app.allow_rules.push(AllowRule {
                agent: agent.into(),
                pattern: AllowPattern::WorkspaceEdits,
            });
        }
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        app.on_tick_at(Instant::now() + Duration::from_secs(24 * 3600));
        assert!(app.take_run_actions().is_empty(), "nothing starts");
        assert_eq!(app.approval_count(), 1, "the question stays open");
        assert_eq!(
            app.current_approval().unwrap().expires,
            None,
            "no time limit"
        );
    }

    #[test]
    fn a_restart_asks_the_same_question_again_and_starts_nothing() {
        for (yes, works) in [
            (
                true,
                &[
                    "/tdd #42 Fix the login",
                    "/tdd #45 Fix login",
                    "/tdd #67 Price Codex",
                ][..],
            ),
            (false, &["/tdd #67 Price Codex"]),
        ] {
            let mut app = asked_about_two_of_three();
            let question = app.current_approval().unwrap().summary.clone();
            let saved = app.take_chain_change().unwrap().unwrap();
            assert_eq!(saved.phase, Phase::Unlabelled);
            let mut app = ticket_app();
            app.resume_pipeline(saved);
            assert!(app.take_run_actions().is_empty(), "nothing starts");
            assert_eq!(app.approval_count(), 1);
            assert_eq!(app.current_approval().unwrap().summary, question);
            app.approve(yes);
            assert_eq!(prompts_asked(&mut app), works);
        }
    }

    #[test]
    fn the_status_says_it_asks_and_stop_withdraws_the_question() {
        let mut app = asked_about_two_of_three();
        command(&mut app, "/pipeline");
        assert!(has_log(
            &app,
            "[Pipeline] tdd (2/3) is asking about unlabelled tickets: #42, #45 and #67"
        ));
        let req = app.current_approval().unwrap();
        assert!(app.reviews_to_decide(req).is_empty(), "no review digest");
        command(&mut app, "/pipeline stop");
        assert_eq!(app.approval_count(), 0, "withdrawn");
        assert!(app.chain.is_none(), "the chain ends");
        assert!(app.take_run_actions().is_empty());
    }

    /// What you can do while the chain asks about unlabelled tickets.
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Yes,
        No,
        Always,
        Restart,
        Status,
        Stop,
    }

    /// `app` after `answer`; a restart picks the chain up from what it last saved.
    fn answered(mut app: App, answer: Answer) -> App {
        match answer {
            Answer::Yes => drop(app.approve(true)),
            Answer::No => drop(app.approve(false)),
            Answer::Always => drop(app.approve_always()),
            Answer::Restart => {
                let saved = app.chain.clone();
                app = ticket_app();
                if let Some(saved) = saved {
                    app.resume_pipeline(saved);
                }
            }
            Answer::Status => command(&mut app, "/pipeline"),
            Answer::Stop => command(&mut app, "/pipeline stop"),
        }
        app
    }

    /// Every sequence of `len` answers.
    fn sequences(len: u32) -> impl Iterator<Item = Vec<Answer>> {
        use Answer::*;
        const ALL: [Answer; 6] = [Yes, No, Always, Restart, Status, Stop];
        (0..6usize.pow(len)).map(move |mut i| {
            (0..len)
                .map(|_| {
                    let a = ALL[i % 6];
                    i /= 6;
                    a
                })
                .collect()
        })
    }

    #[test]
    fn nothing_is_run_or_shipped_while_the_chain_asks_about_unlabelled_tickets() {
        let starts: [fn() -> App; 2] = [asked_about_two_of_three, || {
            let mut app = ticket_app();
            let list = up_to_tickets_of(&mut app, "#45");
            app.apply_ticket_list(&list, Ok(vec![unlabelled(45, "Fix login")].into()));
            app
        }];
        for start in starts {
            for answers in (1..=4).flat_map(sequences) {
                let mut app = start();
                for &answer in &answers {
                    app = answered(app, answer);
                    let asked = app.take_run_actions();
                    let Some(chain) = app.chain.as_ref() else {
                        break;
                    };
                    if chain.phase == Phase::Unlabelled {
                        assert!(asked.is_empty(), "{answers:?}: {asked:?}");
                        assert_eq!(chain.tickets, None, "{answers:?}");
                        assert_eq!(app.approval_count(), 1, "{answers:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_unlabelled_phase_moves_as_its_table_says() {
        let phase = |app: &App| app.chain.as_ref().map(|c| c.phase);
        fn listed(tickets: Vec<Ticket>) -> App {
            let mut app = ticket_app();
            let list = up_to_tickets_of(&mut app, "#42 and #67");
            app.apply_ticket_list(&list, Ok(tickets.into()));
            app
        }
        // From #166's table; `None`: the chain ended.
        let from_listing = [
            (
                vec![unlabelled(42, "A"), ticket(67, "B")],
                Some(Phase::Unlabelled),
            ),
            (vec![ticket(42, "A"), ticket(67, "B")], Some(Phase::Main)),
            (vec![], Some(Phase::Unlisted)),
        ];
        for (tickets, to) in from_listing {
            assert_eq!(phase(&listed(tickets.clone())), to, "{tickets:?}");
        }
        let only_unlabelled: fn() -> App = || listed(vec![unlabelled(42, "A")]);
        // Where it starts, your answer, and the phase it goes to.
        type Move = (fn() -> App, Answer, Option<Phase>);
        let from_question: [Move; 6] = [
            (asked_about_two_of_three, Answer::Yes, Some(Phase::Main)),
            (asked_about_two_of_three, Answer::Always, Some(Phase::Main)),
            (asked_about_two_of_three, Answer::No, Some(Phase::Main)),
            (only_unlabelled, Answer::No, None),
            (asked_about_two_of_three, Answer::Stop, None),
            (
                asked_about_two_of_three,
                Answer::Restart,
                Some(Phase::Unlabelled),
            ),
        ];
        for (start, answer, to) in from_question {
            assert_eq!(phase(&answered(start(), answer)), to, "{answer:?}");
        }
    }

    #[test]
    fn a_named_parent_of_a_named_unlabelled_child_is_not_warned_of() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#10 and #11");
        let child = Ticket {
            parents: vec![10],
            ..unlabelled(11, "Fix login")
        };
        let skips = [(10, "#10 has open sub-issues, none labelled ready-for-agent")];
        app.apply_ticket_list(&list, Ok(listed(vec![child], &skips)));
        assert!(
            !app.logs.iter().any(|l| l.text.contains("[warn]")),
            "{:?}",
            app.logs
        );
        assert_eq!(app.chain.as_ref().unwrap().phase, Phase::Unlabelled);
    }

    #[test]
    fn a_shipped_ticket_loses_its_label_only_if_it_was_labelled() {
        let mut app = ship_app();
        let list = up_to_tickets_of(&mut app, "#9 and #12");
        let tickets = vec![ticket(9, "Fix login"), unlabelled(12, "Add a parser")];
        app.apply_ticket_list(&list, Ok(tickets.into()));
        app.approve(true);
        let tag = prepare_tag(&mut app);
        app.apply_ship_answer(
            &tag,
            crate::ship::ShipAnswer::Prepared(Ok(prepared_on("main"))),
        );
        let mut removes = Vec::new();
        for (n, pr) in [(9, 1), (12, 2)] {
            step(&mut app, "dev", "Done.");
            step(&mut app, "sec", PASS);
            let (tag, req) = ship_asked(&mut app);
            removes.push(req.afterwards);
            app.apply_ship_answer(&tag, shipped(n, pr));
        }
        assert_eq!(
            removes,
            [Afterwards::RemoveLabel(9), Afterwards::KeepLabels]
        );
    }

    #[test]
    fn with_only_unlabelled_tickets_n_fails_the_stage_and_y_works_them() {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#45");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(45, "Fix login")].into()));
        app.approve(false);
        assert!(app.take_run_actions().is_empty());
        assert_eq!(statuses(&app), [Done, Failed, Pending]);
        assert!(app.chain.is_none(), "the chain ends");
        assert!(has_log(
            &app,
            "[Pipeline] tdd failed: not labelled ready-for-agent: #45 Fix login"
        ));

        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        app.approve(true);
        assert_eq!(prompts_asked(&mut app), ["/tdd #42 Fix the login"]);
        assert!(has_log(
            &app,
            "[Pipeline] tdd: 1 ticket for #42 (not labelled ready-for-agent)"
        ));
    }

    #[test]
    fn a_failed_ticket_fails_the_stage_and_names_the_ticket() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(3, "Parse dates"), ticket(4, "Docs")].into()),
        );
        let runs = runs_asked(&mut app);
        finish(&mut app, "dev", &runs[0].2, false, "tests still fail\nmore");
        assert_eq!(statuses(&app), [Done, Failed, Pending]);
        assert!(app.chain.is_none());
        assert!(
            app.logs.iter().any(|l| l.text
                == "[Pipeline] tdd failed: #3 Parse dates: Mina's run failed: tests still fail"),
            "{:?}",
            app.logs
        );
        // The other ticket's run is cancelled, and only it: by its tag.
        assert_eq!(
            app.take_run_actions(),
            [RunAction::Agent(AgentAction::CancelRun {
                tag: runs[1].2.clone()
            })]
        );
    }

    /// `ticket_app` at its `tdd` stage, whose ticket list failed `failures` times, with a Y
    /// after each. Returns the tag of the list it waits for.
    fn listing_again(app: &mut App, failures: usize) -> String {
        let mut list = up_to_tickets(app);
        for _ in 0..failures {
            app.apply_ticket_list(&list, Err("API rate limit exceeded".into()));
            app.approve(true);
            list = list_asked(app).expect("your Y lists the tickets again");
        }
        list
    }

    #[test]
    fn a_ticket_list_that_fails_waits_for_you_at_its_stage() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list("pipeline:1:99", Ok(vec![ticket(1, "Stale")].into()));
        assert!(runs_asked(&mut app).is_empty(), "not the list it asked for");
        app.apply_ticket_list(&list, Err("gh: not logged in\nrun gh auth login".into()));
        assert_eq!(statuses(&app), [Done, Active, Pending]);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd couldn't list tickets: gh: not logged in. Try again?"
        );
        assert_eq!(list_asked(&mut app), None, "not before you answer");
        command(&mut app, "/pipeline");
        assert!(
            app.last_log()
                .contains("is waiting for you on its ticket list"),
            "{}",
            app.last_log()
        );
        // A late answer to the list that failed changes nothing.
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "Late")].into()));
        assert!(runs_asked(&mut app).is_empty());
        assert_eq!(app.approval_count(), 1);
    }

    #[test]
    fn however_often_the_list_fails_your_y_ends_up_at_the_same_runs() {
        let runs_after = |failures| {
            let mut app = ticket_app();
            let list = listing_again(&mut app, failures);
            assert_eq!(statuses(&app), [Done, Active, Pending]);
            assert_eq!(app.approval_count(), 0);
            app.apply_ticket_list(&list, Ok(vec![ticket(9, "B"), ticket(3, "A")].into()));
            let runs = runs_asked(&mut app);
            // Their tags differ: each list takes one too.
            runs.into_iter()
                .map(|(agent, prompt, _)| (agent, prompt))
                .collect::<Vec<_>>()
        };
        let straight = runs_after(0);
        assert_eq!(straight.len(), 2);
        for failures in 1..5 {
            assert_eq!(runs_after(failures), straight, "after {failures} failures");
        }
    }

    #[test]
    fn your_n_on_a_ticket_list_that_failed_fails_the_stage() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Err("gh: not logged in".into()));
        app.approve(false);
        assert_eq!(statuses(&app), [Done, Failed, Pending]);
        assert!(
            app.last_log()
                .contains("tdd failed: couldn't list tickets: gh: not logged in"),
            "{}",
            app.last_log()
        );
        assert!(app.chain.is_none());
        assert_eq!(list_asked(&mut app), None);

        // `/pipeline stop` takes the question back.
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Err("gh: not logged in".into()));
        command(&mut app, "/pipeline stop");
        assert!(app.chain.is_none());
        assert_eq!(app.approval_count(), 0);
    }

    #[test]
    fn a_restart_asks_again_about_a_ticket_list_that_failed() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Err("gh: not logged in".into()));
        let question = app.current_approval().unwrap().summary.clone();
        let saved = app.take_chain_change().unwrap().unwrap();
        let saved = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();

        let mut app = ticket_app();
        app.resume_pipeline(saved);
        assert_eq!(app.current_approval().unwrap().summary, question);
        assert_eq!(list_asked(&mut app), None, "not before you answer");
        app.approve(true);
        let again = list_asked(&mut app).expect("listed again");
        app.apply_ticket_list(&again, Ok(vec![ticket(5, "E")].into()));
        assert_eq!(runs_asked(&mut app).len(), 1);
    }

    #[test]
    fn stopping_mid_stage_cancels_the_tickets_runs() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        let runs = runs_asked(&mut app);
        command(&mut app, "/pipeline stop");
        assert_eq!(
            app.take_run_actions(),
            [
                RunAction::Agent(AgentAction::CancelRun {
                    tag: runs[0].2.clone()
                }),
                RunAction::Agent(AgentAction::CancelRun {
                    tag: runs[1].2.clone()
                })
            ]
        );
        finish(&mut app, "dev", &runs[0].2, true, "Late.");
        assert!(app.chain.is_none());
    }

    #[test]
    fn a_restart_reruns_only_the_tickets_still_out() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(1, "A"), ticket(2, "B"), ticket(3, "C")].into()),
        );
        let runs = runs_asked(&mut app);
        finish(&mut app, "dev", &runs[0].2, true, "A done.");
        finish(&mut app, "dev", &runs[2].2, true, "C done.");
        let saved = app.take_chain_change().unwrap().unwrap();

        let mut app = ticket_app();
        app.resume_pipeline(saved);
        assert_eq!(list_asked(&mut app), None, "the saved list is used");
        // #2's work and the reviews of #1 and #3 were out: they run again.
        let rerun = runs_asked(&mut app);
        assert_eq!(rerun.len(), 3);
        assert_eq!(rerun[0].1, runs[1].1, "#2 B's own run");
        assert!(rerun[1].1.contains("for: #1 A") && rerun[1].0 == "sec");
        assert!(rerun[2].1.contains("for: #3 C") && rerun[2].0 == "sec");
        finish(&mut app, "sec", &rerun[1].2, true, PASS);
        finish(&mut app, "sec", &rerun[2].2, true, PASS);
        finish(&mut app, "dev", &rerun[0].2, true, "B done.");
        let review = runs_asked(&mut app);
        assert!(review[0].1.contains("for: #2 B"));
        finish(&mut app, "sec", &review[0].2, true, PASS);
        assert_eq!(app.approval_count(), 1, "all three reviewed");

        // Saved while the list was being made: it is asked for again.
        let mut app = ticket_app();
        up_to_tickets(&mut app);
        let saved = app.take_chain_change().unwrap().unwrap();
        assert!(saved.listing.is_some());
        let mut app = ticket_app();
        app.resume_pipeline(saved);
        let again = list_asked(&mut app).expect("listed again");
        app.apply_ticket_list(&again, Ok(vec![ticket(5, "E")].into()));
        assert_eq!(runs_asked(&mut app).len(), 1);
    }

    /// A chain whose `build` stage Mina does, reviewed by `reviewers`, then Ren tests it.
    fn loop_app(reviewers: &str, extra: &str) -> App {
        let cfg = StudioConfig::parse_toml(&format!(
            r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "gemini"

[[agents]]
id = "qa"
name = "Ren"
role = "qa"
harness = "antigravity"

[[pipeline]]
name = "build"
role = "dev"
reviewers = {reviewers}
{extra}

[[pipeline]]
name = "test"
role = "qa"
"#
        ))
        .unwrap();
        App::from_config(&cfg)
    }

    /// Finishes the one run the app asked for last, by `agent`, with `text`.
    fn step(app: &mut App, agent: &str, text: &str) {
        let runs = runs_asked(app);
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].0, agent);
        finish(app, agent, &runs[0].2, true, text);
    }

    fn has_log(app: &App, text: &str) -> bool {
        app.logs.iter().any(|l| l.text == text)
    }

    /// The runs the app asked for, with the folder each was given.
    fn runs_with_folders(app: &mut App) -> Vec<(String, String, Option<PathBuf>)> {
        app.take_run_actions()
            .into_iter()
            .filter_map(|a| match a {
                RunAction::Agent(AgentAction::Run {
                    agent, tag, folder, ..
                }) => Some((agent, tag?, folder)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reviews_and_fixes_run_in_the_folder_the_work_was_done_in() {
        let cfg = StudioConfig::parse_toml(
            r#"
[[agents]]
id = "dev"
name = "Mina"
role = "dev"
harness = "claude"
worktree = ".worktrees/mina"

[[agents]]
id = "sec"
name = "Kai"
role = "security"
harness = "gemini"
worktree = ".worktrees/kai"

[[agents]]
id = "qa"
name = "Ren"
role = "qa"
harness = "antigravity"

[[pipeline]]
name = "build"
role = "dev"
reviewers = ["security", "qa"]
"#,
        )
        .unwrap();
        let new_app = || {
            let mut app = App::from_config(&cfg);
            app.set_project_dir(PathBuf::from("/work"));
            app
        };
        let minas = Some(PathBuf::from("/work/.worktrees/mina"));
        let mut app = new_app();
        command(&mut app, "/pipeline add login");
        let work = runs_with_folders(&mut app);
        assert_eq!(work[0].2, None, "the work runs in Mina's own folder");
        finish(&mut app, "dev", &work[0].1, true, "Login added.");

        // Kai has a worktree of his own and Ren has none: both review Mina's.
        let reviews = runs_with_folders(&mut app);
        let folders: Vec<_> = reviews.iter().map(|r| (r.0.as_str(), &r.2)).collect();
        assert_eq!(folders, [("sec", &minas), ("qa", &minas)]);

        // A restart runs a review that was out in the same folder.
        let saved = app.take_chain_change().unwrap().unwrap();
        assert!(saved.waiting.iter().all(|p| p.folder == minas), "{saved:?}");
        let mut again = new_app();
        again.resume_pipeline(saved);
        let rerun = runs_with_folders(&mut again);
        assert_eq!(rerun.len(), 2);
        assert!(rerun.iter().all(|r| r.2 == minas), "{rerun:?}");

        finish(
            &mut app,
            "sec",
            &reviews[0].1,
            true,
            "1. No rate limit.\nVerdict: block",
        );
        finish(&mut app, "qa", &reviews[1].1, true, PASS);
        let fix = runs_with_folders(&mut app);
        assert_eq!(fix.len(), 1);
        assert_eq!((fix[0].0.as_str(), &fix[0].2), ("dev", &minas));
    }

    #[test]
    fn a_blocking_review_sends_the_work_back_until_it_passes() {
        let mut app = loop_app(r#"["security", "qa"]"#, "");
        command(&mut app, "/pipeline add login");
        let work = runs_asked(&mut app);
        finish(&mut app, "dev", &work[0].2, true, "Login added.");
        let reviews = runs_asked(&mut app);
        assert_eq!(reviews.len(), 2);
        finish(
            &mut app,
            "sec",
            &reviews[0].2,
            true,
            "Nit: name.\nVerdict: pass",
        );
        assert!(runs_asked(&mut app).is_empty(), "Ren hasn't answered yet");
        finish(
            &mut app,
            "qa",
            &reviews[1].2,
            true,
            "1. No test for a wrong password.\nVerdict: block",
        );

        // Back to Mina, with only the review that blocks.
        let fix = runs_asked(&mut app);
        assert_eq!(fix.len(), 1);
        assert_eq!(fix[0].0, "dev");
        assert!(fix[0].1.starts_with(
            "The review of your build work on add login found problems that must be fixed \
             before it goes on (fix round 1 of 2)."
        ));
        assert!(
            fix[0]
                .1
                .contains("Review by Ren:\n1. No test for a wrong password.")
        );
        assert!(!fix[0].1.contains("Nit: name."), "{}", fix[0].1);
        assert!(has_log(
            &app,
            "[Pipeline] build: blocked by Ren; back to Mina (fix round 1/2)"
        ));
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("is fixing (round 1)"),
            "{}",
            app.last_log()
        );

        // The fix is reviewed again, by both, with what Mina changed.
        finish(&mut app, "dev", &fix[0].2, true, "Added the test.");
        let again = runs_asked(&mut app);
        assert_eq!(again.len(), 2);
        assert!(again[0].1.contains("sent back once"));
        assert!(
            again[0]
                .1
                .ends_with("Result:\nLogin added.\n\nAfter fix round 1:\nAdded the test.")
        );
        finish(&mut app, "sec", &again[0].2, true, PASS);
        finish(
            &mut app,
            "qa",
            &again[1].2,
            true,
            "Good now.\nVerdict: pass",
        );
        assert!(has_log(&app, "[Pipeline] build: review passed"));

        // No gate on this stage: on to the next, with the last round's reviews.
        let test = runs_asked(&mut app);
        assert_eq!(test[0].0, "qa");
        assert!(
            test[0].1.contains(
                "handed on:\nLogin added.\n\nAfter fix round 1:\nAdded the test.\n\n\
             Review by Kai:\nFine.\nVerdict: pass\n\nReview by Ren:\nGood now.\nVerdict: pass"
            ),
            "{}",
            test[0].1
        );
    }

    /// A review thread, one line per turn: `who: text`, a review with its verdict.
    fn transcript(thread: &crate::pipeline::Thread) -> Vec<String> {
        use crate::pipeline::Exchange;
        let by = |s: &Option<crate::pipeline::Speaker>| {
            s.as_ref().map_or("?".into(), |s| s.name.clone())
        };
        thread
            .review
            .exchanges
            .iter()
            .flat_map(|e| match e {
                Exchange::Work { by: who, text } => vec![format!("work {}: {text}", by(who))],
                Exchange::Fix {
                    round,
                    by: who,
                    text,
                } => {
                    vec![format!("fix {round} {}: {text}", by(who))]
                }
                Exchange::Nits { by: who, text, .. } => vec![format!("nits {}: {text}", by(who))],
                Exchange::Review { round, replies } => replies
                    .iter()
                    .map(|r| {
                        let verdict = match crate::pipeline::verdict(&r.text) {
                            Some(Verdict::Pass) => "pass",
                            Some(Verdict::PassWithNits) => "pass with nits",
                            Some(Verdict::Block) => "block",
                            None => "no verdict",
                        };
                        let first = r.text.lines().next().unwrap_or("");
                        format!("round {round} {} {verdict}: {first}", r.by.name)
                    })
                    .collect(),
            })
            .collect()
    }

    /// The threads of the stage `name`, as transcripts.
    fn threads_of(app: &App, name: &str) -> Vec<Vec<String>> {
        let stages = app.review_threads();
        let stage = stages.iter().find(|s| s.stage == name);
        stage.map_or(Vec::new(), |s| s.threads.iter().map(transcript).collect())
    }

    #[test]
    fn every_review_and_fix_round_is_kept_in_order() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        step(&mut app, "sec", "Passwords are logged.\nVerdict: block");
        step(&mut app, "dev", "That log line is redacted already.");
        step(&mut app, "sec", "Right, fine.\nVerdict: pass");
        assert_eq!(
            threads_of(&app, "build"),
            [[
                "work Mina: Login added.",
                "round 1 Kai block: Passwords are logged.",
                "fix 1 Mina: That log line is redacted already.",
                "round 2 Kai pass: Right, fine.",
            ]]
        );
        let thread = &app.review_threads()[0].threads[0];
        let Exchange::Review { replies, .. } = &thread.review.exchanges[1] else {
            panic!("{thread:?}")
        };
        assert_eq!(
            replies[0].by.id.as_deref(),
            Some("sec"),
            "by id: names repeat"
        );
    }

    #[test]
    fn each_ticket_keeps_its_own_review_thread_under_its_stage() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(9, "Fix login"), ticket(12, "Add a parser")].into()),
        );
        let runs = runs_asked(&mut app);
        finish(&mut app, "dev", &runs[0].2, true, "Login fixed.");
        finish(&mut app, "dev", &runs[1].2, true, "Parser added.");
        let reviews = runs_asked(&mut app);
        finish(
            &mut app,
            "sec",
            &reviews[0].2,
            true,
            "Session leaks.\nVerdict: block",
        );
        finish(&mut app, "sec", &reviews[1].2, true, PASS);
        step(&mut app, "dev", "Closed the session.");
        step(&mut app, "sec", PASS);
        app.approve(true);

        let stages = app.review_threads();
        assert_eq!(stages.len(), 1, "{stages:?}");
        assert_eq!(
            stages[0].stage, "tdd",
            "kept under its own stage on to test"
        );
        let numbers: Vec<_> = stages[0]
            .threads
            .iter()
            .map(|t| t.ticket.as_ref().map(|t| t.number))
            .collect();
        assert_eq!(numbers, [Some(9), Some(12)]);
        assert_eq!(
            threads_of(&app, "tdd"),
            [
                vec![
                    "work Mina: Login fixed.",
                    "round 1 Kai block: Session leaks.",
                    "fix 1 Mina: Closed the session.",
                    "round 2 Kai pass: Fine.",
                ],
                vec!["work Mina: Parser added.", "round 1 Kai pass: Fine."],
            ]
        );
    }

    #[test]
    fn the_last_pipelines_threads_stay_until_a_new_one_starts() {
        let reviewed = || {
            let mut app = loop_app(r#"["security"]"#, "max_fix_rounds = 0");
            command(&mut app, "/pipeline add login");
            step(&mut app, "dev", "Done.");
            app
        };
        let block = "Passwords are logged.\nVerdict: block";
        let kept = [
            "work Mina: Done.",
            "round 1 Kai block: Passwords are logged.",
        ];

        // Rejected at the hold.
        let mut app = reviewed();
        step(&mut app, "sec", block);
        app.approve(false);
        assert!(app.chain.is_none());
        assert_eq!(threads_of(&app, "build"), [kept]);

        // Stopped, and failed, in the stage it ended on.
        let mut app = reviewed();
        command(&mut app, "/pipeline stop");
        assert_eq!(threads_of(&app, "build"), [&kept[..1]]);
        let mut app = reviewed();
        let review = runs_asked(&mut app);
        finish(&mut app, "sec", &review[0].2, false, "boom");
        assert!(app.chain.is_none());
        assert_eq!(threads_of(&app, "build"), [&kept[..1]]);

        // Finished: the last stage's are kept too, and the next pipeline's replace them.
        let mut app = reviewed();
        step(&mut app, "sec", block);
        app.approve(true);
        step(&mut app, "qa", "Tested.");
        assert!(app.chain.is_none());
        assert_eq!(threads_of(&app, "build"), [kept]);
        command(&mut app, "/pipeline add logout");
        assert_eq!(app.review_threads(), []);
    }

    #[test]
    fn a_restart_mid_round_keeps_every_reply_that_was_in() {
        let mut app = loop_app(r#"["security", "qa"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let reviews = runs_asked(&mut app);
        finish(
            &mut app,
            "sec",
            &reviews[0].2,
            true,
            "Passwords are logged.\nVerdict: block",
        );

        let dir = std::env::temp_dir().join(format!("hakoniwa-threads-{}", std::process::id()));
        let path = crate::pipeline::state_file(&dir.join(".hakoniwa/events.jsonl"));
        let saved = app.take_chain_change().unwrap();
        crate::pipeline::save(&path, saved.as_ref()).unwrap();
        let loaded = crate::pipeline::load(&path).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);

        let mut app = loop_app(r#"["security", "qa"]"#, "");
        app.resume_pipeline(loaded);
        step(&mut app, "qa", PASS);
        assert_eq!(
            threads_of(&app, "build"),
            [[
                "work Mina: Done.",
                "round 1 Kai block: Passwords are logged.",
                "round 1 Ren pass: Fine.",
            ]]
        );
    }

    #[test]
    fn work_still_blocked_after_the_last_round_waits_for_you() {
        let mut app = loop_app(r#"["security"]"#, "max_fix_rounds = 1\ngate = true");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let block = "Passwords are logged.\nVerdict: block";
        step(&mut app, "sec", block);
        step(&mut app, "dev", "Fixed.");
        step(&mut app, "sec", block);

        assert!(runs_asked(&mut app).is_empty(), "no third round");
        let gate = app.current_approval().unwrap();
        assert_eq!(
            gate.summary,
            "Pipeline: the build review needs you. build: still blocked by Kai after 1 fix round. Go on anyway?"
        );
        // Each reply once: its digest, not again under the hold.
        let said = |l: &&LogEntry| l.text.contains("Passwords are logged.");
        assert_eq!(app.logs.iter().filter(said).count(), 2, "two rounds");
        assert!(has_log(
            &app,
            "[Pipeline] held: build: still blocked by Kai after 1 fix round"
        ));
        assert!(app.agents[0].is_alert, "Mina waits at the gate");
        command(&mut app, "/pipeline");
        assert!(app.last_log().contains("waiting for you on its review"));

        // Y goes on, past the stage's own gate, with the findings handed on.
        app.approve(true);
        assert!(has_log(
            &app,
            "[Pipeline] build: going on with the held review"
        ));
        let test = runs_asked(&mut app);
        assert_eq!(test[0].0, "qa");
        assert!(test[0].1.contains("Review by Kai:\nPasswords are logged."));
        assert_eq!(app.approval_count(), 0);

        // N stops the chain.
        let mut app = loop_app(r#"["security"]"#, "max_fix_rounds = 0");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", block);
        assert!(
            app.current_approval()
                .unwrap()
                .summary
                .contains("build: blocked by Kai.")
        );
        app.approve(false);
        assert!(app.chain.is_none());
        assert!(
            app.last_log()
                .contains("stopped: build's review was rejected at the gate")
        );
    }

    /// The log lines about agent `idx`, in order.
    fn logs_of(app: &App, idx: usize) -> Vec<&str> {
        let of = |l: &&LogEntry| l.agent == Some(idx);
        app.logs
            .iter()
            .filter(of)
            .map(|l| l.text.as_str())
            .collect()
    }

    #[test]
    fn a_review_logs_its_verdict_and_first_finding_once_under_the_reviewer() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(
            &mut app,
            "sec",
            "## Review\n\nPasswords are logged.\nAnd more.\n\nVerdict: block",
        );
        assert_eq!(
            logs_of(&app, 1),
            [
                "[Kai] Ready at DevDesk (security)",
                "[Pipeline] build review → Kai",
                "[Kai] build: blocked · Passwords are logged.",
            ]
        );
    }

    #[test]
    fn a_fix_round_logs_its_round_and_first_line_once_under_the_worker() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", "Passwords are logged.\nVerdict: block");
        step(
            &mut app,
            "dev",
            "# Fix\n\nThey aren't: that line logs the user name.",
        );
        step(&mut app, "sec", "**Verdict:** pass");
        let mina = logs_of(&app, 0);
        let sent = mina
            .iter()
            .position(|l| l.contains("back to Mina"))
            .unwrap();
        assert_eq!(
            mina[sent..sent + 2],
            [
                "[Pipeline] build: blocked by Kai; back to Mina (fix round 1/2)",
                "[Mina] build: fix 1/2 · They aren't: that line logs the user name.",
            ]
        );
        assert_eq!(
            app.logs.iter().filter(|l| l.text.contains('✓')).count(),
            1,
            "only Mina's first work"
        );
        assert_eq!(
            logs_of(&app, 1).last(),
            Some(&"[Kai] build: passed · (nothing said)")
        );

        // A review with no verdict, on a ticket.
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
        step(&mut app, "dev", "Login fixed.");
        step(&mut app, "sec", "Hmm, not sure.");
        assert_eq!(
            logs_of(&app, 1).last(),
            Some(&"[Kai] #9 Fix login: no verdict · Hmm, not sure.")
        );
    }

    /// What the log says a review by Kai with this `reply` comes to, on a stage with `extra`.
    /// Kai's bubble says the same, cut short.
    fn review_shown(extra: &str, reply: &str) -> String {
        let mut app = loop_app(r#"["security"]"#, extra);
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", reply);
        let line = logs_of(&app, 1).pop().unwrap().to_string();
        let gist = line.strip_prefix("[Kai] build: ").unwrap().to_string();
        let bubble = app.info[1]
            .bubble
            .as_ref()
            .unwrap()
            .text
            .trim_end_matches('…');
        assert!(gist.starts_with(bubble), "{bubble} / {gist}");
        gist
    }

    #[test]
    fn a_blocking_review_shows_its_first_finding() {
        for (reply, shown) in [
            (
                "**Must be fixed**\n\n1. **`a.rs:1`: leaks**",
                "1. **`a.rs:1`: leaks**",
            ),
            ("### Must fix\n- It leaks.", "- It leaks."),
            (
                "I read it all.\n\n## MUST be fixed\n\nIt leaks.",
                "It leaks.",
            ),
            ("I read it all.\n**Must fix (1):**\nIt leaks.", "It leaks."),
            // The findings may have headings of their own, and nits may come first.
            ("Read it.\n## Must fix\n### 1. Leak\nIt leaks.", "It leaks."),
            ("## Nits\nName it.\n## Must fix\nIt leaks.", "It leaks."),
            // Bold text with a list marker is a point, and so is text that is bold in part.
            (
                "**1. The path is published**\nMore.",
                "**1. The path is published**",
            ),
            ("**2) The path**\nMore.", "**2) The path**"),
            ("**- The path**\nMore.", "**- The path**"),
            ("*** The path**\nMore.", "*** The path**"),
            ("**Must** be a **path**\nMore.", "**Must** be a **path**"),
            ("**1.5 seconds**\nToo slow.", "Too slow."),
            // `must` as a part of a word, or in plain text, is no such heading.
            ("Read it.\n## Mustard\nYellow.", "Read it."),
            ("You must read this.\nIt leaks.", "You must read this."),
            // Nor is a verdict line with `must` in it.
            ("It leaks.\n**Verdict: block, must fix**\nBye.", "It leaks."),
            // Nothing below the heading: the first point of all.
            ("It leaks.\n## Must fix", "It leaks."),
            ("## Review\n\nIt leaks.\nMore.", "It leaks."),
        ] {
            let review = format!("{reply}\n\nVerdict: block");
            assert_eq!(review_shown("", &review), format!("blocked · {shown}"));
        }
    }

    #[test]
    fn a_review_that_passes_with_nits_shows_its_first_nit() {
        let nits = "nit_round = true";
        for (reply, shown) in [
            ("**Must fix**\nNone.\n\n**Nits**\n- Name it.", "- Name it."),
            ("## Must fix\nNone.\n## Nitpicks\nName it.", "Name it."),
            ("## Must fix\nNone.\n## Minor NIT\nName it.", "Name it."),
            ("Fine.\n## Unit tests\nThey pass.", "Fine."),
            // A verdict line is no `Nits` heading, however it is formatted.
            (
                "**Verdict: pass with nits**\n\n**Must fix**\nNone.\n\n**Nits**\n- Name it.",
                "- Name it.",
            ),
            (
                "## Verdict: pass with nits\n## Must fix\nNone.\n## Nits\nName it.",
                "Name it.",
            ),
            ("Name it.\n**Verdict: pass with nits**\nThanks.", "Name it."),
        ] {
            let review = format!("{reply}\nVerdict: pass with nits");
            let gist = format!("passed with nits · {shown}");
            assert_eq!(review_shown(nits, &review), gist);
        }
        // Any other verdict shows the first point, as does a stage without a nit round.
        let reply = "Fine.\n## Must fix\nNone.\n## Nits\nName it.\n";
        for (extra, end, outcome) in [
            ("", "Verdict: pass with nits", "passed"),
            (nits, "Verdict: pass", "passed"),
            (nits, "", "no verdict"),
        ] {
            let gist = review_shown(extra, &format!("{reply}{end}"));
            assert_eq!(gist, format!("{outcome} · Fine."));
        }
    }

    #[test]
    fn a_fix_or_nit_reply_only_skips_bold_headings() {
        let mut app = loop_app(r#"["security"]"#, "nit_round = true");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let reply = "**Answers**\nAll done.\n## Must fix\nFixed.\n## Nits\nRenamed.";
        step(&mut app, "sec", NITS);
        step(&mut app, "dev", reply);
        assert!(has_log(&app, "[Mina] build: nit round · All done."));
        step(&mut app, "sec", "Bug.\nVerdict: block");
        step(&mut app, "dev", reply);
        assert!(has_log(&app, "[Mina] build: fix 1/2 · All done."));
    }

    #[test]
    fn a_finding_below_its_heading_is_drawn_clean() {
        let reply = "Read it.\n**Must \u{202e}fix**\n\x1b[2J\x1b]52;c;cm0=\x07Logs \
                     \u{202e}drowssap\nVerdict: block";
        assert_eq!(review_shown("", reply), "blocked · Logs ⟨U+202E⟩drowssap");
    }

    /// The log lines that say whose review is still awaited, in order.
    fn awaited_lines(app: &App) -> Vec<&str> {
        let texts = app.logs.iter().map(|l| l.text.as_str());
        texts.filter(|t| t.contains("waiting for")).collect()
    }

    #[test]
    fn the_first_of_two_reviews_to_end_is_followed_by_who_is_awaited() {
        let replies = [
            PASS,
            "Bug.\nVerdict: block",
            "Name it.\nVerdict: pass with nits",
            "Hmm.",
        ];
        for reply in replies {
            for (first, last, awaited) in [(0, 1, "Ren"), (1, 0, "Kai")] {
                let mut app = loop_app(r#"["security", "qa"]"#, "nit_round = true");
                command(&mut app, "/pipeline add login");
                step(&mut app, "dev", "Done.");
                let runs = runs_asked(&mut app);
                finish(&mut app, &runs[first].0, &runs[first].2, true, reply);
                let line = format!("[Pipeline] build: waiting for {awaited}'s review");
                assert_eq!(app.last_log(), line, "{reply}");
                assert!(runs_asked(&mut app).is_empty(), "every review is awaited");
                finish(&mut app, &runs[last].0, &runs[last].2, true, reply);
                assert_eq!(awaited_lines(&app), [line], "{reply}");
            }
        }
    }

    #[test]
    fn a_lone_reviewer_is_never_awaited_in_the_log() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", "Bug.\nVerdict: block");
        step(&mut app, "dev", "Fixed.");
        step(&mut app, "sec", PASS);
        assert_eq!(awaited_lines(&app), [""; 0]);
    }

    /// An app whose `build` stage Mina does, reviewed by agents with these `names`, in order.
    fn reviewed_by(names: &[&str]) -> App {
        let agent = |name: &&str| {
            format!("[[agents]]\nid = \"{name}\"\nname = \"{name}\"\nharness = \"claude\"\n")
        };
        let agents: String = ["Mina"].iter().chain(names).map(agent).collect();
        let stage = "[[pipeline]]\nname = \"build\"\nrole = \"Mina\"\nreviewers = ";
        let cfg = StudioConfig::parse_toml(&format!("{agents}{stage}{names:?}\n")).unwrap();
        App::from_config(&cfg)
    }

    #[test]
    fn three_reviewers_are_awaited_in_the_order_they_were_asked_also_after_a_restart() {
        for restart in [false, true] {
            let new_app = || reviewed_by(&["Tara", "Ren", "Kai"]);
            let mut app = new_app();
            command(&mut app, "/pipeline add login");
            step(&mut app, "Mina", "Done.");
            let runs = runs_asked(&mut app);
            finish(&mut app, "Tara", &runs[0].2, true, PASS);
            let both = "[Pipeline] build: waiting for the reviews of Ren and Kai";
            assert_eq!(app.last_log(), both);
            let mut out = runs[1..].to_vec();
            if restart {
                app = restarted_with(&mut app, new_app());
                out = runs_asked(&mut app);
            }
            finish(&mut app, "Ren", &out[0].2, true, PASS);
            assert_eq!(
                app.last_log(),
                "[Pipeline] build: waiting for Kai's review",
                "restart: {restart}"
            );
        }
    }

    #[test]
    fn four_reviewers_are_awaited_as_a_list_of_three() {
        let mut app = reviewed_by(&["Tara", "Ren", "Kai", "Ana"]);
        command(&mut app, "/pipeline add login");
        step(&mut app, "Mina", "Done.");
        let runs = runs_asked(&mut app);
        finish(&mut app, "Ren", &runs[1].2, true, PASS);
        assert_eq!(
            app.last_log(),
            "[Pipeline] build: waiting for the reviews of Tara, Kai and Ana"
        );
    }

    #[test]
    fn a_ticket_awaits_only_its_own_reviewers() {
        let mut app = slot_app(
            r#"
role = ["dev"]
per_ticket = true
reviewers = ["ren", "tara"]
"#,
        );
        command(&mut app, "/pipeline add login");
        let list = list_asked(&mut app).unwrap();
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        ready_all(&mut app);
        for (agent, _, tag) in runs_asked(&mut app) {
            finish(&mut app, &agent, &tag, true, "Did it.");
        }
        let reviews = runs_asked(&mut app);
        let of = |agent: &str, heading: &str| {
            let mut runs = reviews.iter();
            let run = runs.find(|r| r.0 == agent && r.1.contains(heading));
            run.unwrap().2.clone()
        };
        finish(&mut app, "ren", &of("ren", "#1 A"), true, PASS);
        // A review that failed is one that ended, too.
        finish(&mut app, "tara", &of("tara", "#2 B"), false, "no network");
        finish(&mut app, "tara", &of("tara", "#1 A"), true, PASS);
        finish(&mut app, "ren", &of("ren", "#2 B"), true, PASS);
        assert_eq!(
            awaited_lines(&app),
            [
                "[Pipeline] #1 A: waiting for Tara's review",
                "[Pipeline] #2 B: waiting for Ren's review",
            ]
        );
    }

    #[test]
    fn the_reviewers_awaited_are_always_those_who_have_not_answered() {
        const NAMES: [&str; 6] = ["Ana", "Bo", "Cleo", "Dov", "Eri", "Finn"];
        let mut seed = 7_u32;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        for _ in 0..60 {
            let mut names = NAMES.to_vec();
            while names.len() > 1 && next(4) > 0 {
                names.remove(next(names.len()));
            }
            let mut app = reviewed_by(&names);
            command(&mut app, "/pipeline add login");
            step(&mut app, "Mina", "Done.");
            let mut out = runs_asked(&mut app);
            while !out.is_empty() {
                let (agent, _, tag) = out.remove(next(out.len()));
                let before = awaited_lines(&app).len();
                let reply = [PASS, "Bug.\nVerdict: block", "Hmm."][next(3)];
                finish(&mut app, &agent, &tag, true, reply);
                let lines = awaited_lines(&app)[before..].join("\n");
                let mut named: Vec<(usize, &str)> =
                    NAMES.iter().flat_map(|n| lines.match_indices(n)).collect();
                named.sort_unstable();
                let named: Vec<&str> = named.into_iter().map(|(_, name)| name).collect();
                let left: Vec<&str> = out.iter().map(|run| run.0.as_str()).collect();
                assert_eq!(named, left, "{names:?}: {lines}");
                assert_eq!(lines.is_empty(), left.is_empty(), "{lines}");
            }
        }
    }

    const NITS: &str = "Name it `parse`.\nVerdict: pass with nits";

    #[test]
    fn without_the_setting_pass_with_nits_is_a_pass_as_before() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        let review = runs_asked(&mut app);
        assert!(!review[0].1.contains("pass with nits"), "{}", review[0].1);
        finish(&mut app, "sec", &review[0].2, true, NITS);
        assert!(has_log(&app, "[Pipeline] build: review passed"));
        assert_eq!(
            logs_of(&app, 1).last(),
            Some(&"[Kai] build: passed · Name it `parse`.")
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains("nit_round"), "{json}");
        assert_eq!(runs_asked(&mut app)[0].0, "qa", "on to the test stage");
    }

    #[test]
    fn a_block_after_the_nit_round_gets_a_fix_round_while_one_is_left() {
        let block = "Broke the parser.\nVerdict: block";
        let mut app = loop_app(r#"["security"]"#, "nit_round = true\nmax_fix_rounds = 1");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        step(&mut app, "sec", NITS);
        step(&mut app, "dev", "Renamed it.");
        step(&mut app, "sec", block);
        assert!(has_log(
            &app,
            "[Pipeline] build: blocked by Kai; back to Mina (fix round 1/1)"
        ));
        step(&mut app, "dev", "Fixed the parser.");
        let review = runs_asked(&mut app);
        assert!(
            review[0]
                .1
                .contains("sent back once to fix what a review blocked")
        );
        assert!(review[0].1.contains("sent back once to answer nits"));
        // No second nit round: nits after it pass.
        finish(&mut app, "sec", &review[0].2, true, NITS);
        assert!(has_log(&app, "[Pipeline] build: review passed"));

        // With no fix rounds, the nit round still runs, and a block after it asks you.
        let mut app = loop_app(r#"["security"]"#, "nit_round = true\nmax_fix_rounds = 0");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        step(&mut app, "sec", NITS);
        step(&mut app, "dev", "Renamed it.");
        step(&mut app, "sec", block);
        assert!(runs_asked(&mut app).is_empty());
        assert!(has_log(
            &app,
            "[Pipeline] build: blocked by Kai; you decide"
        ));
    }

    #[test]
    fn only_the_exact_verdict_and_no_block_or_missing_verdict_start_a_nit_round() {
        for (kai, ren, wanted) in [
            ("Verdict: pass", PASS, "[Pipeline] build: review passed"),
            (
                "Verdict: pass, nits below",
                PASS,
                "[Pipeline] build: review passed",
            ),
            (
                NITS,
                "Bug.\nVerdict: block",
                "[Pipeline] build: blocked by Ren; back to Mina (fix round 1/2)",
            ),
            (
                NITS,
                "Not sure.",
                "[Pipeline] build: no verdict from Ren; you decide",
            ),
        ] {
            let mut app = loop_app(r#"["security", "qa"]"#, "nit_round = true");
            command(&mut app, "/pipeline add login");
            step(&mut app, "dev", "Login added.");
            let reviews = runs_asked(&mut app);
            finish(&mut app, "sec", &reviews[0].2, true, kai);
            finish(&mut app, "qa", &reviews[1].2, true, ren);
            assert!(has_log(&app, wanted), "{kai} / {ren}");
            assert!(
                !app.logs.iter().any(|l| l.text.contains("nits →")),
                "{kai} / {ren}"
            );
        }
    }

    /// The chain saved to a file and loaded into a new app, as after a restart.
    fn restarted(app: &mut App, new_app: fn() -> App, name: &str) -> App {
        let dir = std::env::temp_dir().join(format!("hakoniwa-{name}-{}", std::process::id()));
        let path = crate::pipeline::state_file(&dir.join(".hakoniwa/events.jsonl"));
        let saved = app.take_chain_change().unwrap();
        crate::pipeline::save(&path, saved.as_ref()).unwrap();
        let loaded = crate::pipeline::load(&path).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);
        let mut app = new_app();
        app.resume_pipeline(loaded);
        app
    }

    #[test]
    fn a_restart_in_the_nit_round_or_the_review_after_it_starts_no_second() {
        let new_app = || loop_app(r#"["security"]"#, "nit_round = true");
        let mut app = new_app();
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        step(&mut app, "sec", NITS);
        let _ = runs_asked(&mut app);

        // Mid nit round: the nit run starts again, as one.
        let mut app = restarted(&mut app, new_app, "nits");
        let nit = runs_asked(&mut app);
        assert_eq!(nit.len(), 1);
        assert!(
            nit[0].1.contains("This is its only nit round."),
            "{}",
            nit[0].1
        );
        finish(&mut app, "dev", &nit[0].2, true, "Renamed it.");
        assert!(has_log(&app, "[Mina] build: nit round · Renamed it."));
        let _ = runs_asked(&mut app);

        // Mid review after it: more nits pass.
        let mut app = restarted(&mut app, new_app, "after-nits");
        step(&mut app, "sec", NITS);
        assert!(has_log(&app, "[Pipeline] build: review passed"));
        assert_eq!(
            threads_of(&app, "build"),
            [[
                "work Mina: Login added.",
                "round 1 Kai pass with nits: Name it `parse`.",
                "nits Mina: Renamed it.",
                "round 1 Kai pass with nits: Name it `parse`.",
            ]]
        );
    }

    #[test]
    fn a_pull_request_shows_no_folder_of_this_machine_but_the_log_does() {
        let mut app = ship_app();
        app.set_project_dir("/Users/me/app".into());
        app.home_dir = Some("/Users/me".into());
        let sec = app.find_agent_index("sec").unwrap();
        app.info[sec].worktree = Some("../reviews".into());
        let first = up_to_first_ticket(&mut app);
        let done = "Fixed /Users/me/app/src/a.rs:10, see /Users/me/notes.txt.";
        finish(&mut app, "dev", &first.2, true, done);
        let logged = app.logs.iter().any(|l| l.text.contains(done));
        assert!(logged, "the log keeps the paths, which work here");
        let review = "[src/a.rs](file:///Users/me/reviews/src/a.rs#L10) is fine.\nVerdict: pass";
        step(&mut app, "sec", review);
        let (_, req) = ship_asked(&mut app);
        let fixed = "Fixed src/a.rs:10, see ~/notes.txt.";
        assert!(req.body.contains(fixed), "{}", req.body);
        let reviewed = "Review by Kai:\nsrc/a.rs#L10 is fine.";
        assert!(req.body.contains(reviewed), "{}", req.body);
    }

    #[test]
    fn a_long_description_is_made_short_before_it_is_cut() {
        let mut app = ship_app();
        app.set_project_dir("/Users/me/app".into());
        let first = up_to_first_ticket(&mut app);
        let done = "/Users/me/app/src/a.rs\n".repeat(10_000);
        finish(&mut app, "dev", &first.2, true, &done);
        step(&mut app, "sec", PASS);
        // `ship` cuts the body of the request.
        let (_, req) = ship_asked(&mut app);
        assert_eq!(req.body.matches("src/a.rs\n").count(), 10_000);
        assert!(!req.body.contains("/Users/me"));
    }

    #[test]
    fn a_local_tickets_pull_request_shows_no_folder_of_this_machine() {
        let mut app = ship_app();
        app.set_project_dir("/Users/me/app".into());
        let first = up_to_first_ticket(&mut app);
        let run = app.chain.as_mut().unwrap().ticket_mut(9).unwrap();
        run.ticket.local = Some(crate::pipeline::LocalTicket {
            feature: "auth".into(),
            file: "/Users/me/app/.scratch/auth/issues/9.md".into(),
            text: "Start at /Users/me/app/src/a.rs.".into(),
            waits_for: String::new(),
        });
        finish(&mut app, "dev", &first.2, true, "Done.");
        step(&mut app, "sec", PASS);
        let (_, req) = ship_asked(&mut app);
        let ticket = "## Ticket\n\nStart at src/a.rs.";
        assert!(req.body.contains(ticket), "{}", req.body);
    }

    #[test]
    fn an_integrated_pull_request_shows_no_folder_of_the_worktrees() {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A")].into()));
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        let failed = format!("{IG}/src/a.rs:4: no such field");
        app.apply_worktree_answer(&asked[0].0, integrated(&[1], None, Some(Err(failed))));
        app.approve(true);
        let own = "/elsewhere/issue-1";
        let run = app.chain.as_mut().unwrap().ticket_mut(1).unwrap();
        run.worktree = Some(own.into());
        run.result = Some(format!("Fixed {own}/src/b.rs."));
        let _ = git_asked(&mut app);
        app.ship_next_integrated();
        let (_, _, _, _, body) = ships_asked(&mut app).remove(0);
        assert!(body.contains("(src/a.rs:4: no such field)"), "{body}");
        assert!(body.contains("Fixed src/b.rs."), "{body}");
    }

    #[test]
    fn a_tickets_pull_request_shows_its_nits_next_to_the_answers() {
        let mut app = ship_app();
        app.stages[1].nit_round = true;
        let first = up_to_first_ticket(&mut app);
        finish(&mut app, "dev", &first.2, true, "Login fixed.");
        step(&mut app, "sec", NITS);
        step(&mut app, "dev", "1. Renamed it.\n2. Kept: it is public.");
        // The review after it blocks, and the last one doesn't mention the nits.
        step(&mut app, "sec", "Broke the build.\nVerdict: block");
        step(&mut app, "dev", "Builds again.");
        step(&mut app, "sec", PASS);
        let (_, req) = ship_asked(&mut app);
        let (_, done) = req.body.split_once("\n\n## What was done\n\n").unwrap();
        assert!(req.body.starts_with("Closes #9.\n\n"), "{}", req.body);
        assert_eq!(
            done,
            "Login fixed.\n\nAfter fix round 1:\nBuilds again.\n\n\
             ## Nits and the answers to them\n\n\
             Review by Kai:\nName it `parse`.\nVerdict: pass with nits\n\n\
             Answer by Mina:\n1. Renamed it.\n2. Kept: it is public.\n\n\
             ## Latest reviews\n\nReview by Kai:\nFine.\nVerdict: pass\n\n\
             ---\n_Opened by a Hakoniwa pipeline._"
        );
    }

    #[test]
    fn a_pull_request_has_the_answer_to_its_nits_once_whatever_the_other_replies_said() {
        let block = "Broke the build.\nVerdict: block";
        for work in ["Login fixed.", "", " \n"] {
            for fixes in 0..3 {
                let mut app = ship_app();
                app.stages[1].nit_round = true;
                let first = up_to_first_ticket(&mut app);
                finish(&mut app, "dev", &first.2, true, work);
                step(&mut app, "sec", NITS);
                step(&mut app, "dev", "Renamed it.");
                for _ in 0..fixes {
                    step(&mut app, "sec", block);
                    step(&mut app, "dev", "Builds again.");
                }
                step(&mut app, "sec", PASS);
                let (_, req) = ship_asked(&mut app);
                let about = format!("work {work:?}, {fixes} fixes: {}", req.body);
                assert_eq!(req.body.matches("Renamed it.").count(), 1, "{about}");
                assert_eq!(req.body.matches("Builds again.").count(), fixes, "{about}");
                assert!(req.body.contains("Answer by Mina:\nRenamed it."), "{about}");
            }
        }
    }

    #[test]
    fn a_ticket_whose_stage_asks_for_a_why_ships_with_the_newest_or_says_there_is_none() {
        let mut app = ship_app();
        app.stages[1].why = true;
        app.stages[1].nit_round = true;
        let first = up_to_first_ticket(&mut app);
        let asked = "End your reply with a section headed `## Why`";
        assert!(first.1.contains(asked), "{}", first.1);
        assert!(
            first
                .1
                .ends_with(&crate::pipeline::ship_note(Forge::Github)),
            "{}",
            first.1
        );
        finish(
            &mut app,
            "dev",
            &first.2,
            true,
            "Done.\n\n## Why\n\nGoal: old.",
        );

        let answers = [
            (
                "Broken.\nVerdict: block",
                "Fixed.\n\n## Why\n\nGoal: fixes #5.\n",
            ),
            (NITS, "1. Renamed."),
        ];
        for (review, answer) in answers {
            let run = runs_asked(&mut app).remove(0);
            assert!(
                run.1
                    .contains("check that the last one is true of the work"),
                "{}",
                run.1
            );
            finish(&mut app, "sec", &run.2, true, review);
            let run = runs_asked(&mut app).remove(0);
            assert!(run.1.contains(asked), "{}", run.1);
            finish(&mut app, "dev", &run.2, true, answer);
        }
        step(&mut app, "sec", PASS);
        let (tag, req) = ship_asked(&mut app);
        let shown = "\n\n## Why\n\nGoal: fixes issue 5.\n\n## What was done\n\nDone.\n\n\
                     After fix round 1:\nFixed.\n\n## Nits";
        assert!(req.body.contains(shown), "{}", req.body);
        assert_eq!(req.why.as_deref(), Some("Goal: fixes issue 5."));
        assert!(!app.logs.iter().any(|l| l.text.contains("no Why given")));

        app.apply_ship_answer(&tag, shipped(9, 1));
        step(&mut app, "dev", "Parser added.");
        step(&mut app, "sec", PASS);
        let (_, req) = ship_asked(&mut app);
        assert!(!req.body.contains("## Why"), "{}", req.body);
        assert_eq!(req.why, None);
        assert!(has_log(&app, "[Pipeline] #12 Add a parser: no Why given"));
    }

    #[test]
    fn a_reply_that_holds_a_why_nobody_asked_for_ships_as_it_is() {
        let mut app = ship_app();
        let first = up_to_first_ticket(&mut app);
        assert!(!first.1.contains("## Why"), "{}", first.1);
        finish(
            &mut app,
            "dev",
            &first.2,
            true,
            "Done.\n\n## Why\n\nFixes #5.",
        );
        step(&mut app, "sec", PASS);
        let (_, req) = ship_asked(&mut app);
        let shown = "## What was done\n\nDone.\n\n## Why\n\nFixes #5.\n\nReview by Kai:";
        assert_eq!(req.why, None);
        assert!(req.body.contains(shown), "{}", req.body);
        assert!(!app.logs.iter().any(|l| l.text.contains("no Why given")));
    }

    #[test]
    fn an_integrated_ticket_ships_with_its_why_or_says_there_is_none() {
        for (reply, given) in [
            ("Did A.\n\n## Why\n\nAs @/elsewhere/a/x says.", true),
            ("Did A.", false),
        ] {
            let mut app = pool_app("");
            app.stages[1].ship = true;
            app.stages[1].why = true;
            let list = up_to_tickets(&mut app);
            app.apply_ticket_list(&list, Ok(vec![ticket(1, "A")].into()));
            work_all(&mut app);
            let asked = integration_asked(&mut app);
            let run = app.chain.as_mut().unwrap().ticket_mut(1).unwrap();
            run.worktree = Some("/elsewhere/a".into());
            run.result = Some(reply.into());
            app.apply_worktree_answer(&asked[0].0, integrated(&[1], None, Some(Ok(()))));
            let asked = git_asked(&mut app);
            let [RunAction::Ticket(TicketAction::Ship { request, .. })] = asked.as_slice() else {
                panic!("expected one Ship, got {asked:?}");
            };
            let (body, why) = (&request.body, request.why.as_deref());
            assert_eq!(why, given.then_some("As @ x says."));
            // The path was made short before the name it left was set apart from the `@`.
            let shown = "## Why\n\nAs @ x says.\n\n## What was done\n\nDid A.";
            assert_eq!(body.contains(shown), given, "{body}");
            assert_eq!(has_log(&app, "[Pipeline] #1 A: no Why given"), !given);
        }
    }

    #[test]
    fn an_integrated_tickets_pull_request_shows_its_nits_next_to_the_answers() {
        let mut app = pool_app("");
        app.stages[1].ship = true;
        app.stages[1].nit_round = true;
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A")].into()));
        ready_all(&mut app);
        for (agent, text) in [
            ("dev", "Did A."),
            ("rev", NITS),
            ("dev", "Kept: it is public."),
            ("rev", PASS),
        ] {
            let (tag, _) = run_of(&runs_with_folders(&mut app), agent);
            finish(&mut app, agent, &tag, true, text);
        }
        let asked = integration_asked(&mut app);
        app.apply_worktree_answer(&asked[0].0, integrated(&[1], None, Some(Ok(()))));
        let body = &ships_asked(&mut app)[0].4;
        assert!(body.starts_with("Closes #1.\n\nIntegrated on"), "{body}");
        assert!(
            body.contains(
                "Review by Ren:\nName it `parse`.\nVerdict: pass with nits\n\n\
                 Answer by Mina:\nKept: it is public."
            ),
            "{body}"
        );
        assert_eq!(body.matches("Kept: it is public.").count(), 1, "{body}");
    }

    #[test]
    fn tickets_worked_one_at_a_time_each_get_their_own_nit_round() {
        let mut app = ship_app();
        app.stages[1].nit_round = true;
        let first = up_to_first_ticket(&mut app);
        finish(&mut app, "dev", &first.2, true, "Login fixed.");
        for (n, heading) in [(9, "#9 Fix login"), (12, "#12 Add a parser")] {
            step(&mut app, "sec", NITS);
            assert!(has_log(&app, &format!("[Pipeline] {heading}: nits → Mina")));
            let nit = runs_asked(&mut app);
            assert_eq!(nit.len(), 1, "{nit:?}");
            assert!(nit[0].1.contains(heading), "{}", nit[0].1);
            finish(&mut app, "dev", &nit[0].2, true, "Renamed it.");
            step(&mut app, "sec", PASS);
            assert!(has_log(
                &app,
                &format!("[Pipeline] {heading}: review passed")
            ));
            let (tag, _) = ship_asked(&mut app);
            app.apply_ship_answer(&tag, shipped(n, n));
            if n == 9 {
                step(&mut app, "dev", "Parser added.");
            }
        }
    }

    #[test]
    fn nits_go_back_to_the_worker_once_then_a_new_review_sees_the_answers() {
        let mut app = loop_app(r#"["security", "qa"]"#, "nit_round = true");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Login added.");
        let reviews = runs_asked(&mut app);
        assert!(
            reviews[0].1.contains("`Verdict: pass with nits`"),
            "{}",
            reviews[0].1
        );
        finish(&mut app, "sec", &reviews[0].2, true, NITS);
        finish(&mut app, "qa", &reviews[1].2, true, PASS);

        // Back to Mina with only Kai's nits.
        let nit = runs_asked(&mut app);
        assert_eq!(nit.len(), 1, "{nit:?}");
        assert_eq!(nit[0].0, "dev");
        assert!(nit[0].1.starts_with(
            "The review of your build work on add login passed it, with nits. This is its only \
             nit round.\n\nReview by Kai:\nName it `parse`."
        ));
        assert!(!nit[0].1.contains("Review by Ren"), "{}", nit[0].1);
        assert!(has_log(&app, "[Pipeline] build: nits → Mina"));
        assert_eq!(
            logs_of(&app, 1).last(),
            Some(&"[Kai] build: passed with nits · Name it `parse`.")
        );
        let saved = app.take_chain_change().unwrap().unwrap();
        assert!(saved.review.nit_round, "set as the round starts");
        assert_eq!(saved.review.rounds, 0, "no fix round used");
        command(&mut app, "/pipeline");
        assert!(
            app.last_log().contains("is answering nits"),
            "{}",
            app.last_log()
        );

        finish(&mut app, "dev", &nit[0].2, true, "Renamed it to `parse`.");
        assert_eq!(
            logs_of(&app, 0).last(),
            Some(&"[Mina] build: nit round · Renamed it to `parse`.")
        );
        let bubble = app.info[0].bubble.as_ref().map(|b| b.text.as_str());
        assert!(
            bubble.is_some_and(|b| b.starts_with("nit round · Renamed")),
            "{bubble:?}"
        );

        // A new round of reviews, of the answers too.
        let again = runs_asked(&mut app);
        assert_eq!(again.len(), 2);
        assert!(
            again[0].1.contains("sent back once to answer nits"),
            "{}",
            again[0].1
        );
        assert!(
            !again[0].1.contains("to fix what a review blocked"),
            "{}",
            again[0].1
        );
        assert!(
            again[0]
                .1
                .ends_with("Result:\nLogin added.\n\nAfter the nit round:\nRenamed it to `parse`."),
            "{}",
            again[0].1
        );
        // A second `pass with nits` passes.
        finish(
            &mut app,
            "sec",
            &again[0].2,
            true,
            "Still long.\nVerdict: pass with nits",
        );
        finish(&mut app, "qa", &again[1].2, true, PASS);
        assert!(has_log(&app, "[Pipeline] build: review passed"));
        assert_eq!(runs_asked(&mut app)[0].0, "qa", "on to the test stage");
        assert_eq!(
            threads_of(&app, "build"),
            [[
                "work Mina: Login added.",
                "round 1 Kai pass with nits: Name it `parse`.",
                "round 1 Ren pass: Fine.",
                "nits Mina: Renamed it to `parse`.",
                "round 1 Kai pass with nits: Still long.",
                "round 1 Ren pass: Fine.",
            ]]
        );
    }

    /// Kai's review blocks at `t0`. `stop`: when Kai's `Stop` event walks it to the Lounge,
    /// before its run ends or after; `None`: it has no hook and rests once idle.
    fn kai_blocks(stop: Option<bool>, t0: Instant) -> App {
        let mut app = loop_app(r#"["security"]"#, "");
        app.idle_timeout = Some(Duration::from_secs(1));
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let review = runs_asked(&mut app);
        let stop_event = || event(r#"{"agent":"sec","station":"Lounge"}"#);
        settle(&mut app, t0);
        if stop == Some(true) {
            app.apply_event(stop_event());
        }
        let blocks = "## Review\nPasswords are logged.\nVerdict: block";
        finish(&mut app, "sec", &review[0].2, true, blocks);
        if stop == Some(false) {
            settle(&mut app, t0);
            app.apply_event(stop_event());
        }
        app
    }

    #[test]
    fn a_digest_bubble_shows_in_the_lounge_for_the_usual_time() {
        let t0 = Instant::now();
        for stop in [Some(true), Some(false), None] {
            let mut app = kai_blocks(stop, t0);
            settle(&mut app, secs(t0, 3));
            assert_eq!(app.agents[1].station, Station::Lounge, "{stop:?}");
            let kai = |app: &App| {
                let mut shown = app.shown_bubbles().into_iter();
                shown.find(|(i, _)| *i == 1).map(|(_, t)| t.to_string())
            };
            assert_eq!(
                kai(&app).as_deref(),
                Some("blocked · Passwords are logged."),
                "{stop:?}"
            );
            settle(&mut app, secs(t0, 7));
            assert_eq!(kai(&app), None, "{stop:?}");
        }
    }

    #[test]
    fn a_digest_bubble_comes_before_what_others_say() {
        use crate::dispatch::RunUpdate;
        let mut app = loop_app(r#"["qa"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        for agent in ["dev", "sec"] {
            app.apply_run_update(&RunUpdate::Output {
                agent: agent.into(),
                line: "[tool] Bash: cargo test".into(),
            });
        }
        assert_eq!(
            app.shown_bubbles(),
            [(0, "Bash: cargo test"), (1, "Bash: cargo test")]
        );
        step(&mut app, "qa", PASS);
        assert_eq!(
            app.shown_bubbles(),
            [(2, "passed · Fine."), (0, "Bash: cargo test")]
        );
    }

    #[test]
    fn focusing_an_agent_shows_its_digests_and_drawn_clean() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(
            &mut app,
            "sec",
            "\x1b[2J\x1b]52;c;cm0=\x07Logs \u{202e}drowssap\nVerdict: block",
        );
        step(&mut app, "dev", "Stopped \u{2066}logging\u{2069} them.");
        let digests = |app: &App| -> Vec<String> {
            let shown = app.visible_logs().into_iter();
            let shown = shown.filter(|l| l.text.contains(" · "));
            shown.map(|l| l.text.clone()).collect()
        };
        app.focus = Some(1);
        assert_eq!(
            digests(&app),
            ["[Kai] build: blocked · Logs ⟨U+202E⟩drowssap"]
        );
        app.focus = Some(0);
        assert_eq!(
            digests(&app),
            ["[Mina] build: fix 1/2 · Stopped ⟨U+2066⟩logging⟨U+2069⟩ them."]
        );
        let bubbles = app.info.iter().filter_map(|i| i.bubble.as_ref());
        for text in bubbles.map(|b| &b.text) {
            assert!(!text.chars().any(char::is_control), "{text:?}");
            assert!(!text.contains('\u{202e}'), "{text:?}");
        }
    }

    #[test]
    fn a_review_without_a_verdict_waits_for_you_at_once() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", "Hmm, not sure.");
        assert!(
            runs_asked(&mut app).is_empty(),
            "no fix round for an unclear review"
        );
        assert!(
            app.current_approval()
                .unwrap()
                .summary
                .contains("build: no verdict from Kai.")
        );
        let said = |l: &&LogEntry| l.text.contains("Hmm, not sure.");
        assert_eq!(app.logs.iter().filter(said).count(), 1, "the digest only");
    }

    #[test]
    fn on_a_per_ticket_stage_only_the_blocked_ticket_goes_back() {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(
            &list,
            Ok(vec![ticket(9, "Fix login"), ticket(12, "Add a parser")].into()),
        );
        let runs = runs_asked(&mut app);
        finish(&mut app, "dev", &runs[0].2, true, "Login fixed.");
        finish(&mut app, "dev", &runs[1].2, true, "Parser added.");
        let reviews = runs_asked(&mut app);
        assert!(reviews[0].1.contains("for: #9 Fix login"));
        finish(
            &mut app,
            "sec",
            &reviews[0].2,
            true,
            "Session leaks.\nVerdict: block",
        );
        finish(&mut app, "sec", &reviews[1].2, true, PASS);

        let fix = runs_asked(&mut app);
        assert_eq!(fix.len(), 1, "only #9");
        assert!(
            fix[0]
                .1
                .contains("your tdd work on #9 Fix login (part of: build the parser)")
        );
        assert!(has_log(
            &app,
            "[Pipeline] #9 Fix login: blocked by Kai; back to Mina (fix round 1/2)"
        ));
        assert_eq!(app.approval_count(), 0, "the stage waits for #9");

        // Saved mid-fix: the fix runs again as a fix.
        let saved = app.take_chain_change().unwrap().unwrap();
        let mut app = ticket_app();
        app.resume_pipeline(saved);
        let fix = runs_asked(&mut app);
        assert_eq!(fix.len(), 1);
        finish(&mut app, "dev", &fix[0].2, true, "Closed the session.");
        let review = runs_asked(&mut app);
        assert!(
            review[0].1.contains("for: #9 Fix login") && review[0].1.contains("sent back once")
        );
        finish(&mut app, "sec", &review[0].2, true, PASS);
        assert_eq!(
            app.current_approval().unwrap().summary,
            "Pipeline: tdd is done. Go on to test?"
        );
    }

    #[test]
    fn a_restart_at_a_held_review_asks_again_and_old_saved_runs_still_load() {
        let mut app = loop_app(r#"["security"]"#, "");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", "Unsure.");
        let held = app.take_chain_change().unwrap().unwrap();
        assert_eq!(held.phase, Phase::Hold);
        let mut app = loop_app(r#"["security"]"#, "");
        app.resume_pipeline(held);
        assert!(
            app.current_approval()
                .unwrap()
                .summary
                .contains("no verdict from Kai")
        );
        app.approve(true);
        assert_eq!(runs_asked(&mut app)[0].0, "qa");

        // A review saved before runs said what they do: the phase tells.
        let mut old = PipelineState::new("add login");
        old.phase = Phase::Review;
        old.result = Some("Done.".into());
        old.waiting.push(crate::pipeline::Pending {
            tag: "pipeline:0:2".into(),
            agent: "sec".into(),
            prompt: "Review …".into(),
            kind: None,
            ticket: None,
            folder: None,
            exited: None,
        });
        let mut app = loop_app(r#"["security"]"#, "");
        app.resume_pipeline(old);
        let review = runs_asked(&mut app);
        finish(&mut app, "sec", &review[0].2, true, PASS);
        assert_eq!(
            runs_asked(&mut app)[0].0,
            "qa",
            "read as a review that passed"
        );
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
                RunAction::Agent(AgentAction::Cancel {
                    agent: "dev-claude".into()
                }),
            ]
        );
        assert!(app.take_run_actions().is_empty());

        command(&mut app, "/run @dev");
        assert!(app.last_log().contains("usage: /run @agent <prompt>"));
        command(&mut app, "/run @reviewer go");
        assert!(app.last_log().contains("@reviewer"));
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
        app.apply_run_update(&RunUpdate::Finished(Box::new(RunRecord {
            v: 1,
            agent: "dev-claude".into(),
            run_id: Some("dev-claude-1".into()),
            prompt: "p".into(),
            ok: false,
            cancelled: true,
            session_id: None,
            exit_code: None,
            is_error: None,
            subtype: None,
            result: None,
            cost_usd: None,
            cost_estimated: false,
            session_tokens: None,
            started_at_ms: None,
            duration_ms: None,
            queued_ms: None,
            error: None,
            tag: None,
        })));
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
            RunUpdate::Finished(Box::new(RunRecord {
                v: 1,
                agent: "dev-claude".into(),
                run_id: None,
                prompt: "p".into(),
                ok,
                cancelled,
                session_id: Some("s1".into()),
                exit_code: Some(if ok { 0 } else { 2 }),
                is_error: None,
                subtype: None,
                result: result.map(String::from),
                cost_usd: None,
                cost_estimated: false,
                session_tokens: None,
                started_at_ms: None,
                duration_ms: None,
                queued_ms: None,
                error: error.map(String::from),
                tag: None,
            }))
        };
        let mut log = |u: RunUpdate| {
            app.apply_run_update(&u);
            app.last_log().to_string()
        };
        assert_eq!(
            log(RunUpdate::Started {
                agent: "dev-claude".into(),
                prompt: "fix the build".into(),
                resumed: None,
                notes: vec!["installed skills: tdd".into()],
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
                error: "no harness".into(),
                tag: None,
            }),
            "[Mina] ✗ no harness"
        );
        let texts: Vec<&str> = app.logs.iter().map(|l| l.text.as_str()).collect();
        let at = texts
            .iter()
            .position(|t| *t == "[Mina] ▶ fix the build")
            .unwrap();
        assert_eq!(
            texts[at - 1],
            "[Mina] installed skills: tdd",
            "what happened before the run is logged first"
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

    /// Mina, a dev, then Ren, qa, then Kai, a dev with the extra roles `security` and `/tdd`.
    fn team_with_extra_roles() -> App {
        let toml = r#"
[[agents]]
id = "mina"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"

[[agents]]
id = "kai"
name = "Kai"
role = "dev"
roles = ["security", "/tdd"]
harness = "claude"
"#;
        App::from_config(&StudioConfig::parse_toml(toml).unwrap())
    }

    #[test]
    fn commands_find_an_agent_by_an_extra_role() {
        let mut app = team_with_extra_roles();
        command(&mut app, "/move @security ServerRack");
        assert_eq!(app.agents[2].station, Station::ServerRack);
        command(&mut app, "/run @Security check the paths");
        assert_eq!(
            app.take_run_actions(),
            [run("kai", "check the paths", false)]
        );

        assert_eq!(app.resolve_agent("@/tdd"), Ok(2));
        assert_eq!(
            app.resolve_agent("@tdd"),
            Err("[warn] Unknown agent '@tdd'".into()),
            "`tdd` and `/tdd` are told apart"
        );
    }

    #[test]
    fn law_extra_roles_never_change_who_a_command_means() {
        const WORDS: [&str; 5] = ["kai", "dev", "/dev", "qa", "security"];
        let mut app = team_with_extra_roles();
        let mut found_by_extra = 0;
        // Every way to give each agent some of the words as extra roles.
        for picks in 0..1u32 << (3 * WORDS.len()) {
            for (i, agent) in app.agents.iter_mut().enumerate() {
                let picked = |w: &usize| picks >> (i * WORDS.len() + w) & 1 == 1;
                let words = (0..WORDS.len()).filter(picked);
                agent.roles = words.map(|w| WORDS[w].to_string()).collect();
            }
            // By name, by a `role` two agents share, and by a `role` of one agent.
            assert_eq!(app.resolve_agent("Kai"), Ok(2));
            assert_eq!(
                app.resolve_agent("@dev"),
                Err("[warn] '@dev' matches Mina, Kai; name one of them".into())
            );
            assert_eq!(app.resolve_agent("@qa"), Ok(1));
            found_by_extra += usize::from(app.resolve_agent("@security").is_ok());
        }
        assert!(found_by_extra > 0, "some of these extra roles must count");
    }

    #[test]
    fn a_shared_extra_role_is_reported_not_guessed() {
        let mut app = team_with_extra_roles();
        app.agents[1].roles = vec!["Security".into()];
        command(&mut app, "/move @security Lounge");
        assert_eq!(
            app.last_log(),
            "[warn] '@security' matches Ren, Kai; name one of them"
        );
        assert!(app.agents.iter().all(|a| a.station != Station::Lounge));
    }

    #[test]
    fn a_new_role_label_leaves_the_extra_roles_as_they_are() {
        let mut app = team_with_extra_roles();
        app.apply_event(event(r#"{"agent":"kai","role":"reviewer"}"#));
        assert_eq!(app.agents[2].role, "reviewer");
        assert_eq!(app.agents[2].roles, ["security", "/tdd"]);
        assert_eq!(app.resolve_agent("@security"), Ok(2));
    }

    #[test]
    fn at_offers_a_role_label_once_when_it_is_also_an_extra_role() {
        let mut app = team_with_extra_roles();
        app.apply_event(event(r#"{"agent":"kai","role":"Security"}"#));
        app.input.set("/run @sec");
        assert_eq!(texts_of(&app), ["@Security"]);
    }

    #[test]
    fn a_hint_knows_extra_roles() {
        let mut app = team_with_extra_roles();
        command(&mut app, "shwo security's logs");
        assert_eq!(app.last_log(), "Did you mean /output @security?");
    }

    #[test]
    fn an_ambiguous_role_is_reported_not_guessed() {
        let mut app = team();
        command(&mut app, "/move @reviewer Lounge");
        let last = app.last_log();
        assert!(
            last.contains("@reviewer") && last.contains("Kai") && last.contains("Aki"),
            "{last}"
        );
        assert!(app.agents.iter().all(|a| a.station != Station::Lounge));

        command(&mut app, "/gate @nobody");
        assert!(app.last_log().contains("Unknown agent '@nobody'"));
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
        assert!(app.last_log().contains("withdrawn"));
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

    /// A long command can say nothing for minutes, so quiet alone doesn't mean idle.
    #[test]
    fn a_running_agent_rests_only_once_its_run_has_ended_and_it_stays_quiet() {
        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        app.on_tick_at(t0);
        app.apply_event(event(r#"{"agent":"ren","station":"ServerRack"}"#));
        app.run_status = vec![(false, 0), (false, 1), (true, 0)];

        settle(&mut app, secs(t0, 600));
        assert_eq!(app.agents[2].station, Station::ServerRack);
        // Prompts that only wait don't keep an agent at its desk.
        assert_eq!(app.agents[1].station, Station::Lounge);

        finish(&mut app, "ren", "", true, "Done.");
        app.run_status[2] = (false, 0);
        settle(&mut app, secs(t0, 719));
        assert_eq!(app.agents[2].station, Station::ServerRack);
        settle(&mut app, secs(t0, 721));
        assert_eq!(app.agents[2].station, Station::Lounge);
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
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("[Claude-review] joined the office"))
        );
        assert!(app.last_log().contains("[Claude-review] Read lib.rs"));
        assert!(!app.logs.iter().any(|l| l.text.contains("[warn]")));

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
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("[warn] Unknown agent 'stranger'"))
        );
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
        assert!(app.last_log().contains("[Mina] Writing red test"));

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

    #[test]
    fn always_allow_remembers_an_exact_shell_command_for_the_agent() {
        let mut app = App::from_config(&StudioConfig::default());
        let bash = |id: &str, agent: &str, command: &str| {
            event(&format!(
                r#"{{"request_id":"{id}","agent":"{agent}","approval":"Wants to run {command}","tool":"Bash","command":"{command}","branch":"main"}}"#
            ))
        };
        app.apply_event(bash("r1", "mina", "cargo test"));
        app.apply_event(bash("r2", "mina", "cargo test"));
        app.apply_event(bash("r3", "mina", "cargo fmt"));
        app.apply_event(bash("r4", "ren", "cargo test"));
        assert_eq!(app.approval_count(), 4);
        assert!(!app.take_notifications().is_empty());

        let decisions = app.approve_always();
        let ids: Vec<_> = decisions
            .iter()
            .map(|d| d.request_id.as_deref().unwrap())
            .collect();
        assert_eq!(ids, ["r1", "r2"], "only mina's same command is approved");
        assert!(
            decisions
                .iter()
                .all(|d| d.accepted && d.always == Some(true))
        );
        assert_eq!(app.approval_count(), 2, "cargo fmt and ren's request wait");
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("(always allow Bash: cargo test)"))
        );

        // The same command again is allowed at once.
        let auto = app
            .apply_event(bash("r5", "mina", "cargo test"))
            .expect("same command auto-approves");
        assert!(auto.accepted);
        assert_eq!(auto.always, Some(true));
        assert!(app.take_notifications().is_empty());

        // Another command of the same tool, or one that only starts the same, is asked about.
        for (id, command) in [("r6", "cargo clippy"), ("r7", "cargo test && rm -rf ~")] {
            assert!(
                app.apply_event(bash(id, "mina", command)).is_none(),
                "{command} must not ride on the cargo test rule"
            );
        }
        assert_eq!(app.approval_count(), 4);
    }

    #[test]
    fn s_widens_the_rule_that_a_makes() {
        let mut app = App::from_config(&StudioConfig::default());
        let bash = |id: &str, command: &str| {
            event(&format!(
                r#"{{"request_id":"{id}","agent":"mina","approval":"Wants to run {command}","tool":"Bash","command":"{command}","branch":"main"}}"#
            ))
        };
        assert!(!app.is_answer_key('s'), "typed when nothing waits");
        app.apply_event(bash("r1", "cargo test -p core"));
        app.apply_event(bash("r2", "cargo test --doc"));
        app.apply_event(bash("r3", "cargo test && rm -rf ~"));
        let scope = |app: &App| {
            let front = app.current_approval().unwrap();
            app.chosen_rule(front).unwrap().scope()
        };
        let mut seen = vec![scope(&app)];
        for _ in 0..3 {
            assert!(app.is_answer_key('S') && app.answer_key('S').is_empty());
            seen.push(scope(&app));
        }
        assert_eq!(
            seen,
            [
                "cargo test -p core",
                "cargo test …",
                "cargo test -p …",
                "cargo test -p core"
            ]
        );

        app.answer_key('s');
        let decisions = app.answer_key('a');
        let ids: Vec<_> = decisions.iter().map(|d| d.request_id.as_deref()).collect();
        assert_eq!(ids, [Some("r1"), Some("r2")]);
        let rule = AllowPattern::ShellPrefix(vec!["cargo".into(), "test".into()]);
        assert!(decisions.iter().all(|d| d.rule.as_ref() == Some(&rule)));
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("(always allow Bash: cargo test …)"))
        );

        // The one that hides a second command still waits, and `A` approves it only once.
        let front = app.current_approval().unwrap();
        assert!(!app.can_always_allow(front) && !app.can_change_scope(front));
        app.answer_key('s');
        let once = app.answer_key('a');
        assert_eq!((once[0].always, &once[0].rule), (None, &None));
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("could hide another"))
        );
        assert_eq!(app.allow_rules.len(), 1);
    }

    #[test]
    fn rules_last_until_the_next_start() {
        let dir = std::env::temp_dir().join(format!("hakoniwa_app_allow_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let file = || AllowFile::find(&dir.join("state"), None, &dir.join("repo"));
        let ask = || {
            event(
                r#"{"request_id":"r1","agent":"mina","approval":"Wants to run make","tool":"Bash","command":"make","branch":"main"}"#,
            )
        };
        let mut app = App::from_config(&StudioConfig::default());
        app.load_allow_rules(file());
        app.apply_event(ask());
        assert_eq!(app.answer_key('A').len(), 1);

        let mut app = App::from_config(&StudioConfig::default());
        app.load_allow_rules(file());
        assert!(app.last_log().contains("1 Always Allow rules from"));
        assert!(app.apply_event(ask()).is_some(), "allowed at once");

        // A file that can't be read: it asks, and a new rule lasts for this session.
        std::fs::write(file().unwrap().path(), "oops").unwrap();
        let mut app = App::from_config(&StudioConfig::default());
        app.load_allow_rules(file());
        assert!(
            app.last_log()
                .contains("[warn] No saved Always Allow rules")
        );
        assert!(app.apply_event(ask()).is_none());
        app.answer_key('A');
        assert!(
            app.logs
                .iter()
                .any(|l| l.text.contains("lasts until you close"))
        );
        assert!(app.apply_event(ask()).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn always_allow_keys_other_tools_on_agent_and_tool() {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(event(
            r#"{"request_id":"e1","agent":"mina","approval":"Wants to edit a.rs","tool":"Edit","branch":"main"}"#,
        ));
        assert_eq!(app.approve_always().len(), 1);
        let auto = app.apply_event(event(
            r#"{"request_id":"e2","agent":"mina","approval":"Wants to edit b.rs","tool":"Write","branch":"main"}"#,
        ));
        assert!(
            auto.is_some(),
            "a rule from an Edit covers every edit tool of mina's"
        );
    }

    #[test]
    fn always_allow_never_covers_a_protected_or_outside_edit() {
        let mut app = App::from_config(&StudioConfig::default());
        let edit = |id: &str, file: &str, protected: bool| {
            event(&format!(
                r#"{{"request_id":"{id}","agent":"mina","approval":"Wants to edit {file}","tool":"Edit","branch":"main","protected_or_outside":{protected}}}"#
            ))
        };
        // `A` on a protected file approves that edit only.
        app.apply_event(edit("e1", ".env", true));
        assert!(!app.can_always_allow(app.current_approval().unwrap()));
        assert_eq!(app.approve_always()[0].always, None);
        assert!(app.allow_rules.is_empty());
        assert!(app.logs.iter().any(|l| l.text.contains("is protected")));

        // A rule from a plain file doesn't reach one, waiting or new.
        app.apply_event(edit("e2", "a.rs", false));
        app.apply_event(edit("e3", ".env", true));
        assert_eq!(app.approve_always().len(), 1);
        assert_eq!(app.approval_count(), 1, ".env still waits");
        assert!(app.apply_event(edit("e4", ".env", true)).is_none());
        assert!(app.apply_event(edit("e5", "b.rs", false)).is_some());
    }

    #[test]
    fn always_allow_approves_a_shell_request_without_its_command_once() {
        let mut app = App::from_config(&StudioConfig::default());
        // An older hook names the tool but not the command.
        app.apply_event(event(
            r#"{"request_id":"b1","agent":"mina","approval":"Wants to run cargo test","tool":"Bash","branch":"main"}"#,
        ));
        assert!(!app.can_always_allow(app.current_approval().unwrap()));
        let decisions = app.approve_always();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].always, None, "approved once, not always");
        assert!(app.allow_rules.is_empty());
        assert!(app.logs.iter().any(|l| l.text.contains("names no command")));

        let next = app.apply_event(event(
            r#"{"request_id":"b2","agent":"mina","approval":"Wants to run rm -rf ~","tool":"Bash","branch":"main"}"#,
        ));
        assert!(next.is_none(), "not auto-approved");
    }

    #[test]
    fn always_allow_needs_a_named_tool_and_approves_a_request_without_one_once() {
        let mut app = App::from_config(&StudioConfig::default());
        // `hakoniwa gate --summary …` names no tool.
        app.apply_event(event(
            r#"{"request_id":"g1","agent":"ren","approval":"Deploy to staging","branch":"main"}"#,
        ));
        let decisions = app.approve_always();
        assert_eq!(decisions.len(), 1);
        assert!(decisions[0].accepted);
        assert_eq!(decisions[0].always, None, "approved once, not always");
        assert!(app.allow_rules.is_empty());
        assert!(app.logs.iter().any(|l| l.text.contains("names no tool")));

        // So the next one, with the same first word, is asked about.
        let next = app.apply_event(event(
            r#"{"request_id":"g2","agent":"ren","approval":"Deploy to production","branch":"main"}"#,
        ));
        assert!(next.is_none(), "not auto-approved");
        assert_eq!(app.approval_count(), 1);
    }

    /// An agent of `harness`, and a record of its run that cost `cost_usd`.
    fn one_run(harness: &str, cost_usd: Option<f64>) -> (App, RunUpdate) {
        let cfg = format!("[[agents]]\nid = \"a\"\nharness = \"{harness}\"\n");
        let app = App::from_config(&StudioConfig::parse_toml(&cfg).unwrap());
        let rec = RunRecord {
            v: 1,
            agent: "a".into(),
            run_id: None,
            prompt: "p".into(),
            ok: true,
            cancelled: false,
            session_id: None,
            exit_code: Some(0),
            is_error: None,
            subtype: None,
            result: None,
            cost_usd,
            cost_estimated: false,
            session_tokens: None,
            started_at_ms: None,
            duration_ms: None,
            queued_ms: None,
            error: None,
            tag: None,
        };
        (app, RunUpdate::Finished(Box::new(rec)))
    }

    fn costs(cost: Cost) -> RunUpdate {
        RunUpdate::Usage {
            agent: "a".into(),
            usage: UsageDelta {
                cost,
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_cost_counted_live_is_not_added_again_when_the_run_ends() {
        let usd = |amount| crate::usage::Usd::parse(amount).unwrap();
        for (harness, live, counted) in [
            ("claude", Cost::Reported(usd(0.5)), 0.5),
            // The stream's $0 counts as a cost, whatever the record says.
            ("opencode", Cost::Reported(usd(0.0)), 0.0),
            ("codex", Cost::Estimated(usd(0.5)), 0.5),
        ] {
            let (mut app, finished) = one_run(harness, Some(0.5));
            app.apply_run_update(&costs(live));
            app.apply_run_update(&finished);
            let total = app.total_usage();
            assert_eq!(total.priced_usd(), counted, "{live:?}");
            assert_eq!(total.estimated, matches!(live, Cost::Estimated(_)));
            assert!(total.unpriced.names().is_empty(), "{live:?}");
        }
    }

    #[test]
    fn a_cost_counted_live_says_nothing_about_the_next_run() {
        let usd = |amount| crate::usage::Usd::parse(amount).unwrap();
        // For any order of runs: a run's cost is the live one, else its record's.
        for live in 0..16_u32 {
            let (mut app, finished) = one_run("claude", Some(0.5));
            for run in 0..4 {
                if live >> run & 1 == 1 {
                    app.apply_run_update(&costs(Cost::Reported(usd(0.5))));
                }
                app.apply_run_update(&finished);
            }
            assert_eq!(app.total_usage().priced_usd(), 2.0, "live: {live:04b}");
        }
    }

    #[test]
    fn the_studios_priced_amount_is_the_sum_of_its_agents() {
        let mut seed = 5_u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        let mut app = App::from_config(&StudioConfig::default());
        let mut cents = vec![0; app.agents.len()];
        for _ in 0..500 {
            let i = next(cents.len() as u32) as usize;
            let spent = next(300);
            let usd = crate::usage::Usd::parse(f64::from(spent) / 100.0).unwrap();
            let (cost, counted) = [
                (Cost::Reported(usd), spent),
                (Cost::Estimated(usd), spent),
                (Cost::Unpriced, 0),
            ][next(3) as usize];
            cents[i] += counted;
            app.apply_run_update(&RunUpdate::Usage {
                agent: app.agents[i].id.clone(),
                usage: UsageDelta {
                    cost,
                    ..Default::default()
                },
            });
            let agents: f64 = app.info.iter().map(|info| info.usage.priced_usd()).sum();
            let total = app.total_usage().priced_usd();
            assert!((total - agents).abs() < 1e-6, "{total} != {agents}");
            let spent = f64::from(cents.iter().sum::<u32>()) / 100.0;
            assert!((total - spent).abs() < 1e-6, "{total} != {spent}");
        }
    }

    #[test]
    fn a_cost_only_the_record_has_is_added_for_every_run() {
        let (mut app, finished) = one_run("claude", Some(0.5));
        app.apply_run_update(&finished);
        app.apply_run_update(&finished);
        assert_eq!(app.total_usage().priced_usd(), 1.0);
    }

    #[test]
    fn a_line_that_grows_stays_one_line_and_is_drawn_clean() {
        use crate::dispatch::RunUpdate;
        let mut app = App::from_config(&StudioConfig::default());
        let (agent, line) = ("mina".to_string(), "earlier".to_string());
        app.apply_run_update(&RunUpdate::Output { agent, line });
        let (agent, line) = ("mina".to_string(), "All \x1b[3".to_string());
        app.apply_run_update(&RunUpdate::Output { agent, line });
        app.open_output_for(1);
        app.scroll_overlay(1);
        let (agent, line) = ("mina".to_string(), "All \x1b[31mgreen.".to_string());
        app.apply_run_update(&RunUpdate::OutputGrew { agent, line });
        assert_eq!(app.info[1].output, ["earlier", "All green."]);
        assert!(matches!(app.overlay, Overlay::Output { scroll: 1, .. }));
        assert_eq!(app.info[1].bubble.as_ref().unwrap().text, "All green.");
    }

    #[test]
    fn live_output_usage_bubbles_and_diff_overlay_update_state() {
        use crate::diff::{DiffLine, DiffLineKind, DiffResult};
        use crate::dispatch::RunUpdate;

        let mut app = App::from_config(&StudioConfig::default());
        let t0 = Instant::now();
        app.on_tick_at(t0);

        app.apply_run_update(&RunUpdate::Output {
            agent: "mina".into(),
            line: "[tool] Bash: cargo test".into(),
        });
        app.apply_run_update(&RunUpdate::Usage {
            agent: "mina".into(),
            usage: UsageDelta {
                tokens: Tokens::new(1500, 200, 300),
                cost: Cost::reported(Some(0.12)),
            },
        });
        assert_eq!(app.info[1].output.len(), 1);
        assert_eq!(app.total_usage().tokens.total(), 2000);
        assert!((app.total_usage().priced_usd() - 0.12).abs() < 1e-9);
        assert!(app.info[1].bubble.is_some());

        // Bubble expires after TTL.
        app.on_tick_at(t0 + Duration::from_secs(7));
        assert!(app.info[1].bubble.is_none());

        // Output and diff overlays open, receive results, scroll, and close cleanly.
        app.open_output_for(1);
        assert!(matches!(app.overlay, Overlay::Output { agent_idx: 1, .. }));
        app.open_diff_for(Some(1));
        let reqs = app.take_diff_requests();
        assert_eq!(reqs.len(), 1);
        app.apply_diff_result(DiffResult {
            worktree: reqs[0].clone(),
            branch: "main".into(),
            lines: vec![
                DiffLine {
                    kind: DiffLineKind::Added,
                    text: "+hello".into(),
                },
                DiffLine {
                    kind: DiffLineKind::Removed,
                    text: "-bye".into(),
                },
            ],
            error: None,
        });
        app.scroll_overlay(-1);
        assert!(matches!(
            app.overlay,
            Overlay::Diff {
                loading: false,
                scroll: 1,
                ..
            }
        ));
        app.close_overlay();
        assert!(!app.has_overlay());
    }

    // What a pipeline records in `metrics.jsonl`.

    /// The events recorded since the last call, each in a few words. A run's tag is left out.
    fn story(app: &mut App) -> Vec<String> {
        let entries = app.take_pipeline_events().into_iter();
        entries.map(|e| in_words(e.event)).collect()
    }

    fn in_words(event: Event) -> String {
        let of = |ticket: Option<u64>| ticket.map_or(String::new(), |n| format!(" #{n}"));
        match event {
            Event::Started { input, from, .. } => format!("started {input} at {from}"),
            Event::Run {
                stage,
                ticket,
                agent,
                run_kind,
                round,
                ..
            } => format!("{stage}{} {run_kind:?} {round} by {agent}", of(ticket)),
            Event::Verdict { verdict, .. } => format!("verdict {verdict:?}"),
            Event::Asked { stage, phase } => format!("asked {stage} {phase:?}"),
            Event::Answered { answer } => format!("answered {answer:?}"),
            Event::Integrated {
                merged,
                conflict,
                tests,
                ..
            } => {
                let conflict = conflict.map(|c| (c.ticket, c.paths.join(",")));
                format!("integrated {merged:?} {conflict:?} {tests:?}")
            }
            Event::Shipped { ticket } => format!("shipped #{ticket}"),
            Event::Ended { outcome } => format!("ended {outcome:?}"),
        }
    }

    #[test]
    fn a_plain_pipeline_records_its_start_each_run_and_question_and_its_end() {
        let mut app = chain_app();
        app.set_unix_time(1_000);
        command(&mut app, "/pipeline fix login");
        step(&mut app, "dev", "Spec.");
        step(&mut app, "sec", PASS);
        app.approve(true);
        step(&mut app, "dev", "Built.");
        step(&mut app, "qa", "Works.");
        assert!(app.chain.is_none());
        assert_eq!(
            story(&mut app),
            [
                "started fix login at spec",
                "spec Work 1 by dev",
                "spec Review 1 by sec",
                "verdict Pass",
                "asked spec Gate",
                "answered Yes",
                "tdd Work 1 by dev",
                "test Work 1 by qa",
                "ended Completed",
            ]
        );
    }

    /// The tags of the runs recorded since the last call.
    fn run_tags(app: &mut App) -> Vec<String> {
        let entries = app.take_pipeline_events().into_iter();
        let tags = entries.filter_map(|e| match e.event {
            Event::Run { tag, .. } => Some(tag),
            _ => None,
        });
        tags.collect()
    }

    #[test]
    fn a_pipelines_start_says_how_every_stage_was_set_up() {
        let mut app = loop_app(r#"["security"]"#, "max_fix_rounds = 1\nnit_round = true");
        // A skipped stage may name nobody.
        app.stages[0].role = Some("nobody".into());
        command(&mut app, "/pipeline --from test #42");
        let started = app.take_pipeline_events().remove(0).event;
        let setup = |name: &str, who: &str, reviewers: &[&str], max_fix_rounds| StageSetup {
            name: name.into(),
            agents: vec![who.into()],
            reviewers: reviewers.iter().map(|r| r.to_string()).collect(),
            review_roles: vec![],
            max_fix_rounds,
            nit_round: name == "build",
            per_ticket: false,
            ship: false,
        };
        assert_eq!(
            started,
            Event::Started {
                input: "#42".into(),
                from: "test".into(),
                stages: vec![
                    setup("build", "nobody", &["sec"], 1),
                    setup("test", "qa", &[], app.stages[1].max_fix_rounds),
                ],
            }
        );
    }

    #[test]
    fn a_block_a_fix_and_a_nit_round_are_recorded_in_order_with_their_tags() {
        let mut app = loop_app(r#"["security"]"#, "nit_round = true");
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let review = app.chain.as_ref().unwrap().waiting[0].tag.clone();
        step(&mut app, "sec", "Bug.\nVerdict: block");
        let verdicts: Vec<Event> = app
            .pipeline_events
            .iter()
            .map(|e| e.event.clone())
            .collect();
        assert!(
            verdicts.contains(&Event::Verdict {
                tag: review,
                verdict: Given::Block
            }),
            "{verdicts:?}"
        );
        step(&mut app, "dev", "Fixed.");
        step(&mut app, "sec", "Typo.\nVerdict: pass with nits");
        step(&mut app, "dev", "Renamed.");
        step(&mut app, "sec", "Hmm.");
        assert_eq!(
            story(&mut app),
            [
                "started add login at build",
                "build Work 1 by dev",
                "build Review 1 by sec",
                "verdict Block",
                "build Fix 1 by dev",
                "build Review 2 by sec",
                "verdict PassWithNits",
                "build Nits 1 by dev",
                "build Review 2 by sec",
                "verdict None",
                "asked build Hold",
            ]
        );
    }

    #[test]
    fn tickets_worked_one_at_a_time_are_recorded_up_to_each_pull_request() {
        let (mut app, ship) = shipping_in_turn();
        app.apply_ship_answer(&ship, shipped(9, 1));
        step(&mut app, "dev", "Parser added.");
        step(&mut app, "sec", PASS);
        let ship = ship_asked(&mut app).0;
        app.apply_ship_answer(&ship, shipped(12, 2));
        let told = story(&mut app);
        assert_eq!(
            told[2..],
            [
                "tdd #9 Work 1 by dev",
                "tdd #9 Review 1 by sec",
                "verdict Pass",
                "shipped #9",
                "tdd #12 Work 1 by dev",
                "tdd #12 Review 1 by sec",
                "verdict Pass",
                "shipped #12",
                "asked tdd Gate",
            ]
        );
    }

    #[test]
    fn a_pool_records_each_integration_a_conflict_and_the_suite() {
        let mut app = ship_pool_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        let conflict = Some((2, "src/app.rs"));
        app.apply_worktree_answer(&asked[0].0, integrated(&[1], conflict, None));
        app.approve(true);
        let asked = integration_asked(&mut app);
        let failed = Some(Err("2 tests".to_string()));
        app.apply_worktree_answer(&asked[0].0, integrated(&[1], None, failed));
        app.approve(true);
        let ship = ships_asked(&mut app)[0].0.clone();
        app.apply_ship_answer(&ship, shipped(1, 5));
        assert_eq!(
            story(&mut app),
            [
                "started build the parser at spec",
                "spec Work 1 by dev",
                "tdd #1 Work 1 by dev",
                "tdd #2 Work 1 by kai",
                "tdd #1 Review 1 by rev",
                "tdd #2 Review 1 by rev",
                "verdict Pass",
                "verdict Pass",
                r#"integrated [1] Some((2, "src/app.rs")) None"#,
                "asked tdd Hold",
                "answered Yes",
                "integrated [1] None Some(Failed)",
                "asked tdd Hold",
                "answered Yes",
                "shipped #1",
                "test Work 1 by rev",
            ]
        );
    }

    #[test]
    fn a_pool_records_an_integration_whose_suite_passed_and_asks_nothing() {
        let mut app = ship_pool_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let asked = integration_asked(&mut app);
        story(&mut app);
        app.apply_worktree_answer(&asked[0].0, integrated(&[1, 2], None, Some(Ok(()))));
        assert_eq!(story(&mut app), ["integrated [1, 2] None Some(Passed)"]);
    }

    /// Each kind of question a pipeline asks, just opened, with how your N ends the pipeline
    /// (`None`: it goes on) and an app like it.
    type Question = (fn() -> App, fn() -> App, Phase, Option<Outcome>);
    const QUESTIONS: [Question; 9] = [
        (at_exited, gated_app, Phase::Exited, Some(Outcome::Failed)),
        (at_gate, gated_app, Phase::Gate, Some(Outcome::Stopped)),
        (at_hold, gated_app, Phase::Hold, Some(Outcome::Stopped)),
        (at_conflict, pool, Phase::Hold, Some(Outcome::Stopped)),
        (
            at_unlisted,
            ticket_app,
            Phase::Unlisted,
            Some(Outcome::Failed),
        ),
        (
            at_unlabelled,
            ticket_app,
            Phase::Unlabelled,
            Some(Outcome::Failed),
        ),
        (
            asked_about_two_of_three,
            ticket_app,
            Phase::Unlabelled,
            None,
        ),
        (
            at_unshipped_in_turn,
            ship_app,
            Phase::Unshipped,
            Some(Outcome::Failed),
        ),
        (
            at_unshipped_pool,
            ship_pool_app,
            Phase::Unshipped,
            Some(Outcome::Failed),
        ),
    ];

    fn pool() -> App {
        pool_app("")
    }

    fn gated_app() -> App {
        loop_app(r#"["security"]"#, "gate = true")
    }

    fn reviewed_with(reply: &str) -> App {
        let mut app = gated_app();
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", reply);
        app
    }

    fn at_gate() -> App {
        reviewed_with(PASS)
    }

    fn at_exited() -> App {
        let mut app = gated_app();
        command(&mut app, "/pipeline add login");
        let work = runs_asked(&mut app);
        reply_and_exit(&mut app, "dev", &work[0].2, "Done.");
        app
    }

    fn at_hold() -> App {
        reviewed_with("Unsure.")
    }

    fn at_conflict() -> App {
        let mut app = pool();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A"), ticket(2, "B")].into()));
        work_all(&mut app);
        let tag = integration_asked(&mut app)[0].0.clone();
        app.apply_worktree_answer(&tag, integrated(&[1], Some((2, "a.rs")), None));
        app
    }

    fn at_unlisted() -> App {
        let mut app = ticket_app();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Err("API rate limit exceeded".into()));
        app
    }

    fn at_unlabelled() -> App {
        let mut app = ticket_app();
        let list = up_to_tickets_of(&mut app, "#42");
        app.apply_ticket_list(&list, Ok(vec![unlabelled(42, "Fix the login")].into()));
        app
    }

    fn unshipped_from((mut app, tag): (App, String)) -> App {
        app.apply_ship_answer(&tag, unshipped(RATE_LIMIT));
        app
    }

    fn at_unshipped_in_turn() -> App {
        unshipped_from(shipping_in_turn())
    }

    fn at_unshipped_pool() -> App {
        unshipped_from(shipping_a_pool())
    }

    #[test]
    fn each_kind_of_question_is_recorded_as_asked_and_then_as_you_answered_it() {
        for (i, (asking, _, phase, after_no)) in QUESTIONS.into_iter().enumerate() {
            let asked = |app: &mut App| {
                let told = story(app);
                let last = told.last().unwrap();
                assert!(last.starts_with("asked "), "{i}: {told:?}");
                assert!(last.ends_with(&format!(" {phase:?}")), "{i}: {told:?}");
                assert!(
                    !told.iter().any(|t| t.starts_with("answered")),
                    "{i}: {told:?}"
                );
            };
            let mut app = asking();
            asked(&mut app);
            app.approve(true);
            let told = story(&mut app);
            assert_eq!(told[0], "answered Yes", "{i}");
            assert!(
                !told[1..].iter().any(|t| t.starts_with("a")),
                "{i}: {told:?}"
            );

            let mut app = asking();
            asked(&mut app);
            app.approve(false);
            let told = story(&mut app);
            assert_eq!(told[0], "answered No", "{i}");
            match after_no {
                Some(outcome) => assert_eq!(told[1..], [format!("ended {outcome:?}")], "{i}"),
                None => assert!(app.chain.is_some(), "{i}"),
            }

            let mut app = asking();
            asked(&mut app);
            command(&mut app, "/pipeline stop");
            assert_eq!(
                story(&mut app),
                ["answered Stopped", "ended Stopped"],
                "{i}"
            );
        }
    }

    #[test]
    fn a_restart_at_a_question_asks_it_again_in_the_same_pipeline() {
        for (i, (asking, new_app, phase, _)) in QUESTIONS.into_iter().enumerate() {
            let mut app = asking();
            let id = app.chain.as_ref().unwrap().id;
            let mut app = restarted(&mut app, new_app, &format!("asked-again-{i}"));
            assert_eq!(app.chain.as_ref().unwrap().id, id);
            let entries = app.take_pipeline_events();
            let ids: Vec<_> = entries.iter().map(|e| Some(e.pipeline)).collect();
            assert_eq!(ids, [id], "{i}: {entries:?}");
            assert!(
                matches!(&entries[0].event, Event::Asked { phase: p, .. } if *p == phase),
                "{i}: {entries:?}"
            );
        }
    }

    #[test]
    fn a_failed_or_stopped_pipeline_with_runs_out_ends_once_and_hears_no_more_of_them() {
        for (stop, outcome) in [(true, "ended Stopped"), (false, "ended Failed")] {
            let mut app = loop_app(r#"["security", "qa"]"#, "");
            command(&mut app, "/pipeline add login");
            step(&mut app, "dev", "Done.");
            let runs = runs_asked(&mut app);
            assert_eq!(runs.len(), 2);
            story(&mut app);
            if stop {
                command(&mut app, "/pipeline stop");
            } else {
                finish(&mut app, "sec", &runs[0].2, false, "no credit");
            }
            for (agent, _, tag) in &runs {
                finish(&mut app, agent, tag, true, PASS);
            }
            command(&mut app, "/pipeline stop");
            assert_eq!(story(&mut app), [outcome]);
        }
    }

    #[test]
    fn a_review_run_that_failed_in_a_pool_records_no_verdict() {
        let mut app = pool();
        let list = up_to_tickets(&mut app);
        app.apply_ticket_list(&list, Ok(vec![ticket(1, "A")].into()));
        ready_all(&mut app);
        step(&mut app, "dev", "Done.");
        story(&mut app);
        let review = runs_asked(&mut app)[0].2.clone();
        finish(&mut app, "rev", &review, false, "no credit");
        assert_eq!(story(&mut app), ["asked tdd Hold"]);
    }

    #[test]
    fn a_run_waiting_for_its_worktree_is_recorded_once_it_is_handed_over() {
        use crate::worktrees::{Failure, WorktreeAnswer};
        let waiting = || {
            let mut app = worktree_app();
            let list = up_to_tickets(&mut app);
            app.apply_ticket_list(&list, Ok(vec![ticket(9, "Fix login")].into()));
            assert_eq!(run_tags(&mut app).len(), 1, "only the spec stage's");
            let tag = worktrees_asked(&mut app)[0].0.clone();
            (app, tag)
        };
        // Its slot's port is taken: it goes on waiting, on the next slot.
        let (mut app, tag) = waiting();
        let busy = WorktreeAnswer::Ready(Err(Failure::PortBusy(3000)));
        app.apply_worktree_answer(&tag, busy);
        assert_eq!(story(&mut app), Vec::<String>::new());
        ready_all(&mut app);
        let handed_over = runs_asked(&mut app);
        assert_eq!(run_tags(&mut app), [handed_over[0].2.clone()]);

        let (mut app, tag) = waiting();
        let failed = WorktreeAnswer::Ready(Err(Failure::Error("make: no rule".into())));
        app.apply_worktree_answer(&tag, failed);
        assert_eq!(story(&mut app), ["ended Failed"]);
    }

    #[test]
    fn a_restart_goes_on_with_the_same_pipeline_under_new_run_tags() {
        let mut app = gated_app();
        app.set_unix_time(5_000);
        command(&mut app, "/pipeline add login");
        step(&mut app, "dev", "Done.");
        let before = run_tags(&mut app);
        assert_eq!(before, ["pipeline:5000:0:1", "pipeline:5000:0:2"]);
        let mut app = restarted(&mut app, gated_app, "same-pipeline");
        let entries = app.pipeline_events.clone();
        assert!(entries.iter().all(|e| e.pipeline == 5_000), "{entries:?}");
        assert_eq!(run_tags(&mut app), ["pipeline:5000:0:3"]);

        // Restarted with the clock set back: the next pipeline is still another one.
        command(&mut app, "/pipeline stop");
        app.set_unix_time(4_000);
        command(&mut app, "/pipeline again");
        assert_eq!(run_tags(&mut app), ["pipeline:5001:0:1"]);
    }

    #[test]
    fn pipelines_of_one_session_never_share_an_id_whatever_the_clock_does() {
        let mut app = gated_app();
        let ids = [7_000, 7_000, 3_000, 7_001, 9_000].map(|now| {
            app.set_unix_time(now);
            command(&mut app, "/pipeline add login");
            command(&mut app, "/pipeline stop");
            app.take_pipeline_events()[0].pipeline
        });
        assert_eq!(ids, [7_000, 7_001, 7_002, 7_003, 9_000]);
    }

    #[test]
    fn a_pipeline_saved_by_an_older_version_goes_on_unrecorded() {
        let saved = r#"{"v":3,"input":"add login","stage":0,"phase":"main","outputs":[],
            "waiting":[{"tag":"pipeline:0:1","agent":"dev","prompt":"Go.","kind":"work"}],
            "serial":1}"#;
        let dir = std::env::temp_dir().join(format!("hakoniwa-no-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pipeline.json");
        std::fs::write(&path, saved).unwrap();
        let old = crate::pipeline::load(&path).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);

        let mut app = gated_app();
        app.resume_pipeline(old);
        step(&mut app, "dev", "Done.");
        step(&mut app, "sec", PASS);
        app.approve(true);
        step(&mut app, "qa", "Works.");
        assert!(app.last_log().contains("done: all 2 stages finished"));
        assert_eq!(story(&mut app), Vec::<String>::new());
    }
}
