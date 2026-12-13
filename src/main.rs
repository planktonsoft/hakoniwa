mod app;
mod scene;
mod studio_renderer;
mod ui;

use std::{io, time::Duration};

use app::App;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use studio_renderer::IsometricStudioRenderer;

#[tokio::main]
async fn main() -> io::Result<()> {
    enable_raw_mode()?;
    let mut renderer = IsometricStudioRenderer::new();

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();

    while !app.should_quit {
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
                    KeyCode::Char('1') => app.send_agent_to(0, "DevDesk"),
                    KeyCode::Char('2') => app.send_agent_to(1, "Whiteboard"),
                    KeyCode::Char('3') => app.send_agent_to(2, "ApprovalGate"),
                    KeyCode::Char('g') => app.send_agent_to(1, "ApprovalGate"),
                    KeyCode::Char('c') => {
                        app.send_agent_to(0, "Lounge");
                        app.send_agent_to(1, "Lounge");
                        app.send_agent_to(2, "Lounge");
                    }
                    KeyCode::Char('y') | KeyCode::Char('Y') => app.approve(true),
                    KeyCode::Char('n') | KeyCode::Char('N') => app.approve(false),
                    KeyCode::Char('t') => app.midnight_mode = !app.midnight_mode,
                    KeyCode::Char('p') => app.cycle_detail(),
                    KeyCode::Char('z') => app.zoom = !app.zoom,
                    KeyCode::Char('q') => app.should_quit = true,
                    KeyCode::Char(c) => app.input.push(c),
                    _ => {}
                }
            }
        }
        app.on_tick();
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}
