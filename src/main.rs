mod app;
mod assets;
mod config;
mod connect;
mod dispatch;
mod events;
mod gate;
mod hook;
mod micro_studio;
mod pipeline;
mod scene;
mod skills;
mod studio_renderer;
mod ui;

use std::{io, process, time::Duration};

use app::App;
use config::{Station, StudioConfig};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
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
        } => {
            // Validate TOML config before entering raw mode so startup errors print cleanly.
            let mut cfg = StudioConfig::load_or_default(config_path.as_deref())?;
            if let Some(ev_override) = events_path {
                cfg.events_file = ev_override;
            }
            run_tui(cfg, replay)
        }
    }
}

fn run_tui(cfg: StudioConfig, replay: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut tailer = EventTailer::new(cfg.events_file.clone(), replay);
    // Agents started from the prompt bar (`/run`, `/resume`, an agent's own command).
    let paths = dispatch::RunPaths::from_config(&cfg)?;
    let project = paths.project.clone();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut dispatcher = dispatch::Dispatcher::new(paths, true);
    let decisions_file = cfg.decisions_file.clone();

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut renderer = IsometricStudioRenderer::from_config(&cfg);
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::from_config(&cfg);
    // Tells `hakoniwa gate` / `hook --gate` that someone can answer approval requests.
    let alive = gate::alive_file(&cfg.events_file);
    let mut last_beat: Option<std::time::Instant> = None;
    // Skills are looked for again now and then, so one added meanwhile shows up.
    app.skills = skills::SkillIndex::discover(&project, home.as_deref());
    let mut last_skill_scan = Some(std::time::Instant::now());
    // A `/pipeline` chain running when Hakoniwa last stopped picks up where it was.
    let chain_file = pipeline::state_file(&cfg.events_file);
    match pipeline::load(&chain_file) {
        Ok(Some(state)) => app.resume_pipeline(state),
        Ok(None) => {}
        Err(e) => app.push_log(format!("[warn] {e}")),
    }

    let loop_res: io::Result<()> = (|| {
        while !app.should_quit {
            if last_beat.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                let _ = gate::mark_alive(&alive);
                last_beat = Some(std::time::Instant::now());
            }
            if last_skill_scan.is_none_or(|t| t.elapsed() >= SKILL_RESCAN) {
                app.skills = skills::SkillIndex::discover(&project, home.as_deref());
                last_skill_scan = Some(std::time::Instant::now());
            }
            // Poll live external AI agent events from .hakoniwa/events.jsonl
            for item in tailer.poll() {
                match item {
                    Ok(ev) => {
                        if let Some(decision) = app.apply_event(ev) {
                            if let Err(e) = append_decision(&decisions_file, &decision) {
                                app.push_log(format!("[warn] {e}"));
                            }
                        }
                    }
                    Err(e) => app.push_log(format!("[warn] {e}")),
                }
            }

            for action in app.take_run_actions() {
                match action {
                    app::RunAction::Run {
                        agent,
                        prompt,
                        resume,
                        tag,
                    } => {
                        let resume = if resume {
                            dispatch::Resume::Last
                        } else {
                            dispatch::Resume::New
                        };
                        let mut spec = dispatch::spec_for(&cfg, &agent, prompt, resume);
                        spec.tag = tag;
                        dispatcher.submit(spec);
                    }
                    app::RunAction::Cancel { agent } => {
                        if !dispatcher.cancel(&agent) {
                            app.push_log(format!("[{agent}] nothing to cancel"));
                        }
                    }
                }
            }
            for update in dispatcher.poll() {
                app.apply_run_update(&update);
            }
            app.run_status = app
                .agents
                .iter()
                .map(|a| dispatcher.status(&a.id))
                .collect();

            if let Some(state) = app.take_chain_change() {
                if let Err(e) = pipeline::save(&chain_file, state.as_ref()) {
                    app.push_log(format!("[warn] {e}"));
                }
            }

            terminal.draw(|f| ui::draw(f, &app, &mut renderer))?;

            if event::poll(Duration::from_millis(33))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    match key.code {
                        KeyCode::Tab if app.accept_completion() => {}
                        KeyCode::Up if !app.completions().is_empty() => app.move_completion(-1),
                        KeyCode::Down if !app.completions().is_empty() => app.move_completion(1),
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
                            if let Some(decision) = app.approve(true) {
                                if let Err(e) = append_decision(&decisions_file, &decision) {
                                    app.push_log(format!("[warn] {e}"));
                                }
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Char('N')
                            if app.current_approval().is_some() =>
                        {
                            if let Some(decision) = app.approve(false) {
                                if let Err(e) = append_decision(&decisions_file, &decision) {
                                    app.push_log(format!("[warn] {e}"));
                                }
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
            app.on_tick();
        }
        Ok(())
    })();

    gate::clear_alive(&alive);
    dispatcher.shutdown();
    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    loop_res?;
    Ok(())
}
