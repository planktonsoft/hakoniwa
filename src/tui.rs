//! The running office: the shell around the pure [`App`].
//!
//! Each frame, [`Office`] gives the app what happened outside (agents' events, the answers
//! of the background [`Workers`], keys) and carries out what the app asks for. [`Screen`]
//! is the terminal it is drawn on.

use std::{
    error::Error,
    io::{self, Stdout, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use crossterm::{
    cursor::Show,
    event::{self, DisableMouseCapture, EnableMouseCapture, Event},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use ratatui_image::picker::Picker;

use crate::{
    allow::AllowFile,
    app::{AgentAction, App, RunAction, TicketAction, WorktreeAction},
    config::{self, ConfigError, StudioConfig},
    demo::Demo,
    diff::DiffWorker,
    dispatch::{self, Dispatcher, Resume, RunCap, RunPaths},
    events::{EventTailer, StudioEvent, WireDecision, append_decision},
    forge::Forge,
    gate,
    keys::{self, Effect},
    metrics::{self, MetricsLog},
    notify, pipeline, plain_lines,
    plans::{self, Keeper},
    ship::{Shipper, Tools},
    skills::SkillIndex,
    studio_renderer::{self, IsometricStudioRenderer},
    tickets::Lister,
    ui::{self, UiHitTargets},
    worktrees::Worktrees,
};

/// How often the TUI looks for skills again.
const SKILL_RESCAN: Duration = Duration::from_secs(15);
/// How often it says that it is running (see [`gate::ALIVE_FOR`]).
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How long the first frame waits for the terminal to say what it can draw. Most answer well
/// within this, and don't get a picture first that changes at once.
const QUICK_ANSWER: Duration = Duration::from_millis(150);
/// How long a frame waits for a key, or for that answer.
const FRAME: Duration = Duration::from_millis(33);

pub struct Options {
    pub cfg: StudioConfig,
    pub rules: Option<AllowFile>,
    pub replay: bool,
    /// Its story stands in for the events file, and nothing is written: no decisions, no
    /// heartbeat, no pipeline state or log, and no agent runs.
    pub demo: Option<Demo>,
}

/// Runs the office until you quit.
pub fn run(opts: Options) -> Result<(), Box<dyn Error>> {
    let paths = RunPaths::from_config(&opts.cfg)?;
    let mut office = Office::open(opts, paths);
    let screen = Screen::open(&office.workers.cfg);
    let result = screen.and_then(|mut screen| office.run(&mut screen));
    // Also when the screen didn't open: it may have got halfway.
    office.close();
    give_terminal_back();
    Ok(result?)
}

/// Something done every `gap`.
struct Every {
    gap: Duration,
    last: Option<Instant>,
}

impl Every {
    /// Whether it is time again. If so, the next gap starts.
    fn due(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) >= self.gap);
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// Where the agents' events come from.
enum Source {
    Live(Live),
    Demo(Demo),
}

/// The files the office shares with agents and with its next start.
struct Live {
    tailer: EventTailer,
    decisions_file: PathBuf,
    /// Tells `hakoniwa gate` / `hook --gate` that someone can answer approval requests.
    alive_file: PathBuf,
    beat: Every,
    chain_file: PathBuf,
    /// `None` for a replay, which records no pipeline.
    metrics: Option<MetricsLog>,
    /// The events file, which plain lines are saved next to. `None` for a replay, which saves
    /// none.
    plain_lines: Option<PathBuf>,
}

impl Live {
    fn new(cfg: &StudioConfig, replay: bool) -> Self {
        Self {
            tailer: EventTailer::new(cfg.events_file.clone(), replay),
            decisions_file: cfg.decisions_file.clone(),
            alive_file: gate::alive_file(&cfg.events_file),
            beat: Every {
                gap: HEARTBEAT,
                last: None,
            },
            chain_file: pipeline::state_file(&cfg.events_file),
            metrics: (!replay).then(|| MetricsLog::new(&cfg.events_file)),
            plain_lines: (!replay).then(|| cfg.events_file.clone()),
        }
    }

    fn poll(&mut self, now: Instant) -> Vec<Result<StudioEvent, ConfigError>> {
        if self.beat.due(now) {
            // Without it `hakoniwa gate` answers "no answer", and says why.
            let _ = gate::mark_alive(&self.alive_file);
        }
        self.tailer.poll()
    }
}

impl Source {
    fn poll(&mut self, now: Instant) -> Vec<Result<StudioEvent, ConfigError>> {
        match self {
            Self::Live(live) => live.poll(now),
            Self::Demo(demo) => demo.poll(now).into_iter().map(Ok).collect(),
        }
    }

    fn live(&self) -> Option<&Live> {
        match self {
            Self::Live(live) => Some(live),
            Self::Demo(_) => None,
        }
    }

    fn metrics(&mut self) -> Option<&mut MetricsLog> {
        match self {
            Self::Live(live) => live.metrics.as_mut(),
            Self::Demo(_) => None,
        }
    }
}

/// Tells `app` the forge of the project's `origin`.
fn learn_forge(app: &mut App, project: &Path) {
    match Forge::of_project(&Tools::from_env().git, project) {
        Ok(forge) => app.set_forge(forge),
        // Without git, or with a repository it can't read, the office still opens.
        Err(e) => app.push_log(format!(
            "[warn] couldn't read origin's URL, so taking the project to be on GitHub: {e}"
        )),
    }
}

struct Office {
    app: App,
    source: Source,
    workers: Workers,
    home: Option<PathBuf>,
    /// Skills are looked for again now and then, so one added meanwhile shows up.
    skill_scan: Every,
}

impl Office {
    fn open(opts: Options, paths: RunPaths) -> Self {
        let mut app = App::from_config(&opts.cfg);
        app.set_project_dir(paths.project.clone());
        app.home_dir = paths.home.clone();
        app.load_allow_rules(opts.rules);
        app.skills = SkillIndex::discover(&paths.project, paths.home.as_deref());
        let source = match opts.demo {
            Some(demo) => Source::Demo(demo),
            None => {
                if opts.cfg.forge.is_none() {
                    learn_forge(&mut app, &paths.project);
                }
                Source::Live(Live::new(&opts.cfg, opts.replay))
            }
        };
        let mut office = Self {
            app,
            source,
            home: paths.home.clone(),
            workers: Workers::new(opts.cfg, paths),
            skill_scan: Every {
                gap: SKILL_RESCAN,
                last: Some(Instant::now()),
            },
        };
        office.resume_chain();
        office
    }

    /// A `/pipeline` chain running when Hakoniwa last stopped picks up where it was.
    fn resume_chain(&mut self) {
        let Some(live) = self.source.live() else {
            let hint = "[demo] A scripted story; Y/N answers the approval, q quits";
            return self.app.push_log(hint.to_string());
        };
        match pipeline::load(&live.chain_file) {
            Ok(Some(state)) => self.app.resume_pipeline(state),
            Ok(None) => {}
            Err(e) => self.app.push_log(format!("[warn] {e}")),
        }
    }

    fn run(&mut self, screen: &mut Screen) -> io::Result<()> {
        self.learn_graphics(screen)?;
        // Only now: the terminal's answer comes in where keys and the mouse do.
        screen.listen()?;
        while !self.app.should_quit {
            self.frame(screen)?;
        }
        Ok(())
    }

    /// Waits for the terminal to say what it can draw. If that takes long, the office is
    /// shown, and says that it is there, meanwhile.
    fn learn_graphics(&mut self, screen: &mut Screen) -> io::Result<()> {
        let Some(answer) = ask_terminal() else {
            return Ok(());
        };
        let mut heard = answer.recv_timeout(QUICK_ANSWER);
        while matches!(heard, Err(RecvTimeoutError::Timeout)) {
            self.take_events(Instant::now());
            screen.draw(&self.app)?;
            self.app.on_tick();
            heard = answer.recv_timeout(FRAME);
        }
        // An asker that stopped without a word knows no more than one that couldn't ask.
        screen.renderer.use_terminal(heard.ok().flatten());
        Ok(())
    }

    fn frame(&mut self, screen: &mut Screen) -> io::Result<()> {
        self.catch_up(Instant::now());
        screen.notify(&self.notifications());
        let hits = screen.draw(&self.app)?;
        self.app.place_list(hits.list_start, hits.list_end);
        if let Some(event) = screen.next_event()? {
            self.handle(&event, &hits, || screen.renderer.cycle_protocol());
        }
        self.app.on_tick();
        Ok(())
    }

    /// Takes in what happened outside since the last frame, and starts what the app wants.
    fn catch_up(&mut self, now: Instant) {
        if self.skill_scan.due(now) {
            let project = &self.workers.project;
            self.app.skills = SkillIndex::discover(project, self.home.as_deref());
        }
        self.take_events(now);
        self.start_work();
        self.workers.report_to(&mut self.app);
        self.workers.exchange_diffs(&mut self.app);
        self.log_pipeline_events();
        self.save_plain_lines();
        self.save_chain();
    }

    fn take_events(&mut self, now: Instant) {
        for item in self.source.poll(now) {
            match item {
                Ok(event) => {
                    let decision = self.app.apply_event(event);
                    self.record(decision);
                }
                Err(e) => self.app.push_log(format!("[warn] {e}")),
            }
        }
    }

    fn start_work(&mut self) {
        for action in self.app.take_run_actions() {
            let problem = match self.source {
                Source::Live(_) => self.workers.carry_out(action),
                Source::Demo(_) => Some("[demo] Agents don't run in the demo".to_string()),
            };
            if let Some(line) = problem {
                self.app.push_log(line);
            }
        }
    }

    /// Hands an answer to the agent that waits for it.
    fn record(&mut self, decision: Option<WireDecision>) {
        if let (Some(live), Some(decision)) = (self.source.live(), decision)
            && let Err(e) = append_decision(&live.decisions_file, &decision)
        {
            self.app.push_log(format!("[warn] {e}"));
        }
    }

    /// Writes what happened in pipelines to `metrics.jsonl`.
    fn log_pipeline_events(&mut self) {
        let entries = self.app.take_pipeline_events();
        let log = self.source.metrics();
        if let Some(e) = log.and_then(|log| log.append(entries, metrics::unix_ms())) {
            self.app.push_log(format!("[warn] {e}"));
        }
    }

    /// Writes the plain lines you typed to `matched.jsonl` and `unmatched.jsonl`.
    fn save_plain_lines(&mut self) {
        // Taken also when nothing is saved, so that they don't pile up.
        let lines = self.app.take_plain_lines();
        let live = self.source.live();
        let Some(events_file) = live.and_then(|live| live.plain_lines.as_deref()) else {
            return;
        };
        for line in &lines {
            if let Err(e) = plain_lines::append(events_file, line, metrics::unix_ms()) {
                self.app.push_log(format!("[warn] {e}"));
            }
        }
    }

    fn save_chain(&mut self) {
        if let (Some(state), Some(live)) = (self.app.take_chain_change(), self.source.live())
            && let Err(e) = pipeline::save(&live.chain_file, state.as_ref())
        {
            self.app.push_log(format!("[warn] {e}"));
        }
    }

    /// The desktop notifications to send. The demo's are dropped.
    fn notifications(&mut self) -> Vec<String> {
        let notes = self.app.take_notifications();
        self.source.live().map_or_else(Vec::new, |_| notes)
    }

    fn handle(&mut self, event: &Event, hits: &UiHitTargets, mut next_protocol: impl FnMut()) {
        // Before the key: it may start a pipeline, whose id is the time.
        self.app.set_unix_time(metrics::unix_ms());
        for effect in keys::handle(&mut self.app, event, hits) {
            match effect {
                Effect::Record(decision) => self.record(Some(decision)),
                Effect::NextProtocol => next_protocol(),
            }
        }
    }

    fn close(&mut self) {
        if let Some(live) = self.source.live() {
            gate::clear_alive(&live.alive_file);
        }
        self.workers.dispatcher.shutdown();
    }
}

/// What works in the background: agent runs, git, and the forge.
struct Workers {
    cfg: StudioConfig,
    project: PathBuf,
    dispatcher: Dispatcher,
    lister: Lister,
    plans: Keeper,
    shipper: Shipper,
    worktrees: Worktrees,
    diffs: DiffWorker,
}

impl Workers {
    fn new(cfg: StudioConfig, paths: RunPaths) -> Self {
        // One cap for every run at once: agent runs, and setup and teardown commands.
        let cap = RunCap::new(
            cfg.max_parallel_runs
                .unwrap_or_else(config::default_run_cap),
        );
        let project = paths.project.clone();
        Self {
            dispatcher: Dispatcher::new(paths, true).with_cap(cap.clone()),
            lister: Lister::new(Tools::from_env(), project.clone()),
            plans: Keeper::new(),
            shipper: Shipper::new(Tools::from_env()),
            worktrees: Worktrees::with_cap(Tools::from_env(), Some(cap)),
            diffs: DiffWorker::new(),
            cfg,
            project,
        }
    }

    /// Starts `action`. Returns a line for the log when there was nothing to do.
    fn carry_out(&mut self, action: RunAction) -> Option<String> {
        match action {
            RunAction::Agent(action) => return self.run_agent(action),
            RunAction::Ticket(action) => self.work_on_ticket(action),
            RunAction::Worktree(action) => self.work_on_worktree(action),
            RunAction::CancelWorktree { tag } => self.worktrees.cancel(tag),
        }
        None
    }

    fn run_agent(&mut self, action: AgentAction) -> Option<String> {
        match action {
            AgentAction::Run {
                agent,
                prompt,
                resume,
                tag,
                folder,
                env,
            } => {
                let resume = if resume { Resume::Last } else { Resume::New };
                let mut spec = dispatch::spec_for(&self.cfg, &agent, prompt, resume);
                spec.tag = tag;
                spec.folder = folder;
                spec.env = env;
                self.dispatcher.submit(spec);
                None
            }
            AgentAction::Cancel { agent } => {
                let cancelled = self.dispatcher.cancel(&agent);
                (!cancelled).then(|| format!("[{agent}] nothing to cancel"))
            }
            AgentAction::CancelRun { tag } => {
                self.dispatcher.cancel_tag(&tag);
                None
            }
        }
    }

    /// Lists ticket files when there is a `local` query, or else issues.
    fn list_tickets(
        &self,
        tag: String,
        forge: Forge,
        named: std::collections::BTreeSet<u64>,
        local: Option<plans::Query>,
    ) {
        match local {
            Some(query) => self.lister.request_local(tag, query),
            None => self.lister.request(tag, forge, named),
        }
    }

    fn work_on_ticket(&self, action: TicketAction) {
        let folder_of = |agent: &str| dispatch::agent_folder(&self.cfg, &self.project, agent);
        match action {
            TicketAction::List {
                tag,
                forge,
                named,
                local,
            } => self.list_tickets(tag, forge, named, local),
            TicketAction::ReadyPlans { tag, project, dir } => self.plans.request(tag, project, dir),
            TicketAction::Prepare { tag, agent } => self.shipper.prepare(tag, folder_of(&agent)),
            TicketAction::Ship {
                tag,
                agent,
                request,
                folder,
            } => {
                let folder = folder.map_or_else(|| folder_of(&agent), Ok);
                self.shipper.ship(tag, folder, request)
            }
        }
    }

    fn work_on_worktree(&self, action: WorktreeAction) {
        match action {
            WorktreeAction::Prepare { tag, request } => self.worktrees.ensure(tag, request),
            WorktreeAction::Integrate { tag, request } => self.worktrees.integrate(tag, request),
            WorktreeAction::Remove { tag, removal } => self.worktrees.remove(tag, removal),
            WorktreeAction::Clean { tag, request } => self.worktrees.clean(tag, request),
        }
    }

    /// Gives the app the answers that came back since the last call.
    fn report_to(&mut self, app: &mut App) {
        for update in self.dispatcher.poll() {
            app.apply_run_update(&update);
        }
        self.report_tickets(app);
        for (tag, answer) in self.shipper.poll() {
            app.apply_ship_answer(&tag, answer);
        }
        for (tag, answer) in self.worktrees.poll() {
            app.apply_worktree_answer(&tag, answer);
        }
        let status = app.agents.iter().map(|a| self.dispatcher.status(&a.id));
        app.run_status = status.collect();
    }

    /// Gives the app the ticket lists and plans' folders that are ready.
    fn report_tickets(&self, app: &mut App) {
        for (tag, list) in self.lister.poll() {
            app.apply_ticket_list(&tag, list);
        }
        for (tag, answer) in self.plans.poll() {
            app.apply_plans_ready(&tag, answer);
        }
    }

    fn exchange_diffs(&self, app: &mut App) {
        for path in app.take_diff_requests() {
            self.diffs.request(path);
        }
        for result in self.diffs.poll() {
            app.apply_diff_result(result);
        }
    }
}

/// Asks the terminal in the background what it can draw. `None` when that isn't needed.
fn ask_terminal() -> Option<mpsc::Receiver<Option<Picker>>> {
    let graphics = std::env::var("HAKONIWA_GRAPHICS").unwrap_or_default();
    studio_renderer::needs_query(&graphics).then(|| {
        let (tx, answer) = mpsc::channel();
        thread::spawn(move || tx.send(Picker::from_query_stdio().ok()));
        answer
    })
}

struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    renderer: IsometricStudioRenderer,
    /// How to send a desktop notification.
    notify: notify::Terminal,
}

impl Screen {
    fn open(cfg: &StudioConfig) -> io::Result<Self> {
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        Ok(Self {
            terminal: Terminal::new(CrosstermBackend::new(stdout))?,
            renderer: IsometricStudioRenderer::from_config(cfg),
            notify: notify::Terminal::from_tmux_env(std::env::var_os("TMUX").as_deref()),
        })
    }

    /// Lets keys and the mouse in.
    fn listen(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        execute!(self.terminal.backend_mut(), EnableMouseCapture)
    }

    fn draw(&mut self, app: &App) -> io::Result<UiHitTargets> {
        let mut hits = UiHitTargets::default();
        self.terminal
            .draw(|f| hits = ui::draw_with_hits(f, app, &mut self.renderer))?;
        Ok(hits)
    }

    fn next_event(&self) -> io::Result<Option<Event>> {
        if !event::poll(FRAME)? {
            return Ok(None);
        }
        event::read().map(Some)
    }

    fn notify(&mut self, notes: &[String]) {
        for note in notes {
            write_notification(self.terminal.backend_mut(), note, self.notify);
        }
    }
}

/// What fails here can't be shown any more.
fn give_terminal_back() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        Show
    );
}

/// Writes a desktop notification and a bell, wrapped for tmux when inside it.
fn write_notification(out: &mut impl Write, msg: &str, terminal: notify::Terminal) {
    if let Some(bytes) = notify::notification_bytes(msg, terminal) {
        // A notification that can't be written isn't worth stopping the office for.
        let _ = write!(out, "{bytes}");
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::Overlay,
        ship::{Afterwards, ShipRequest},
        worktrees::{Base, CleanRequest, IntegrateRequest, Removal, WorktreeRequest},
    };
    use crossterm::event::KeyCode;
    use std::{collections::BTreeSet, fs};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hakoniwa-tui-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open(dir: &Path, demo: Option<Demo>) -> Office {
        let cfg = StudioConfig {
            events_file: dir.join("state/events.jsonl"),
            decisions_file: dir.join("state/decisions.jsonl"),
            ..StudioConfig::default()
        };
        open_with(cfg, dir, true, demo)
    }

    /// An office that isn't a replay, with this events file.
    fn open_live(events_file: &Path) -> Office {
        let dir = events_file.parent().unwrap();
        let cfg = StudioConfig {
            events_file: events_file.to_path_buf(),
            decisions_file: dir.join("decisions.jsonl"),
            ..StudioConfig::default()
        };
        open_with(cfg, dir, false, None)
    }

    fn open_with(cfg: StudioConfig, dir: &Path, replay: bool, demo: Option<Demo>) -> Office {
        let paths = RunPaths {
            project: dir.to_path_buf(),
            home: Some(dir.join("home")),
            ..RunPaths::from_config(&cfg).unwrap()
        };
        let opts = Options {
            cfg,
            rules: None,
            replay,
            demo,
        };
        Office::open(opts, paths)
    }

    /// Returns how often it asked for the next graphics protocol.
    fn press(office: &mut Office, code: KeyCode) -> usize {
        let mut asked = 0;
        let event = Event::Key(code.into());
        office.handle(&event, &UiHitTargets::default(), || asked += 1);
        asked
    }

    fn submit(office: &mut Office, command: &str) {
        for c in command.chars() {
            press(office, KeyCode::Char(c));
        }
        press(office, KeyCode::Enter);
    }

    /// Has the office take in a plain line. Only a `/` opens the prompt bar by itself.
    fn say(office: &mut Office, line: &str) {
        press(office, KeyCode::Esc);
        press(office, KeyCode::Enter);
        submit(office, line);
        office.catch_up(Instant::now());
    }

    fn logged(office: &Office, text: &str) -> bool {
        office.app.logs.iter().any(|l| l.text.contains(text))
    }

    /// Runs frames until `done`, which the background workers bring about.
    fn wait_until(office: &mut Office, done: impl Fn(&Office) -> bool) {
        let start = Instant::now();
        while !done(office) {
            assert!(start.elapsed() < Duration::from_secs(20), "nothing came");
            office.catch_up(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn something_is_due_at_once_and_then_after_each_gap() {
        let start = Instant::now();
        let mut every = Every {
            gap: Duration::from_secs(2),
            last: None,
        };
        let due: Vec<bool> = [0, 1, 2, 3, 4]
            .map(|s| every.due(start + Duration::from_secs(s)))
            .to_vec();
        assert_eq!(due, [true, false, true, false, true]);
    }

    #[test]
    fn the_app_learns_the_folders_that_pull_requests_hide() {
        let dir = temp_dir("folders");
        let office = open(&dir, None);
        assert_eq!(office.app.home_dir, Some(dir.join("home")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_gate_is_answered_in_the_decisions_file_while_the_heartbeat_is_there() {
        let dir = temp_dir("gate");
        fs::create_dir_all(dir.join("state")).unwrap();
        let ask = r#"{"v":1,"agent":"dev","request_id":"r1","approval":"Deploy"}"#;
        fs::write(dir.join("state/events.jsonl"), format!("not json\n{ask}\n")).unwrap();
        let mut office = open(&dir, None);
        office.catch_up(Instant::now());
        assert!(logged(&office, "[warn]"), "the bad line is reported");
        assert!(gate::is_alive(&dir.join("state/tui.alive")));

        press(&mut office, KeyCode::Char('y'));
        let decisions = fs::read_to_string(dir.join("state/decisions.jsonl")).unwrap();
        let answer: serde_json::Value = serde_json::from_str(decisions.trim()).unwrap();
        assert_eq!(answer["request_id"], "r1");
        assert_eq!(answer["accepted"], true);
        assert!(!office.notifications().is_empty());

        office.close();
        assert!(!dir.join("state/tui.alive").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_cant_be_written_is_a_warning() {
        let dir = temp_dir("unwritable");
        let mut office = open(&dir, None);
        // A file where the folder should be.
        fs::write(dir.join("state"), "").unwrap();
        office.record(Some(WireDecision {
            v: 1,
            accepted: true,
            summary: "Deploy".into(),
            branch: "-".into(),
            request_id: None,
            always: None,
            rule: None,
        }));
        assert!(logged(&office, "[warn]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_demo_plays_without_writing_or_running_anything() {
        let dir = temp_dir("demo");
        let start = Instant::now();
        let mut office = open(&dir, Some(Demo::new(start)));
        assert!(logged(&office, "[demo] A scripted story"));
        for second in 0..60 {
            office.catch_up(start + Duration::from_secs(second));
            press(&mut office, KeyCode::Char('y'));
            press(&mut office, KeyCode::Esc);
            assert!(office.notifications().is_empty());
        }
        let agent = office.app.agents[0].id.clone();
        submit(&mut office, &format!("/run @{agent} hello"));
        office.catch_up(start);
        for agent in &mut office.app.agents {
            agent.harness = Some(crate::config::Harness::Claude);
        }
        submit(&mut office, "/pipeline Build it");
        assert!(office.app.chain.is_some());
        office.catch_up(start);
        for line in ["pipeline status", "nice office"] {
            say(&mut office, line);
        }
        assert!(logged(&office, "> pipeline status → /pipeline"));
        assert!(logged(&office, "Not understood."));
        assert!(logged(&office, "[demo] Agents don't run in the demo"));
        office.close();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// What the log says after `/pipeline` on a stage that works issues, and the forge they are
    /// asked of, in an office opened with `studio` in `[studio]`, where `origin` is as given.
    fn pipeline_on(studio: &str, origin: Option<&str>) -> (Vec<String>, Forge) {
        let dir = temp_dir("forge");
        let git = |args: &[&str]| crate::ship::run(Path::new("git"), &dir, args).unwrap();
        git(&["init", "-q"]);
        if let Some(url) = origin {
            git(&["remote", "add", "origin", url]);
        }
        let toml = format!(
            "[studio]\n{studio}\n[[agents]]\nid = \"dev\"\nharness = \"claude\"\n\
             [[pipeline]]\nname = \"tdd\"\nrole = \"dev\"\nper_ticket = true\n"
        );
        let mut cfg = StudioConfig::parse_toml(&toml).unwrap();
        cfg.events_file = dir.join("state/events.jsonl");
        let mut office = open_with(cfg, &dir, false, None);
        submit(&mut office, "/pipeline go");
        // Dropped, not carried out: a test must not start the real `gh`.
        let asked = office
            .app
            .take_run_actions()
            .into_iter()
            .find_map(|a| match a {
                RunAction::Ticket(TicketAction::List { forge, .. }) => Some(forge),
                _ => None,
            });
        let _ = fs::remove_dir_all(&dir);
        let logs = office.app.logs.iter().map(|l| l.text.clone()).collect();
        (logs, asked.expect("no issues asked for"))
    }

    #[test]
    fn the_forge_is_the_configured_one_or_else_that_of_origin() {
        let gitlab = Some("git@gitlab.example.org:o/r.git");
        let github = Some("https://github.com/o/r.git");
        for (studio, origin, forge) in [
            ("", gitlab, Forge::Gitlab),
            ("", github, Forge::Github),
            ("", None, Forge::Github),
            ("forge = \"github\"", gitlab, Forge::Github),
            ("forge = \"gitlab\"", github, Forge::Gitlab),
            ("forge = \"gitlab\"", None, Forge::Gitlab),
        ] {
            let (logs, asked) = pipeline_on(studio, origin);
            assert_eq!(asked, forge, "{studio} {origin:?}: {logs:?}");
            assert!(!logs.iter().any(|l| l.contains("[warn]")), "{logs:?}");
        }
    }

    #[test]
    fn an_origin_that_cant_be_read_is_a_warning() {
        let dir = temp_dir("no-origin");
        fs::create_dir_all(dir.join(".git")).unwrap();
        // A repository git refuses to read.
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::create_dir_all(dir.join(".git/refs")).unwrap();
        fs::write(dir.join(".git/config"), "[core\n").unwrap();
        let office = open(&dir, None);
        assert!(logged(
            &office,
            "[warn] couldn't read origin's URL, so taking the project to be on GitHub: git ls-remote failed:"
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chain_goes_on_after_a_restart_and_a_broken_one_is_reported() {
        let dir = temp_dir("chain");
        let file = dir.join("state/pipeline.json");
        let mut office = open(&dir, None);
        for agent in &mut office.app.agents {
            agent.harness = Some(crate::config::Harness::Claude);
        }
        submit(&mut office, "/pipeline Build it");
        // Dropped, not carried out: a test must not start a real agent.
        assert!(!office.app.take_run_actions().is_empty());
        office.save_chain();
        office.close();
        assert!(logged(&open(&dir, None), "resuming at"));

        fs::write(&file, "{").unwrap();
        assert!(logged(&open(&dir, None), "[warn]"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// An office whose pipeline runs on the fake harness: a reviewed stage with a gate, then
    /// a plain one.
    fn open_with_fake_harness(dir: &Path, replay: bool) -> Office {
        let toml = r#"
[[agents]]
id = "dev"
harness = "claude"

[[agents]]
id = "sec"
harness = "claude"

[[pipeline]]
name = "spec"
role = "dev"
reviewers = ["sec"]
gate = true

[[pipeline]]
name = "build"
role = "dev"
"#;
        let paths = dispatch::tests::paths(dir);
        let mut cfg = StudioConfig::parse_toml(toml).unwrap();
        cfg.events_file = paths.events.clone();
        cfg.decisions_file = paths.decisions.clone();
        let opts = Options {
            cfg,
            rules: None,
            replay,
            demo: None,
        };
        Office::open(opts, paths)
    }

    /// Answers `Y` to everything until the pipeline ends.
    fn go_through(office: &mut Office) {
        while office.app.chain.is_some() {
            wait_until(office, |o| {
                o.app.chain.is_none() || o.app.current_approval().is_some()
            });
            office.app.approve(true);
        }
        office.catch_up(Instant::now());
    }

    fn json_lines(path: &Path) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(path).unwrap_or_default();
        let lines = text.lines().map(serde_json::from_str);
        lines.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn every_run_of_a_pipeline_is_in_its_log_under_the_tag_it_has_in_the_runs_log() {
        let dir = temp_dir("metrics");
        let runs_log = dir.join(".hakoniwa/runs.jsonl");
        let before = metrics::unix_ms();
        let mut office = open_with_fake_harness(&dir, false);
        submit(&mut office, "/pipeline fix login");
        go_through(&mut office);
        // Stopped with a run out, which reports back after its pipeline is gone.
        submit(&mut office, "/pipeline slow work");
        wait_until(&mut office, |o| o.app.run_status.contains(&(true, 0)));
        submit(&mut office, "/pipeline stop");
        wait_until(&mut office, |_| json_lines(&runs_log).len() == 4);
        office.close();
        let after = metrics::unix_ms();

        let events = json_lines(&dir.join(".hakoniwa/metrics.jsonl"));
        let of_kind = |kind: &'static str| events.iter().filter(move |e| e["kind"] == kind);
        let recorded: BTreeSet<String> = of_kind("run").map(|e| e["tag"].to_string()).collect();
        let runs = json_lines(&runs_log);
        let ran: Vec<String> = runs.iter().map(|r| r["tag"].to_string()).collect();
        assert_eq!(ran.len(), 4, "{ran:?}");
        assert!(ran.iter().all(|tag| recorded.contains(tag)), "{ran:?}");
        let outcomes: Vec<_> = of_kind("ended").map(|e| &e["outcome"]).collect();
        assert_eq!(outcomes, ["completed", "stopped"]);
        let ids: Vec<u64> = of_kind("started")
            .map(|e| e["pipeline"].as_u64().unwrap())
            .collect();
        assert!(before <= ids[0] && ids[0] < ids[1] && ids[1] <= after);
        for e in &events {
            let at = e["at_ms"].as_u64().unwrap();
            assert!((before..=after).contains(&at), "{e}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pipeline_whose_log_cant_be_written_ends_as_ever_and_you_are_told_once() {
        let dir = temp_dir("no-metrics");
        // A folder where the file should be.
        fs::create_dir_all(dir.join(".hakoniwa/metrics.jsonl")).unwrap();
        let mut office = open_with_fake_harness(&dir, false);
        for _ in 0..2 {
            submit(&mut office, "/pipeline fix login");
            go_through(&mut office);
            assert!(office.app.last_log().contains("done: all 2 stages"));
        }
        let warnings: Vec<_> = office
            .app
            .logs
            .iter()
            .filter(|l| l.text.contains("metrics.jsonl"))
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].text.starts_with("[warn] "));
        let cause = fs::write(dir.join(".hakoniwa/metrics.jsonl"), "").unwrap_err();
        assert!(warnings[0].text.contains(&cause.to_string()));
        office.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_lines_are_added_to_the_files_next_to_the_events_file() {
        let dir = temp_dir("plain-lines");
        let events_file = dir.join("elsewhere/my-events.jsonl");
        let before = metrics::unix_ms();
        // Two sessions: the second leaves the lines of the first.
        for lines in [["show diff", "shwo diff"], ["show me the diff", "nice"]] {
            let mut office = open_live(&events_file);
            for line in lines {
                say(&mut office, line);
            }
            assert!(!logged(&office, "[warn] failed"));
            office.close();
        }
        let after = metrics::unix_ms();
        // Without the time, which only has to be that of the test.
        let saved = |name: &str| -> Vec<serde_json::Value> {
            let mut lines = json_lines(&dir.join("elsewhere").join(name));
            for line in &mut lines {
                let at = line.as_object_mut().unwrap().remove("at_ms").unwrap();
                assert!((before..=after).contains(&at.as_u64().unwrap()));
            }
            lines
        };
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(
            saved("matched.jsonl"),
            [json(r#"{"v":1,"phrase":"show diff"}"#)]
        );
        assert_eq!(
            saved("unmatched.jsonl"),
            [
                json(r#"{"v":1,"line":"shwo diff","reason":"no phrase","commands":["/diff"]}"#),
                json(r#"{"v":1,"line":"show me the diff","reason":"unknown agent"}"#),
                json(r#"{"v":1,"line":"nice","reason":"no phrase"}"#),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_line_that_cant_be_saved_is_a_warning_and_does_what_it_does() {
        for (name, line, said) in [
            (
                "matched.jsonl",
                "pipeline status",
                "> pipeline status → /pipeline",
            ),
            ("unmatched.jsonl", "shwo diff", "Did you mean /diff?"),
        ] {
            let dir = temp_dir(&format!("no-{name}"));
            // A folder where the file should be.
            let file = dir.join(name);
            fs::create_dir_all(&file).unwrap();
            let mut office = open_live(&dir.join("events.jsonl"));
            say(&mut office, line);
            assert!(logged(&office, said), "{name}");
            let warning = office.app.last_log();
            assert!(warning.starts_with("[warn] "), "{warning}");
            assert!(warning.contains(&file.display().to_string()), "{warning}");
            let cause = fs::write(&file, "").unwrap_err().to_string();
            assert!(warning.contains(&cause), "{warning}");
            office.close();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_replay_saves_no_plain_lines() {
        let dir = temp_dir("replay-plain-lines");
        let mut office = open(&dir, None);
        for line in ["show diff", "shwo diff"] {
            say(&mut office, line);
        }
        assert!(logged(&office, "Did you mean /diff?"));
        office.close();
        for name in ["matched.jsonl", "unmatched.jsonl"] {
            assert!(!dir.join("state").join(name).exists(), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replay_records_no_pipeline() {
        let dir = temp_dir("replay-metrics");
        let mut office = open_with_fake_harness(&dir, true);
        submit(&mut office, "/pipeline fix login");
        go_through(&mut office);
        office.close();
        assert!(!dir.join(".hakoniwa/metrics.jsonl").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_diff_asked_for_with_d_comes_back() {
        let dir = temp_dir("diff");
        let mut office = open(&dir, None);
        assert_eq!(press(&mut office, KeyCode::Char('p')), 1);
        assert_eq!(press(&mut office, KeyCode::Char('d')), 0);
        wait_until(&mut office, |o| {
            matches!(o.app.overlay, Overlay::Diff { loading: false, .. })
        });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_cant_start_is_reported_and_there_may_be_nothing_to_cancel() {
        let dir = temp_dir("run");
        let mut office = open(&dir, None);
        let agent = office.app.agents[0].id.clone();
        let cancel = AgentAction::Cancel {
            agent: agent.clone(),
        };
        let nothing = office.workers.carry_out(RunAction::Agent(cancel));
        assert_eq!(nothing, Some(format!("[{agent}] nothing to cancel")));
        let cancel_run = AgentAction::CancelRun { tag: "t".into() };
        assert_eq!(office.workers.carry_out(RunAction::Agent(cancel_run)), None);

        let before = office.app.logs.len();
        let run = AgentAction::Run {
            agent,
            prompt: "hello".into(),
            resume: false,
            tag: None,
            // Not a folder, so nothing is started whatever is installed here.
            folder: Some(dir.join("missing")),
            env: Vec::new(),
        };
        assert_eq!(office.workers.carry_out(RunAction::Agent(run)), None);
        wait_until(&mut office, |o| o.app.logs.len() > before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_ticket_and_worktree_action_is_answered_under_its_tag() {
        // Not a git repository, so each answer is an error.
        let dir = temp_dir("actions");
        let mut office = open(&dir, None);
        let agent = office.app.agents[0].id.clone();
        let request = WorktreeRequest {
            project: dir.clone(),
            ticket: 1,
            feature: None,
            path: dir.join(".worktrees/issue-1"),
            base: Base::Default { or_head: false },
            copy: Vec::new(),
            setup: None,
            setup_completed: false,
            teardown: None,
            env: Vec::new(),
            probe: None,
            branch: None,
        };
        let ship = |tag: &str, folder| {
            RunAction::Ticket(TicketAction::Ship {
                tag: tag.into(),
                agent: agent.clone(),
                request: ShipRequest {
                    forge: Forge::Github,
                    ticket: "#1".into(),
                    branch: "hakoniwa/issue-1".into(),
                    trailer: "Refs #1".into(),
                    title: "One".into(),
                    why: None,
                    body: String::new(),
                    base_branch: "main".into(),
                    afterwards: Afterwards::KeepLabels,
                },
                folder,
            })
        };
        let actions = [
            RunAction::Ticket(TicketAction::List {
                tag: "list".into(),
                forge: Forge::Github,
                named: Default::default(),
                local: None,
            }),
            RunAction::Ticket(TicketAction::List {
                tag: "local list".into(),
                forge: Forge::Github,
                named: Default::default(),
                local: Some(crate::plans::Query {
                    project: dir.clone(),
                    dir: dir.join(".scratch"),
                    input: String::new(),
                    stage: "tdd".into(),
                }),
            }),
            RunAction::Ticket(TicketAction::ReadyPlans {
                tag: "plans".into(),
                project: dir.clone(),
                dir: dir.join(".scratch"),
            }),
            RunAction::Ticket(TicketAction::Prepare {
                tag: "ready".into(),
                agent: agent.clone(),
            }),
            ship("ship", None),
            ship("ship in folder", Some(dir.clone())),
            // Before what it cancels, which then never starts.
            RunAction::CancelWorktree {
                tag: "cancelled".into(),
            },
            RunAction::Worktree(WorktreeAction::Prepare {
                tag: "cancelled".into(),
                request: request.clone(),
            }),
            RunAction::Worktree(WorktreeAction::Prepare {
                tag: "prepare".into(),
                request: request.clone(),
            }),
            RunAction::Worktree(WorktreeAction::Integrate {
                tag: "integrate".into(),
                request: IntegrateRequest {
                    worktree: request,
                    tickets: Vec::new(),
                    test: None,
                },
            }),
            RunAction::Worktree(WorktreeAction::Remove {
                tag: "remove".into(),
                removal: Removal {
                    project: dir.clone(),
                    path: dir.join(".worktrees/issue-1"),
                    teardown: None,
                    env: Vec::new(),
                    force: false,
                },
            }),
            RunAction::Worktree(WorktreeAction::Clean {
                tag: "clean".into(),
                request: CleanRequest {
                    project: dir.clone(),
                    dir: ".worktrees".into(),
                    teardown: None,
                    force: false,
                },
            }),
        ];
        for action in actions {
            assert_eq!(office.workers.carry_out(action), None);
        }
        let mut answered = BTreeSet::new();
        let start = Instant::now();
        while answered.len() < 10 {
            assert!(start.elapsed() < Duration::from_secs(20), "{answered:?}");
            let w = &office.workers;
            answered.extend(w.lister.poll().into_iter().map(|(tag, _)| tag));
            answered.extend(w.plans.poll().into_iter().map(|(tag, _)| tag));
            answered.extend(w.shipper.poll().into_iter().map(|(tag, _)| tag));
            answered.extend(w.worktrees.poll().into_iter().map(|(tag, _)| tag));
            std::thread::sleep(Duration::from_millis(5));
        }
        let expected = [
            "list",
            "local list",
            "plans",
            "ready",
            "ship",
            "ship in folder",
            "prepare",
            "integrate",
            "remove",
            "clean",
        ];
        assert_eq!(answered, expected.map(String::from).into());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_notification_rings_the_bell() {
        let mut out = Vec::new();
        write_notification(&mut out, "Mina needs you", notify::Terminal::Plain);
        assert!(out.contains(&7) && String::from_utf8_lossy(&out).contains("Mina needs you"));
    }
}
