mod app;
mod config;
mod events;
mod micro_studio;
mod scene;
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

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("hakoniwa: {err}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    match parse_cli_args(std::env::args())? {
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
    let decisions_file = cfg.decisions_file.clone();

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut renderer = IsometricStudioRenderer::from_config(&cfg);
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::from_config(&cfg);

    let loop_res: io::Result<()> = (|| {
        while !app.should_quit {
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

            terminal.draw(|f| ui::draw(f, &app, &mut renderer))?;

            if event::poll(Duration::from_millis(33))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    match key.code {
                        KeyCode::Enter => app.submit_command(),
                        KeyCode::Backspace => {
                            app.input.pop();
                        }
                        KeyCode::Char(c) if !app.input.is_empty() => app.input.push(c),
                        KeyCode::Char('/') => app.input.push('/'),
                        KeyCode::Char(c) if app.trigger_hotkey(c) => {}
                        KeyCode::Char('g') => {
                            let idx = if app.agents.len() > 1 { 1 } else { 0 };
                            app.send_agent_to(idx, Station::ApprovalGate);
                        }
                        KeyCode::Char('c') => {
                            for idx in 0..app.agents.len() {
                                app.send_agent_to(idx, Station::Lounge);
                            }
                        }
                        KeyCode::Char('y') | KeyCode::Char('Y') if app.approval.is_some() => {
                            if let Some(decision) = app.approve(true) {
                                if let Err(e) = append_decision(&decisions_file, &decision) {
                                    app.push_log(format!("[warn] {e}"));
                                }
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') if app.approval.is_some() => {
                            if let Some(decision) = app.approve(false) {
                                if let Err(e) = append_decision(&decisions_file, &decision) {
                                    app.push_log(format!("[warn] {e}"));
                                }
                            }
                        }
                        KeyCode::Char('b') | KeyCode::Char('z') => app.hide_sidebar = !app.hide_sidebar,
                        KeyCode::Char('p') => renderer.cycle_protocol(),
                        KeyCode::Char('t') => app.midnight_mode = !app.midnight_mode,
                        KeyCode::Char('q') => app.should_quit = true,
                        KeyCode::Char(c) => app.input.push(c),
                        _ => {}
                    }
                }
            }
            app.on_tick();
        }
        Ok(())
    })();

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    loop_res?;
    Ok(())
}
