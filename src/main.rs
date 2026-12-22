mod app;
mod assets;
mod config;
mod connect;
mod demo;
mod diff;
mod dispatch;
mod events;
mod gate;
mod hook;
mod micro_studio;
mod notify;
mod pipeline;
mod policy;
mod sanitize;
mod scene;
mod ship;
mod skills;
mod studio_renderer;
mod tickets;
mod ui;
mod worktrees;

use std::{
    io::{self, Write},
    process,
    time::Duration,
};

use app::{App, Overlay};
use config::{Station, StudioConfig};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, MouseButton,
        MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use events::{
    append_decision, append_wire_event, cli_usage, parse_cli_args, resolve_events_path, CliCommand,
    EventTailer,
};
use ratatui::{backend::CrosstermBackend, Terminal};
use studio_renderer::IsometricStudioRenderer;

/// Log entries one `PgUp`/`PgDn` (or `[`/`]`) scrolls.
const LOG_PAGE: isize = 5;

/// How often the TUI looks for skills again.
const SKILL_RESCAN: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("hakoniwa: {err}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let command = match parse_cli_args(args.clone()) {
        Ok(c) => c,
        // A hook must never fail the agent, even when its own flags are wrong.
        Err(e) if args.get(1).is_some_and(|a| a == "hook") => {
            eprintln!("hakoniwa hook: {e}");
            println!("{{}}");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    match command {
        CliCommand::Help => {
            print!("{}", cli_usage());
            Ok(())
        }
        CliCommand::Emit {
            config_path,
            events_path,
            wire,
        } => {
            let target = resolve_events_path(events_path, config_path.as_deref())?;
            append_wire_event(&target, &wire)?;
            Ok(())
        }
        CliCommand::Connect(opts) => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            print!(
                "{}",
                connect::run(&opts, std::path::Path::new("."), home.as_deref())?
            );
            Ok(())
        }
        CliCommand::Skills(opts) => {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            print!(
                "{}",
                skills::run(&opts, std::path::Path::new("."), home.as_deref())?
            );
            Ok(())
        }
        CliCommand::Run(opts) => {
            let code = dispatch::run_cli(&opts)?;
            process::exit(code);
        }
        CliCommand::Gate(opts) => {
            let outcome = gate::run(&opts)?;
            eprintln!(
                "hakoniwa gate: {}",
                match outcome {
                    gate::Outcome::Approved => "approved",
                    gate::Outcome::Rejected => "rejected",
                    gate::Outcome::NoAnswer =>
                        "no answer (Hakoniwa isn't running, or nobody pressed Y/N in time)",
                }
            );
            process::exit(gate::exit_code(outcome));
        }
        CliCommand::Hook(mut opts) => {
            // Never fail the agent: read what we can, always answer with valid JSON.
            opts.env_agent = std::env::var("HAKONIWA_AGENT_ID").ok();
            opts.env_run = std::env::var_os(dispatch::RUN_ENV).is_some_and(|v| !v.is_empty());
            let mut payload = String::new();
            let _ = io::Read::read_to_string(&mut io::stdin(), &mut payload);
            println!("{}", hook::run_hook(&payload, &opts));
            Ok(())
        }
        CliCommand::RunTui {
            config_path,
            events_path,
            replay,
            demo,
        } => {
            if demo {
                // The demo plays the built-in team whatever this folder holds.
                let cfg = StudioConfig {
                    title: "HAKONIWA · DEMO".to_string(),
                    ..StudioConfig::default()
                };
                return run_tui(cfg, false, Some(demo::Demo::new(std::time::Instant::now())));
            }
            // Validate TOML config before entering raw mode so startup errors print cleanly.
            let mut cfg = StudioConfig::load_or_default(config_path.as_deref())?;
            if let Some(ev_override) = events_path {
                cfg.events_file = ev_override;
            }
            run_tui(cfg, replay, None)
        }
    }
}

/// With `demo`, its story stands in for the events file, and nothing is written: no
/// decisions, no heartbeat, no pipeline state, and no agent runs.
fn run_tui(
    cfg: StudioConfig,
    replay: bool,
    mut demo: Option<demo::Demo>,
) -> Result<(), Box<dyn std::error::Error>> {
    let live = demo.is_none();
    let notify_terminal = notify::Terminal::from_tmux_env(std::env::var_os("TMUX").as_deref());
    let mut tailer = EventTailer::new(cfg.events_file.clone(), replay);
    // Agents started from the prompt bar (`/run`, `/resume`, an agent's own command).
    let paths = dispatch::RunPaths::from_config(&cfg)?;
    let project = paths.project.clone();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    // One cap for every run at once: agent runs, and setup and teardown commands.
    let cap = dispatch::RunCap::new(
        cfg.max_parallel_runs
            .unwrap_or_else(config::default_run_cap),
    );
    let mut dispatcher = dispatch::Dispatcher::new(paths, true).with_cap(cap.clone());
    let lister = tickets::Lister::new(tickets::gh_bin(), project.clone());
    let shipper = ship::Shipper::new(ship::Tools::from_env());
    let worktree_worker = worktrees::Worktrees::with_cap(ship::Tools::from_env(), Some(cap));
    let diff_worker = diff::DiffWorker::new();
    let decisions_file = cfg.decisions_file.clone();
    let record = |app: &mut App, decision: Option<events::WireDecision>| {
        if let (true, Some(decision)) = (live, decision) {
            if let Err(e) = append_decision(&decisions_file, &decision) {
                app.push_log(format!("[warn] {e}"));
            }
        }
    };

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut renderer = IsometricStudioRenderer::from_config(&cfg);
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::from_config(&cfg);
    app.set_project_dir(project.clone());
    // Tells `hakoniwa gate` / `hook --gate` that someone can answer approval requests.
    let alive = gate::alive_file(&cfg.events_file);
    let mut last_beat: Option<std::time::Instant> = None;
    // Skills are looked for again now and then, so one added meanwhile shows up.
    app.skills = skills::SkillIndex::discover(&project, home.as_deref());
    let mut last_skill_scan = Some(std::time::Instant::now());
    // A `/pipeline` chain running when Hakoniwa last stopped picks up where it was.
    let chain_file = pipeline::state_file(&cfg.events_file);
    if live {
        match pipeline::load(&chain_file) {
            Ok(Some(state)) => app.resume_pipeline(state),
            Ok(None) => {}
            Err(e) => app.push_log(format!("[warn] {e}")),
        }
    } else {
        app.push_log("[demo] A scripted story; Y/N answers the approval, q quits".to_string());
    }

    let loop_res: io::Result<()> = (|| {
        while !app.should_quit {
            if live && last_beat.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                let _ = gate::mark_alive(&alive);
                last_beat = Some(std::time::Instant::now());
            }
            if last_skill_scan.is_none_or(|t| t.elapsed() >= SKILL_RESCAN) {
                app.skills = skills::SkillIndex::discover(&project, home.as_deref());
                last_skill_scan = Some(std::time::Instant::now());
            }
            // Poll live external AI agent events from .hakoniwa/events.jsonl
            if let Some(demo) = demo.as_mut() {
                for ev in demo.poll(std::time::Instant::now()) {
                    let decision = app.apply_event(ev);
                    record(&mut app, decision);
                }
            } else {
                for item in tailer.poll() {
                    match item {
                        Ok(ev) => {
                            let decision = app.apply_event(ev);
                            record(&mut app, decision);
                        }
                        Err(e) => app.push_log(format!("[warn] {e}")),
                    }
                }
            }

            for action in app.take_run_actions() {
                if !live {
                    app.push_log("[demo] Agents don't run in the demo".to_string());
                    continue;
                }
                match action {
                    app::RunAction::Run {
                        agent,
                        prompt,
                        resume,
                        tag,
                        folder,
                        env,
                    } => {
                        let resume = if resume {
                            dispatch::Resume::Last
                        } else {
                            dispatch::Resume::New
                        };
                        let mut spec = dispatch::spec_for(&cfg, &agent, prompt, resume);
                        spec.tag = tag;
                        spec.folder = folder;
                        spec.env = env;
                        dispatcher.submit(spec);
                    }
                    app::RunAction::Cancel { agent } => {
                        if !dispatcher.cancel(&agent) {
                            app.push_log(format!("[{agent}] nothing to cancel"));
                        }
                    }
                    app::RunAction::CancelRun { tag } => {
                        dispatcher.cancel_tag(&tag);
                    }
                    app::RunAction::ListTickets { tag } => lister.request(tag),
                    app::RunAction::PrepareTickets { tag, agent } => {
                        shipper.prepare(tag, dispatch::agent_folder(&cfg, &project, &agent))
                    }
                    app::RunAction::ShipTicket {
                        tag,
                        agent,
                        request,
                        folder,
                    } => {
                        let dir = match folder {
                            Some(f) => Ok(f),
                            None => dispatch::agent_folder(&cfg, &project, &agent),
                        };
                        shipper.ship(tag, dir, request)
                    }
                    app::RunAction::CancelWorktree { tag } => worktree_worker.cancel(tag),
                    app::RunAction::PrepareWorktree { tag, request } => {
                        worktree_worker.ensure(tag, request)
                    }
                    app::RunAction::RemoveWorktree { tag, removal } => {
                        worktree_worker.remove(tag, removal)
                    }
                    app::RunAction::Integrate { tag, request } => {
                        worktree_worker.integrate(tag, request)
                    }
                    app::RunAction::CleanWorktrees { tag, request } => {
                        worktree_worker.clean(tag, request)
                    }
                }
            }
            for update in dispatcher.poll() {
                app.apply_run_update(&update);
            }
            for (tag, list) in lister.poll() {
                app.apply_ticket_list(&tag, list);
            }
            for (tag, answer) in shipper.poll() {
                app.apply_ship_answer(&tag, answer);
            }
            for (tag, answer) in worktree_worker.poll() {
                app.apply_worktree_answer(&tag, answer);
            }
            app.run_status = app
                .agents
                .iter()
                .map(|a| dispatcher.status(&a.id))
                .collect();

            for path in app.take_diff_requests() {
                diff_worker.request(path);
            }
            for res in diff_worker.poll() {
                app.apply_diff_result(res);
            }
            if live {
                for note in app.take_notifications() {
                    emit_terminal_notification(terminal.backend_mut(), &note, notify_terminal);
                }
            } else {
                let _ = app.take_notifications();
            }

            if let Some(state) = app.take_chain_change().filter(|_| live) {
                if let Err(e) = pipeline::save(&chain_file, state.as_ref()) {
                    app.push_log(format!("[warn] {e}"));
                }
            }

            let mut hit_targets = ui::UiHitTargets::default();
            terminal.draw(|f| {
                hit_targets = ui::draw_with_hits(f, &app, &mut renderer);
            })?;

            if event::poll(Duration::from_millis(33))? {
                match event::read()? {
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollUp => {
                            if app.has_overlay() {
                                app.scroll_overlay(3);
                            } else {
                                app.scroll_log(3);
                            }
                        }
                        MouseEventKind::ScrollDown => {
                            if app.has_overlay() {
                                app.scroll_overlay(-3);
                            } else {
                                app.scroll_log(-3);
                            }
                        }
                        MouseEventKind::Down(MouseButton::Left) if !app.has_overlay() => {
                            for (rect, idx) in &hit_targets.team_rows {
                                let in_x = m.column >= rect.x
                                    && m.column < rect.x.saturating_add(rect.width);
                                let in_y =
                                    m.row >= rect.y && m.row < rect.y.saturating_add(rect.height);
                                if in_x && in_y {
                                    if app.focus == Some(*idx) {
                                        app.set_focus(None);
                                    } else {
                                        app.set_focus(Some(*idx));
                                    }
                                    break;
                                }
                            }
                        }
                        _ => {}
                    },
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        if app.has_overlay() {
                            match key.code {
                                KeyCode::Esc | KeyCode::Char('q') => app.close_overlay(),
                                KeyCode::Char('d')
                                    if matches!(app.overlay, Overlay::Diff { .. }) =>
                                {
                                    app.close_overlay()
                                }
                                KeyCode::Char('o')
                                    if matches!(app.overlay, Overlay::Output { .. }) =>
                                {
                                    app.close_overlay()
                                }
                                KeyCode::Char('r')
                                    if matches!(app.overlay, Overlay::Diff { .. }) =>
                                {
                                    app.refresh_diff()
                                }
                                KeyCode::Up | KeyCode::Char('k') => app.scroll_overlay(1),
                                KeyCode::Down | KeyCode::Char('j') => app.scroll_overlay(-1),
                                KeyCode::PageUp | KeyCode::Char('[') => app.scroll_overlay(10),
                                KeyCode::PageDown | KeyCode::Char(']') => app.scroll_overlay(-10),
                                KeyCode::End | KeyCode::Char('G') => app.scroll_overlay(isize::MIN),
                                KeyCode::Char('y' | 'Y') if app.current_approval().is_some() => {
                                    let decision = app.approve(true);
                                    record(&mut app, decision);
                                }
                                KeyCode::Char('n' | 'N') if app.current_approval().is_some() => {
                                    let decision = app.approve(false);
                                    record(&mut app, decision);
                                }
                                KeyCode::Char('a' | 'A') if app.current_approval().is_some() => {
                                    for decision in app.approve_always() {
                                        record(&mut app, Some(decision));
                                    }
                                }
                                _ => {}
                            }
                        } else {
                            match key.code {
                                KeyCode::Tab if app.accept_completion() => {}
                                KeyCode::Up if !app.completions().is_empty() => {
                                    app.move_completion(-1)
                                }
                                KeyCode::Down if !app.completions().is_empty() => {
                                    app.move_completion(1)
                                }
                                KeyCode::Tab => app.cycle_focus(false),
                                KeyCode::BackTab => app.cycle_focus(true),
                                KeyCode::Esc if !app.input.is_empty() => app.input.clear(),
                                KeyCode::Esc => app.set_focus(None),
                                KeyCode::PageUp => app.scroll_log(LOG_PAGE),
                                KeyCode::PageDown => app.scroll_log(-LOG_PAGE),
                                KeyCode::End => app.scroll_log(isize::MIN),
                                KeyCode::Enter => app.submit_command(),
                                KeyCode::Backspace => app.backspace(),
                                KeyCode::Char(c) if !app.input.is_empty() => app.type_char(c),
                                KeyCode::Char('/') => app.type_char('/'),
                                KeyCode::Char(c) if app.trigger_hotkey(c) => {}
                                KeyCode::Char('[') => app.scroll_log(LOG_PAGE),
                                KeyCode::Char(']') => app.scroll_log(-LOG_PAGE),
                                KeyCode::Char('d') => {
                                    let idx = app.default_inspect_agent();
                                    app.open_diff_for(idx);
                                }
                                KeyCode::Char('o') => {
                                    if let Some(idx) = app.default_inspect_agent() {
                                        app.open_output_for(idx);
                                    }
                                }
                                KeyCode::Char('g') => {
                                    let idx = if app.agents.len() > 1 { 1 } else { 0 };
                                    app.send_agent_to(idx, Station::ApprovalGate);
                                }
                                KeyCode::Char('c') => {
                                    for idx in 0..app.agents.len() {
                                        app.send_agent_to(idx, Station::Lounge);
                                    }
                                }
                                KeyCode::Char('y') | KeyCode::Char('Y')
                                    if app.current_approval().is_some() =>
                                {
                                    let decision = app.approve(true);
                                    record(&mut app, decision);
                                }
                                KeyCode::Char('n') | KeyCode::Char('N')
                                    if app.current_approval().is_some() =>
                                {
                                    let decision = app.approve(false);
                                    record(&mut app, decision);
                                }
                                KeyCode::Char('a') | KeyCode::Char('A')
                                    if app.current_approval().is_some() =>
                                {
                                    for decision in app.approve_always() {
                                        record(&mut app, Some(decision));
                                    }
                                }
                                KeyCode::Char('b') | KeyCode::Char('z') => {
                                    app.hide_sidebar = !app.hide_sidebar
                                }
                                KeyCode::Char('p') => renderer.cycle_protocol(),
                                KeyCode::Char('t') => app.midnight_mode = !app.midnight_mode,
                                KeyCode::Char('q') => app.should_quit = true,
                                KeyCode::Char(c) => app.type_char(c),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            app.on_tick();
        }
        Ok(())
    })();

    if live {
        gate::clear_alive(&alive);
    }
    dispatcher.shutdown();
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    loop_res?;
    Ok(())
}

/// Writes a desktop notification and a bell, wrapped for tmux when inside it.
fn emit_terminal_notification(
    backend: &mut CrosstermBackend<io::Stdout>,
    msg: &str,
    terminal: notify::Terminal,
) {
    if let Some(bytes) = notify::notification_bytes(msg, terminal) {
        // A notification that can't be written isn't worth stopping the office for.
        let _ = write!(backend, "{bytes}");
        let _ = backend.flush();
    }
}
