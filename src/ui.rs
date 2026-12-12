use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use crate::{
    app::{App, StageStatus},
    studio_renderer::IsometricStudioRenderer,
};

pub fn draw(f: &mut Frame, app: &App, renderer: &mut IsometricStudioRenderer) {
    let accent = if app.midnight_mode {
        Color::Cyan
    } else {
        Color::LightMagenta
    };

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(12),
            Constraint::Length(5),
        ])
        .split(f.area());

    // Top status bar
    let header = Paragraph::new(Line::from(vec![
        Span::styled(" ✦ HAKONIWA ✦ ", Style::default().fg(accent).add_modifier(Modifier::BOLD)),
        Span::raw("AGENTS: 3 ACTIVE │ "),
        Span::styled("[1] Sora  [2] Mina  [3] Ren  [g] Gate  [c] Coffee  [t] Theme  [q] Quit", Style::default().fg(Color::DarkGray)),
    ]))
    .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, root[0]);

    // Main split: Isometric Office (72%) + Sidebar (28%)
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(72), Constraint::Percentage(28)])
        .split(root[1]);

    let studio_block = Block::default()
        .title(" VIRTUAL OFFICE ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(accent));
    let studio_inner = studio_block.inner(body[0]);
    f.render_widget(studio_block, body[0]);
    renderer.render(f, studio_inner, &app.agents, app.tick);

    // Right sidebar
    let side = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Min(5),
        ])
        .split(body[1]);

    let roster_lines: Vec<Line> = app
        .agents
        .iter()
        .map(|a| {
            Line::from(vec![
                Span::styled(format!(" • {:<5} ", a.name), Style::default().fg(accent).add_modifier(Modifier::BOLD)),
                Span::raw(format!("{:<8} @ {}", a.role, a.station)),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(roster_lines).block(Block::default().title(" ✦ TEAM ROSTER ").borders(Borders::ALL)),
        side[0],
    );

    let pipe_lines: Vec<Line> = app
        .pipeline
        .iter()
        .map(|s| {
            let (icon, col) = match s.status {
                StageStatus::Done => ("✓", Color::Green),
                StageStatus::Active => ("▶", Color::Yellow),
                StageStatus::Pending => (" ", Color::DarkGray),
            };
            Line::from(Span::styled(format!(" [{icon}] {}", s.name), Style::default().fg(col)))
        })
        .collect();
    f.render_widget(
        Paragraph::new(pipe_lines).block(Block::default().title(" ✦ ACTIVE PIPELINE ").borders(Borders::ALL)),
        side[1],
    );

    let log_lines: Vec<Line> = app.logs.iter().map(|l| Line::from(l.as_str())).collect();
    f.render_widget(
        Paragraph::new(log_lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().title(" ✦ ACTIVITY LOG ").borders(Borders::ALL)),
        side[2],
    );

    // Bottom bar: Approval gate + Slash command prompt
    let bottom = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Length(3)])
        .split(root[2]);

    let approval_line = if let Some(ref req) = app.approval {
        Line::from(vec![
            Span::styled(" ⚠ APPROVAL: ", Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::raw(format!(" {} ({})  ", req.summary, req.branch)),
            Span::styled("[Y] APPROVE", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
            Span::raw(" / "),
            Span::styled("[N] REJECT", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
        ])
    } else {
        Line::from(Span::styled(" ✓ No pending approvals — try /to-spec, /tdd, /qa, /gate, /coffee", Style::default().fg(Color::DarkGray)))
    };
    f.render_widget(Paragraph::new(approval_line), bottom[0]);

    let prompt = Paragraph::new(format!("> {}", app.input))
        .block(Block::default().title(" COMMAND ").borders(Borders::ALL));
    f.render_widget(prompt, bottom[1]);
}
