//! Declarative responsive TUI layout shell (`Wide`, `Standard`, `Stacked`, `Mini`).

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use crate::{
    app::App,
    config::StageStatus,
    studio_renderer::IsometricStudioRenderer,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayoutMode {
    Wide,
    Standard,
    Stacked,
    Mini,
}

impl LayoutMode {
    /// Selects the viewport layout mode purely from terminal `(cols, rows)` and Zen toggle.
    pub fn from_viewport(cols: u16, rows: u16, hide_sidebar: bool) -> Self {
        if hide_sidebar || cols < 60 || rows < 18 {
            Self::Mini
        } else if cols < 90 {
            if rows >= 22 {
                Self::Stacked
            } else {
                Self::Mini
            }
        } else if cols < 105 {
            Self::Standard
        } else {
            Self::Wide
        }
    }
}

pub fn draw(f: &mut Frame, app: &App, renderer: &mut IsometricStudioRenderer) {
    let area = f.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let accent = if app.midnight_mode {
        Color::Cyan
    } else {
        Color::LightMagenta
    };

    match LayoutMode::from_viewport(area.width, area.height, app.hide_sidebar) {
        LayoutMode::Mini => draw_mini(f, area, app, renderer, accent),
        LayoutMode::Stacked => draw_stacked(f, area, app, renderer, accent),
        LayoutMode::Standard => draw_side_split(f, area, app, renderer, accent, 32, 4, true),
        LayoutMode::Wide => {
            let side_w = ((area.width * 28) / 100).clamp(33, 40);
            draw_side_split(f, area, app, renderer, accent, side_w, 5, false);
        }
    }
}

fn draw_mini(
    f: &mut Frame,
    area: Rect,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    accent: Color,
) {
    if area.height < 3 {
        renderer.render(
            f,
            area,
            &app.agents,
            app.tick,
            app.midnight_mode,
            app.approval.is_some(),
        );
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    let top = Line::from(vec![
        Span::styled(
            format!(" ✦ {} ", app.title),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("│ {} agents │ [b] Panels [p] {} [q] Quit", app.agents.len(), renderer.protocol_name()),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    f.render_widget(Paragraph::new(top), chunks[0]);

    renderer.render(
        f,
        chunks[1],
        &app.agents,
        app.tick,
        app.midnight_mode,
        app.approval.is_some(),
    );

    let bot = if !app.input.is_empty() {
        Line::from(format!(" > {}", app.input))
    } else if let Some(ref req) = app.approval {
        compact_approval_line(req)
    } else {
        let last = app.logs.last().map(String::as_str).unwrap_or("Ready");
        Line::from(vec![
            Span::styled(" > ", Style::default().fg(accent)),
            Span::styled(last, Style::default().fg(Color::DarkGray)),
        ])
    };
    f.render_widget(Paragraph::new(bot), chunks[2]);
}

fn draw_stacked(
    f: &mut Frame,
    area: Rect,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    accent: Color,
) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(10),
            Constraint::Length(6),
            Constraint::Length(3),
        ])
        .split(area);

    // Compact 2-line header (top border + status text)
    let header = Paragraph::new(build_header_line(app, accent, true))
        .block(Block::default().borders(Borders::TOP | Borders::LEFT | Borders::RIGHT));
    f.render_widget(header, root[0]);

    // 100%-width Virtual Office canvas
    draw_studio_pane(f, root[1], app, renderer, accent);

    // Bottom split strip: Roster (55%) + Pipeline & latest log (45%)
    let strip = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(root[2]);

    f.render_widget(
        Paragraph::new(build_roster_lines(app))
            .block(Block::default().title(" ✦ ROSTER ").borders(Borders::ALL)),
        strip[0],
    );

    let mut right_lines = build_pipeline_lines(app);
    if let Some(last_log) = app.logs.last() {
        right_lines.push(Line::from(Span::styled(
            format!(" {}", last_log),
            Style::default().fg(Color::DarkGray),
        )));
    }
    f.render_widget(
        Paragraph::new(right_lines)
            .block(Block::default().title(" ✦ PIPELINE ").borders(Borders::ALL)),
        strip[1],
    );

    // Compact 3-row bottom prompt (shows approval inline when pending and input is empty)
    let prompt_title = if app.approval.is_some() {
        " APPROVAL [Y/N] · COMMAND "
    } else {
        " COMMAND "
    };
    let prompt_line = if !app.input.is_empty() {
        Line::from(format!("> {}", app.input))
    } else if let Some(ref req) = app.approval {
        compact_approval_line(req)
    } else {
        Line::from(format!("> {}", app.input))
    };
    f.render_widget(
        Paragraph::new(prompt_line)
            .block(Block::default().title(prompt_title).borders(Borders::ALL)),
        root[3],
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_side_split(
    f: &mut Frame,
    area: Rect,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    accent: Color,
    sidebar_w: u16,
    bottom_h: u16,
    compact_keys: bool,
) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(bottom_h),
        ])
        .split(area);

    let header = Paragraph::new(build_header_line(app, accent, compact_keys))
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, root[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(20), Constraint::Length(sidebar_w)])
        .split(root[1]);

    draw_studio_pane(f, body[0], app, renderer, accent);

    let roster_h = (app.agents.len() as u16 + 2).clamp(4, 10);
    let pipe_h = (app.pipeline.len() as u16 + 2).clamp(4, 9);
    let side = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(roster_h),
            Constraint::Length(pipe_h),
            Constraint::Min(4),
        ])
        .split(body[1]);

    f.render_widget(
        Paragraph::new(build_roster_lines(app))
            .block(Block::default().title(" ✦ TEAM ROSTER ").borders(Borders::ALL)),
        side[0],
    );

    f.render_widget(
        Paragraph::new(build_pipeline_lines(app))
            .block(Block::default().title(" ✦ ACTIVE PIPELINE ").borders(Borders::ALL)),
        side[1],
    );

    let log_lines: Vec<Line> = app.logs.iter().map(|l| Line::from(l.as_str())).collect();
    f.render_widget(
        Paragraph::new(log_lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().title(" ✦ ACTIVITY LOG ").borders(Borders::ALL)),
        side[2],
    );

    let approval_rows = bottom_h.saturating_sub(3).max(1);
    let bottom = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(approval_rows), Constraint::Length(3)])
        .split(root[2]);

    let approval_line = if let Some(ref req) = app.approval {
        full_approval_line(req)
    } else {
        Line::from(Span::styled(
            " ✓ Live bridge active — `hakoniwa emit --agent mina --station DevDesk --log \"...\"` or /move <agent> <station>",
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(Paragraph::new(approval_line), bottom[0]);

    let prompt = Paragraph::new(format!("> {}", app.input))
        .block(Block::default().title(" COMMAND ").borders(Borders::ALL));
    f.render_widget(prompt, bottom[1]);
}

fn draw_studio_pane(
    f: &mut Frame,
    pane: Rect,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    accent: Color,
) {
    let studio_block = Block::default()
        .title(format!(" VIRTUAL OFFICE [{}] ", renderer.protocol_name()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(accent));
    let studio_inner = studio_block.inner(pane);
    f.render_widget(studio_block, pane);
    renderer.render(
        f,
        studio_inner,
        &app.agents,
        app.tick,
        app.midnight_mode,
        app.approval.is_some(),
    );
}

fn build_header_line<'a>(app: &'a App, accent: Color, compact: bool) -> Line<'a> {
    let hints = if compact {
        "[1..n] Move  [g] Gate  [c] Coffee  [b] Zen  [p] Proto  [t] Theme  [q] Quit".to_string()
    } else {
        let mut key_hints: Vec<String> = app
            .agents
            .iter()
            .filter_map(|a| a.hotkey.map(|k| format!("[{k}] {}", a.name)))
            .collect();
        key_hints.extend([
            "[g] Gate".to_string(),
            "[c] Coffee".to_string(),
            "[b] Zen".to_string(),
            "[p] Proto".to_string(),
            "[t] Theme".to_string(),
            "[q] Quit".to_string(),
        ]);
        key_hints.join("  ")
    };

    Line::from(vec![
        Span::styled(
            format!(" ✦ {} ✦ ", app.title),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("AGENTS: {} │ ", app.agents.len())),
        Span::styled(hints, Style::default().fg(Color::DarkGray)),
    ])
}

fn build_roster_lines(app: &App) -> Vec<Line<'_>> {
    app.agents
        .iter()
        .map(|a| {
            Line::from(vec![
                Span::styled(
                    format!("• {:<5} ", a.name),
                    Style::default()
                        .fg(a.outfit.to_ratatui())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{:<8} @ {}", a.role, a.station.as_str())),
            ])
        })
        .collect()
}

fn build_pipeline_lines(app: &App) -> Vec<Line<'_>> {
    app.pipeline
        .iter()
        .map(|s| {
            let (icon, col) = match s.status {
                StageStatus::Done => ("✓", Color::Green),
                StageStatus::Active => ("▶", Color::Yellow),
                StageStatus::Pending => (" ", Color::DarkGray),
            };
            Line::from(Span::styled(
                format!(" [{icon}] {}", s.name),
                Style::default().fg(col),
            ))
        })
        .collect()
}

fn full_approval_line(req: &crate::app::ApprovalRequest) -> Line<'_> {
    Line::from(vec![
        Span::styled(
            " ⚠ APPROVAL: ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {} ({})  ", req.summary, req.branch)),
        Span::styled(
            "[Y] APPROVE",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" / "),
        Span::styled(
            "[N] REJECT",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
    ])
}

fn compact_approval_line(req: &crate::app::ApprovalRequest) -> Line<'_> {
    Line::from(vec![
        Span::styled(
            " ⚠ ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {} ", req.summary)),
        Span::styled("[Y]", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        Span::raw("/"),
        Span::styled("[N]", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StudioConfig;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn layout_mode_breakpoints_and_zen_toggle() {
        assert_eq!(LayoutMode::from_viewport(48, 16, false), LayoutMode::Mini);
        assert_eq!(LayoutMode::from_viewport(74, 19, false), LayoutMode::Mini);
        assert_eq!(LayoutMode::from_viewport(74, 26, false), LayoutMode::Stacked);
        assert_eq!(LayoutMode::from_viewport(90, 24, false), LayoutMode::Standard);
        assert_eq!(LayoutMode::from_viewport(120, 34, false), LayoutMode::Wide);
        // Zen toggle overrides any size into full-bleed Mini canvas
        assert_eq!(LayoutMode::from_viewport(140, 40, true), LayoutMode::Mini);
    }

    #[test]
    fn responsive_matrix_never_panics() {
        let cfg = StudioConfig::default();
        let mut app = App::from_config(&cfg);
        let mut renderer = IsometricStudioRenderer::from_config(&cfg);

        let mut sizes: Vec<(u16, u16)> = vec![
            (1, 1),
            (10, 4),
            (59, 17),
            (60, 22),
            (89, 24),
            (90, 24),
            (105, 28),
            (240, 75),
        ];
        for cols in (12..=260).step_by(26) {
            for rows in (6..=86).step_by(16) {
                sizes.push((cols, rows));
            }
        }

        for (cols, rows) in sizes {
            for zen in [false, true] {
                app.hide_sidebar = zen;
                let backend = TestBackend::new(cols, rows);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|f| draw(f, &app, &mut renderer))
                    .unwrap();
            }
        }
    }

    #[test]
    fn standard_and_wide_sidebars_never_truncate_station_names() {
        let cfg = StudioConfig::default();
        let app = App::from_config(&cfg);
        let mut renderer = IsometricStudioRenderer::from_config(&cfg);

        for &(cols, rows) in &[(90, 24), (120, 32)] {
            let backend = TestBackend::new(cols, rows);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| draw(f, &app, &mut renderer)).unwrap();

            let buf = terminal.backend().buffer();
            let text: String = (0..rows)
                .map(|y| (0..cols).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");

            assert!(
                text.contains("Whiteboard"),
                "Whiteboard truncated at {cols}x{rows}:\n{text}"
            );
            assert!(
                text.contains("ServerRack"),
                "ServerRack truncated at {cols}x{rows}:\n{text}"
            );
        }
    }
}
