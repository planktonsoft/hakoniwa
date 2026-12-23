use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use crate::{
    app::{App, LogEntry, Overlay},
    config::{StageStatus, Station},
    diff::DiffLineKind,
    dispatch::UsageStats,
    scene::Theme,
    studio_renderer::{AnimState, IsometricAgent, IsometricStudioRenderer},
};

/// Clickable screen regions recorded during rendering for mouse interaction.
#[derive(Clone, Debug, Default)]
pub struct UiHitTargets {
    pub team_rows: Vec<(Rect, usize)>,
}

/// Responsive layout tiers, chosen from the terminal size and how big the office can be drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayoutMode {
    /// Office beside a roomy sidebar.
    Wide,
    /// Office beside a compact sidebar.
    Standard,
    /// Office on top, panels underneath (narrow or portrait terminals).
    Stacked,
    /// No office art, text only (tiny terminals).
    Mini,
}

const MAX_SIDEBAR: u16 = 44;
const MIN_SIDEBAR: u16 = 28;
/// Sidebars at least this wide show the agents' roles too.
const WIDE_SIDEBAR: u16 = 40;
/// Rows used by the header, approval bar and command prompt.
const CHROME_ROWS: u16 = 1 + 1 + 3;

pub fn layout_mode(area: Rect, renderer: &IsometricStudioRenderer) -> LayoutMode {
    let (w, h) = (area.width, area.height);
    if w < 40 || h < 14 {
        return LayoutMode::Mini;
    }
    match sidebar_width(area, renderer) {
        Some(s) if s >= WIDE_SIDEBAR => LayoutMode::Wide,
        Some(_) => LayoutMode::Standard,
        None if h >= 24 => LayoutMode::Stacked,
        None => LayoutMode::Mini,
    }
}

/// Width of the sidebar when the office can sit beside it at 1x or larger, else `None`.
/// The sidebar shrinks (down to `MIN_SIDEBAR`) before the office is allowed to drop below 1x.
fn sidebar_width(area: Rect, renderer: &IsometricStudioRenderer) -> Option<u16> {
    let body_rows = area.height.saturating_sub(CHROME_ROWS);
    let office_cols = renderer.cols_for_scale(1.0) + 2;
    let office_rows = renderer.rows_for_scale(1.0) + 2;
    if body_rows < office_rows.max(14) || area.width < office_cols + MIN_SIDEBAR {
        return None;
    }
    let preferred = (area.width * 3 / 10).clamp(MIN_SIDEBAR, MAX_SIDEBAR);
    Some(preferred.min(area.width - office_cols))
}

struct Palette {
    accent: Color,
    dim: Color,
    text: Color,
    border: Color,
    /// Background of the focused agent's TEAM row.
    focus_bg: Color,
}

fn palette(app: &App) -> Palette {
    if app.midnight_mode {
        Palette {
            accent: Color::Rgb(115, 239, 247),
            dim: Color::Rgb(86, 108, 134),
            text: Color::Rgb(220, 226, 240),
            border: Color::Rgb(59, 70, 105),
            focus_bg: Color::Rgb(36, 48, 78),
        }
    } else {
        Palette {
            accent: Color::Rgb(255, 154, 190),
            dim: Color::Rgb(120, 128, 150),
            text: Color::Rgb(236, 230, 220),
            border: Color::Rgb(92, 84, 110),
            focus_bg: Color::Rgb(70, 58, 84),
        }
    }
}

fn panel<'a>(title: &'a str, p: &Palette) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ))
}

#[cfg(test)]
pub fn draw(f: &mut Frame, app: &App, renderer: &mut IsometricStudioRenderer) {
    let _ = draw_with_hits(f, app, renderer);
}

pub fn draw_with_hits(
    f: &mut Frame,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
) -> UiHitTargets {
    let mut hits = UiHitTargets::default();
    let p = palette(app);
    draw_screen(f, app, renderer, &mut hits);
    draw_overlay(f, f.area(), app, &p);
    // On top of everything, just above the prompt bar (its last 3 rows).
    let area = f.area();
    let above = Rect {
        height: area.height.saturating_sub(3),
        ..area
    };
    if !app.has_overlay() {
        draw_completions(f, above, app, &p);
    }
    hits
}

fn draw_screen(
    f: &mut Frame,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    hits: &mut UiHitTargets,
) {
    renderer.set_theme(if app.midnight_mode {
        Theme::Night
    } else {
        Theme::Day
    });
    let p = palette(app);
    let area = f.area();
    let mode = layout_mode(area, renderer);

    let [header, body, approval, prompt] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .areas(area);

    draw_header(f, header, app, &p, mode);
    draw_approval(f, approval, app, &p);
    draw_prompt(f, prompt, app, &p);

    if app.hide_sidebar && body.height >= 6 && body.width >= 20 {
        let [office, chips] = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .areas(body);
        draw_office(f, office, app, renderer, &p);
        draw_pipeline_chips(f, chips, app, &p);
        return;
    }

    match mode {
        LayoutMode::Wide | LayoutMode::Standard => {
            let sidebar = sidebar_width(area, renderer).unwrap_or(MIN_SIDEBAR);
            let [office, side] = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(1), Constraint::Length(sidebar)])
                .areas(body);
            draw_office(f, office, app, renderer, &p);

            let roster_rows = app.agents.len() as u16 + 2;
            // No stages, no panel: it comes back when one is added or sent by an event.
            let pipe_rows = match app.pipeline.len() as u16 {
                0 => 0,
                n => n + 2,
            };
            let [roster, pipe, log] = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(roster_rows),
                    Constraint::Length(pipe_rows),
                    Constraint::Min(3),
                ])
                .areas(side);
            draw_roster(f, roster, app, &p, mode == LayoutMode::Wide, hits);
            draw_pipeline_list(f, pipe, app, &p);
            draw_log(f, log, app, &p);
        }
        LayoutMode::Stacked => {
            // Give the office the largest crisp scale that leaves room for the panels.
            let panel_rows = (app.agents.len() as u16 + 2).max(6);
            let max_office = body.height.saturating_sub(panel_rows + 1);
            let scale =
                renderer.display_scale(body.width.saturating_sub(2), max_office.saturating_sub(2));
            let office_rows = (renderer.rows_for_scale(scale) + 2).min(max_office);
            let [office, chips, lower] = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(office_rows),
                    Constraint::Length(1),
                    Constraint::Min(3),
                ])
                .areas(body);
            draw_office(f, office, app, renderer, &p);
            draw_pipeline_chips(f, chips, app, &p);
            if lower.width >= 70 {
                let [roster, log] = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
                    .areas(lower);
                draw_roster(f, roster, app, &p, false, hits);
                draw_log(f, log, app, &p);
            } else {
                let roster_rows = (app.agents.len() as u16 + 2).min(lower.height);
                let [roster, log] = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(roster_rows), Constraint::Min(0)])
                    .areas(lower);
                draw_roster(f, roster, app, &p, false, hits);
                draw_log(f, log, app, &p);
            }
        }
        LayoutMode::Mini => {
            let roster_rows = (app.agents.len() as u16).min(body.height);
            // The inspected agent's latest news, on one line under its highlighted row.
            let card = app
                .focus
                .and_then(|i| agent_card(app, i, &p).pop())
                .filter(|_| body.height > roster_rows + 2);
            let [roster, card_row, chips, log] = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(roster_rows),
                    Constraint::Length(card.is_some().into()),
                    Constraint::Length(1),
                    Constraint::Min(0),
                ])
                .areas(body);
            if let Some(line) = card {
                f.render_widget(Paragraph::new(line), card_row);
            }
            for i in 0..(roster.height as usize).min(app.agents.len()) {
                hits.team_rows
                    .push((Rect::new(roster.x, roster.y + i as u16, roster.width, 1), i));
            }
            let lines: Vec<Line> = app
                .agents
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    let run = app.run_status.get(i).copied().unwrap_or((false, 0));
                    roster_line(a, run, &p, false, roster.width)
                })
                .collect();
            f.render_widget(Paragraph::new(lines), roster);
            draw_pipeline_chips(f, chips, app, &p);
            draw_log_lines(f, log, app, &p);
        }
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_usage_summary(u: &UsageStats) -> Option<String> {
    if u.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if u.cost_usd > 0.0 {
        parts.push(format!("${:.2}", u.cost_usd));
    }
    let total = u.total_tokens();
    if total > 0 {
        parts.push(format!("{} tok", format_tokens(total)));
    }
    Some(parts.join(" · "))
}

fn draw_header(f: &mut Frame, area: Rect, app: &App, p: &Palette, mode: LayoutMode) {
    let waiting = app.agents.iter().filter(|a| a.is_alert).count();
    let title_text = format!(" ✦ {} ", app.title);
    let agents_text = format!("{} agents", app.agents.len());
    let mut left = vec![
        Span::styled(
            title_text.clone(),
            Style::default()
                .fg(Color::Black)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(agents_text.clone(), Style::default().fg(p.text)),
    ];
    let mut used = title_text.chars().count() + 1 + agents_text.chars().count();
    if waiting > 0 {
        let w_text = format!(" · {waiting} waiting");
        used += w_text.chars().count();
        left.push(Span::styled(w_text, Style::default().fg(Color::Yellow)));
    }
    let usage = app.total_usage();
    if let Some(summary) = format_usage_summary(&usage) {
        let u_text = format!(" · {summary}");
        let color = match app.budget_usd {
            Some(b) if usage.cost_usd >= b => Color::Rgb(235, 95, 110),
            Some(b) if usage.cost_usd >= b * 0.8 => Color::Yellow,
            _ => p.dim,
        };
        used += u_text.chars().count();
        left.push(Span::styled(u_text, Style::default().fg(color)));
    }
    f.render_widget(Paragraph::new(Line::from(left)), area);

    let room = (area.width as usize).saturating_sub(used + 1);
    let keys = hotkey_hint(app);
    let hints = [
        format!(
            "{keys} move  [Tab] inspect  [o] out  [d] diff  [g] gate  [c] coffee  [t] theme  [p] mode  [z] zoom  [q] quit "
        ),
        format!(
            "{keys} move  [Tab] inspect  [o] out  [d] diff  [t] theme  [p] mode  [z] zoom  [q] quit "
        ),
        format!("{keys} move  [o] out  [d] diff  [g] gate  [t] theme  [z] zoom  [q] quit "),
        format!("{keys} move  [g] gate  [t] theme  [z] zoom  [q] quit "),
        format!("{keys} [o] [d] [t] theme [z] [q] quit "),
        "[t] theme [q] quit ".to_string(),
        "[q] ".to_string(),
    ];
    if let Some(h) = hints.iter().find(|h| h.chars().count() <= room) {
        let theme = if app.midnight_mode { "☾ " } else { "☀ " };
        let text = if mode == LayoutMode::Mini {
            h.to_string()
        } else {
            format!("{theme}{h}")
        };
        if text.chars().count() <= room {
            f.render_widget(
                Paragraph::new(Span::styled(text, Style::default().fg(p.dim)))
                    .alignment(Alignment::Right),
                area,
            );
        }
    }
}

/// The agents' hotkeys for the header, e.g. `[1-3]`, or `[1..n]` when there are none.
fn hotkey_hint(app: &App) -> String {
    let keys: Vec<char> = app.agents.iter().filter_map(|a| a.hotkey).collect();
    match keys.as_slice() {
        [] => "[1..n]".to_string(),
        [k] => format!("[{k}]"),
        [first, .., last] if keys.windows(2).all(|w| w[1] as u32 == w[0] as u32 + 1) => {
            format!("[{first}-{last}]")
        }
        _ => format!("[{}]", keys.iter().collect::<String>()),
    }
}

fn draw_office(
    f: &mut Frame,
    area: Rect,
    app: &App,
    renderer: &mut IsometricStudioRenderer,
    p: &Palette,
) {
    let mode = renderer.protocol_name();
    let title = if mode == "Diorama" {
        "OFFICE".to_string()
    } else {
        format!("OFFICE · {mode}")
    };
    let mut block = panel(&title, p);
    // Render active agents' speech bubbles on the OFFICE bottom border so graphics-protocol
    // cells (Kitty/Sixel/iTerm2) inside the diorama are never overwritten or corrupted.
    let bubbles: Vec<(&IsometricAgent, &str)> = app
        .agents
        .iter()
        .zip(&app.info)
        .filter(|(a, _)| a.station != Station::Lounge)
        .filter_map(|(a, info)| info.bubble.as_ref().map(|b| (a, b.text.as_str())))
        .take(2)
        .collect();
    if !bubbles.is_empty() && area.width >= 20 {
        let max_budget = area.width.saturating_sub(4) as usize;
        let per = (max_budget / bubbles.len()).saturating_sub(2);
        let mut spans = vec![Span::raw(" ")];
        for (idx, (a, text)) in bubbles.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled(" · ", Style::default().fg(p.border)));
            }
            spans.push(Span::styled("● ", Style::default().fg(swatch(a))));
            spans.push(Span::styled(
                format!("{}: ", a.name),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ));
            let text_room = per.saturating_sub(a.name.chars().count() + 4);
            spans.push(Span::styled(
                truncate(text, text_room.max(6)),
                Style::default().fg(p.dim),
            ));
        }
        spans.push(Span::raw(" "));
        block = block.title_bottom(Line::from(spans));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    renderer.render(
        f,
        inner,
        &app.agents,
        app.tick,
        app.midnight_mode,
        app.current_approval().is_some(),
    );
}

fn agent_status(a: &IsometricAgent) -> (&'static str, Color) {
    if a.is_alert {
        ("waiting", Color::Yellow)
    } else {
        match a.anim {
            AnimState::Walk => ("walking", Color::Rgb(115, 239, 247)),
            AnimState::Work => ("working", Color::Rgb(167, 240, 112)),
            AnimState::Idle => ("resting", Color::Rgb(148, 176, 194)),
        }
    }
}

fn station_label(station: Station) -> &'static str {
    match station {
        Station::Whiteboard => "whiteboard",
        Station::DevDesk => "desk",
        Station::ServerRack => "servers",
        Station::ApprovalGate => "gate",
        Station::Lounge => "lounge",
    }
}

fn swatch(a: &IsometricAgent) -> Color {
    a.outfit.to_ratatui()
}

fn roster_line<'a>(
    a: &'a IsometricAgent,
    run: (bool, usize),
    p: &Palette,
    wide: bool,
    width: u16,
) -> Line<'a> {
    let (status, scol) = agent_status(a);
    let marker = if a.focused { "›" } else { " " };
    let mut spans = vec![
        Span::styled(
            marker,
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("▐█▌", Style::default().fg(swatch(a))),
        Span::styled(
            format!(" {:<5}", a.name),
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {:<8}", status), Style::default().fg(scol)),
    ];
    if width >= 30 {
        spans.push(Span::styled(
            format!(" {}", station_label(a.station)),
            Style::default().fg(p.dim),
        ));
    }
    if let Some(h) = a.harness {
        spans.push(Span::styled(
            format!(" {}", h.as_str()),
            Style::default().fg(p.dim).add_modifier(Modifier::ITALIC),
        ));
    }
    // A run Hakoniwa started (`/run`), and prompts waiting behind it.
    match run {
        (false, 0) => {}
        (running, queued) => {
            let mut badge = String::from(if running { " ▶" } else { " " });
            if queued > 0 {
                badge.push_str(&format!("+{queued}"));
            }
            spans.push(Span::styled(
                badge,
                Style::default()
                    .fg(Color::Rgb(56, 183, 100))
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    if wide {
        spans.push(Span::styled(
            format!("  {}", a.role),
            Style::default().fg(p.dim),
        ));
    }
    let line = Line::from(spans);
    if a.focused {
        line.style(Style::default().bg(p.focus_bg))
    } else {
        line
    }
}

fn draw_roster(
    f: &mut Frame,
    area: Rect,
    app: &App,
    p: &Palette,
    wide: bool,
    hits: &mut UiHitTargets,
) {
    let block = panel("TEAM", p);
    let inner = block.inner(area);
    for i in 0..(inner.height as usize).min(app.agents.len()) {
        hits.team_rows
            .push((Rect::new(inner.x, inner.y + i as u16, inner.width, 1), i));
    }
    let lines: Vec<Line> = app
        .agents
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let run = app.run_status.get(i).copied().unwrap_or((false, 0));
            roster_line(a, run, p, wide, inner.width)
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn stage_style(s: StageStatus, p: &Palette) -> (&'static str, Style) {
    match s {
        StageStatus::Done => ("✓", Style::default().fg(Color::Rgb(56, 183, 100))),
        StageStatus::Active => (
            "▶",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        StageStatus::Pending => ("·", Style::default().fg(p.dim)),
        StageStatus::Failed => ("✗", Style::default().fg(Color::Rgb(177, 62, 83))),
    }
}

fn draw_pipeline_list(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let lines: Vec<Line> = app
        .pipeline
        .iter()
        .map(|s| {
            let (icon, style) = stage_style(s.status, p);
            Line::from(vec![
                Span::styled(format!(" {icon} "), style),
                Span::styled(s.name.as_str(), style),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(panel("PIPELINE", p)), area);
}

fn draw_pipeline_chips(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let mut spans = vec![Span::raw(" ")];
    for (k, s) in app.pipeline.iter().enumerate() {
        if k > 0 {
            spans.push(Span::styled(" → ", Style::default().fg(p.border)));
        }
        let (icon, style) = stage_style(s.status, p);
        spans.push(Span::styled(format!("{icon} {}", s.name), style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Tags wider than this are cut, so one long name can't push every message right.
const MAX_TAG_WIDTH: usize = 12;
/// Narrower than this, a message keeps the whole row and the time is left out.
const MIN_MESSAGE_WIDTH: usize = 16;

/// A log line's leading `[Tag]`, and the message after it.
fn split_tag(text: &str) -> Option<(&str, &str)> {
    let (tag, msg) = text.strip_prefix('[')?.split_once(']')?;
    Some((tag, msg.trim_start()))
}

fn names_agent(a: &IsometricAgent, tag: &str) -> bool {
    a.id.eq_ignore_ascii_case(tag) || a.name.eq_ignore_ascii_case(tag)
}

/// A tag names an outcome (green or red) or an agent (its TEAM outfit colour).
fn tag_color(tag: &str, agents: &[IsometricAgent], p: &Palette) -> Color {
    match tag {
        "APPROVED" | "AUTO-APPROVED" => Color::Rgb(56, 183, 100),
        "REJECTED" => Color::Rgb(177, 62, 83),
        _ => agents
            .iter()
            .find(|a| names_agent(a, tag))
            .map_or(p.accent, swatch),
    }
}

/// The text after `[Tag]` is about one agent; filtered to that agent, the tag says nothing.
fn shown_tag<'a>(
    e: &'a LogEntry,
    agents: &[IsometricAgent],
    focus: Option<usize>,
) -> Option<(&'a str, &'a str)> {
    let (tag, msg) = split_tag(&e.text)?;
    let own = focus
        .and_then(|i| agents.get(i))
        .is_some_and(|a| names_agent(a, tag));
    Some((if own { "" } else { tag }, msg))
}

/// Splits `text` into rows at most `width` columns wide, breaking between words and inside
/// a word only when it alone is too wide. Runs of spaces become one.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut row_w = 0;
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let word_w = unicode_width::UnicodeWidthStr::width(word);
        let gap = usize::from(!row.is_empty());
        if row_w + gap + word_w <= width {
            if gap == 1 {
                row.push(' ');
            }
            row.push_str(word);
            row_w += gap + word_w;
            continue;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
            row_w = 0;
        }
        for c in word.chars() {
            let w = c.width().unwrap_or(0);
            if row_w + w > width && !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
            }
            row.push(c);
            row_w += w;
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// The columns of one activity log view: a short time when there's room, then a tag column
/// as wide as the widest tag in view, then the message, wrapped under itself.
struct LogLayout {
    time: bool,
    tag_width: usize,
    message_width: usize,
}

impl LogLayout {
    fn new(
        entries: &[&LogEntry],
        agents: &[IsometricAgent],
        focus: Option<usize>,
        width: u16,
    ) -> Self {
        let width = width as usize;
        let tag_width = entries
            .iter()
            .filter_map(|e| shown_tag(e, agents, focus))
            .map(|(tag, _)| unicode_width::UnicodeWidthStr::width(tag).min(MAX_TAG_WIDTH))
            .max()
            .unwrap_or(0);
        let tag_col = if tag_width > 0 { tag_width + 1 } else { 0 };
        // "HH:MM " is 6 columns; give it up before the message gets too narrow.
        let time = width >= 6 + tag_col + MIN_MESSAGE_WIDTH;
        let used = if time { 6 } else { 0 } + tag_col;
        Self {
            time,
            tag_width,
            message_width: width.saturating_sub(used).max(1),
        }
    }

    /// Columns before the message: where continuation rows start.
    fn indent(&self, tagged: bool) -> usize {
        let time = if self.time { 6 } else { 0 };
        if tagged && self.tag_width > 0 {
            time + self.tag_width + 1
        } else {
            time
        }
    }
}

/// The rows one log entry takes in `layout`: its first row carries the time and tag, the
/// rest are indented under the message.
fn log_entry_rows<'a>(
    e: &'a LogEntry,
    layout: &LogLayout,
    agents: &[IsometricAgent],
    focus: Option<usize>,
    p: &Palette,
) -> Vec<Line<'a>> {
    let tagged = shown_tag(e, agents, focus);
    let (msg, msg_style) = match tagged {
        Some((_, msg)) => (msg, Style::default().fg(p.text)),
        None => (e.text.as_str(), Style::default().fg(p.dim)),
    };
    let indent = layout.indent(tagged.is_some());
    // An untagged line also gets the tag column for its message.
    let wrap_width = if tagged.is_some() {
        layout.message_width
    } else {
        layout.message_width + layout.indent(true) - indent
    };
    let mut rows = Vec::new();
    for (k, text) in wrap_words(msg, wrap_width).into_iter().enumerate() {
        let mut spans = Vec::new();
        if k == 0 {
            if layout.time {
                let hhmm = e.at.get(..5).unwrap_or(&e.at);
                spans.push(Span::styled(format!("{hhmm} "), Style::default().fg(p.dim)));
            }
            if let Some((tag, _)) = tagged.filter(|_| layout.tag_width > 0) {
                let w = layout.tag_width;
                spans.push(Span::styled(
                    format!("{:<w$} ", truncate(tag, w)),
                    Style::default()
                        .fg(tag_color(tag, agents, p))
                        .add_modifier(Modifier::BOLD),
                ));
            }
        } else {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        spans.push(Span::styled(text, msg_style));
        rows.push(Line::from(spans));
    }
    rows
}

/// The last `height` rows of `entries` laid out `width` columns wide, oldest at the top.
fn log_rows<'a>(
    entries: &[&'a LogEntry],
    agents: &[IsometricAgent],
    focus: Option<usize>,
    width: u16,
    height: usize,
    p: &Palette,
) -> Vec<Line<'a>> {
    // Each entry takes at least a row, so only the last `height` can be on screen.
    let in_view = &entries[entries.len().saturating_sub(height)..];
    let layout = LogLayout::new(in_view, agents, focus, width);
    let mut rows: Vec<Line> = Vec::new();
    // Newest first, stopping once the area is full: older entries wouldn't show.
    for e in entries.iter().rev() {
        if rows.len() >= height {
            break;
        }
        let mut entry = log_entry_rows(e, &layout, agents, focus, p);
        entry.reverse();
        rows.extend(entry);
    }
    rows.truncate(height);
    rows.reverse();
    rows
}

/// "45s", "3m12s", "1h04m".
fn short_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

/// The inspector card for agent `i`: who, where and for how long, branch, and its work.
fn agent_card<'a>(app: &'a App, i: usize, p: &Palette) -> Vec<Line<'a>> {
    let a = &app.agents[i];
    let info = &app.info[i];
    let bold = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(p.dim);

    let mut who = vec![Span::styled(a.name.as_str(), bold)];
    if !a.role.is_empty() {
        who.push(Span::styled(format!(" · {}", a.role), dim));
    }
    if let Some(h) = a.harness {
        who.push(Span::styled(format!(" · {}", h.as_str()), dim));
    }

    let (status, scol) = agent_status(a);
    let mut place = vec![
        Span::styled(status, Style::default().fg(scol)),
        Span::styled(format!(" at {}", station_label(a.station)), dim),
    ];
    if let Some(d) = app.station_duration(i) {
        place.push(Span::styled(format!(" for {}", short_duration(d)), dim));
    }

    let mut lines = vec![Line::from(who), Line::from(place)];
    match (&info.branch, &info.worktree) {
        (None, None) => {}
        (branch, worktree) => {
            let mut s = String::new();
            if let Some(b) = branch {
                s.push_str(&format!("branch {b}"));
            }
            if let Some(w) = worktree {
                if !s.is_empty() {
                    s.push_str(" · ");
                }
                s.push_str(&format!("worktree {}", w.display()));
            }
            lines.push(Line::from(Span::styled(s, dim)));
        }
    }

    if !info.usage.is_empty() {
        let mut parts = Vec::new();
        if info.usage.input_tokens > 0 || info.usage.output_tokens > 0 {
            parts.push(format!(
                "{} in · {} out",
                format_tokens(info.usage.input_tokens),
                format_tokens(info.usage.output_tokens)
            ));
        }
        if info.usage.cost_usd > 0.0 {
            parts.push(format!("${:.2}", info.usage.cost_usd));
        }
        if !parts.is_empty() {
            lines.push(Line::from(Span::styled(parts.join(" · "), dim)));
        }
    }

    let run = app.run_status.get(i).copied().unwrap_or((false, 0));
    let green = Style::default().fg(Color::Rgb(56, 183, 100));
    let red = Style::default().fg(Color::Rgb(177, 62, 83));
    let work = match (run, &info.last_run) {
        ((true, queued), _) => {
            let more = if queued > 0 {
                format!(" (+{queued} queued)")
            } else {
                String::new()
            };
            Some(Line::from(Span::styled(format!("▶ running{more}"), green)))
        }
        (_, Some(rec)) if rec.cancelled => {
            Some(Line::from(Span::styled("■ last run cancelled", dim)))
        }
        (_, Some(rec)) if rec.ok => {
            let text = rec
                .result
                .as_deref()
                .and_then(|r| r.lines().find(|l| !l.trim().is_empty()));
            Some(Line::from(vec![
                Span::styled("✓ ", green),
                Span::styled(
                    text.unwrap_or("last run done").trim().to_string(),
                    Style::default().fg(p.text),
                ),
            ]))
        }
        (_, Some(rec)) => {
            let code = rec
                .exit_code
                .map_or(String::new(), |c| format!(" (exit {c})"));
            Some(Line::from(Span::styled(
                format!("✗ last run failed{code}"),
                red,
            )))
        }
        _ => None,
    };
    lines.extend(work);
    lines
}

fn draw_log(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let mut title = match app.focus {
        Some(i) => format!("ACTIVITY · {}", app.agents[i].name),
        None => "ACTIVITY".to_string(),
    };
    if app.log_scroll > 0 {
        title.push_str(&format!(" ↑{}", app.log_scroll));
    }
    let mut block = panel(&title, p);
    if app.focus.is_some() && area.width >= 24 {
        block = block.title_bottom(
            Line::from(Span::styled(
                " [o] output · [d] diff ",
                Style::default().fg(p.dim),
            ))
            .right_aligned(),
        );
    }
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(i) = app.focus else {
        return draw_log_lines(f, inner, app, p);
    };
    // The card first, leaving at least two rows for the agent's log.
    let card = agent_card(app, i, p);
    let card_rows = (card.len() as u16).min(inner.height.saturating_sub(3));
    if card_rows == 0 {
        return draw_log_lines(f, inner, app, p);
    }
    let [card_area, rule, log] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(card_rows),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(inner);
    f.render_widget(Paragraph::new(card), card_area);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(rule.width as usize),
            Style::default().fg(p.border),
        ))),
        rule,
    );
    draw_log_lines(f, log, app, p);
}

/// Shows the log entries in view (all, or the focused agent's) that fit, wrapped, oldest at
/// the top, ending `log_scroll` entries above the newest.
fn draw_log_lines(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let entries = app.visible_logs();
    let end = entries.len().saturating_sub(app.log_scroll);
    let rows = log_rows(
        &entries[..end],
        &app.agents,
        app.focus,
        area.width,
        area.height as usize,
        p,
    );
    f.render_widget(Paragraph::new(rows), area);
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max <= 1 {
        "…".chars().take(max).collect()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

/// The keys that answer `req`, as wide as fits. `[A]` is there only if it can make a rule, and
/// `[S]` if there is more than one to choose from.
fn approval_keys(app: &App, req: &crate::app::ApprovalRequest, w: usize) -> String {
    let widest = |all: [(usize, &str); 3]| {
        let fits = all.iter().find(|(min, _)| w >= *min);
        fits.map_or(String::new(), |(_, keys)| keys.to_string())
    };
    if app.can_change_scope(req) {
        return scope_keys(app, req, w);
    }
    if app.can_always_allow(req) {
        return widest([
            (86, "  [Y] approve  [N] reject  [A] always  [d] diff "),
            (68, "  [Y] ok  [N] no  [A] always  [d] diff "),
            (0, " [Y]/[N]/[A]/[d] "),
        ]);
    }
    widest([
        (70, "  [Y] approve  [N] reject  [d] diff "),
        (0, " [Y]/[N]/[d] "),
        (0, ""),
    ])
}

/// The keys for a request whose `[A]` has several scopes, always naming the chosen one.
fn scope_keys(app: &App, req: &crate::app::ApprovalRequest, w: usize) -> String {
    let scope = match app.chosen_rule(req) {
        Ok(rule @ crate::allow::AllowPattern::ShellPrefix(_)) => truncate(&rule.scope(), 32),
        _ => "exact".to_string(),
    };
    if w >= 110 {
        format!("  [Y] approve  [N] reject  [A] always ({scope})  [S] scope  [d] diff ")
    } else if w >= 68 {
        format!("  [Y]/[N]  [A] always ({scope})  [S] scope ")
    } else {
        format!(" [Y]/[N] [A] {scope} [S] ")
    }
}

fn draw_approval(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let w = area.width as usize;
    let line = if let Some(req) = app.current_approval() {
        let badge = match app.approval_count() {
            1 => " ⚠ APPROVAL ".to_string(),
            n => format!(" ⚠ APPROVAL 1/{n} "),
        };
        let keys = approval_keys(app, req, w);
        let budget = w.saturating_sub(badge.chars().count() + keys.chars().count() + 1);
        let detail = if budget > req.summary.chars().count() + req.branch.chars().count() + 4 {
            format!(" {} ({})", req.summary, req.branch)
        } else {
            format!(" {}", truncate(&req.summary, budget.saturating_sub(1)))
        };
        Line::from(vec![
            Span::styled(
                badge,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(detail, Style::default().fg(p.text)),
            Span::styled(keys, Style::default().fg(Color::Yellow)),
        ])
    } else {
        // The agents' configured commands, then the built-ins.
        let mut cmds: Vec<&str> = app
            .agents
            .iter()
            .filter_map(|a| a.command.as_deref())
            .collect();
        if app.agents.iter().any(|a| a.harness.is_some()) {
            cmds.extend(["/run", "/diff", "/output"]);
        }
        cmds.extend(["/move", "/gate", "/coffee"]);
        Line::from(Span::styled(
            truncate(
                &format!(
                    " ✓ No pending approvals · live bridge: hakoniwa emit · try {}",
                    cmds.join(" ")
                ),
                w,
            ),
            Style::default().fg(p.dim),
        ))
    };
    f.render_widget(Paragraph::new(line), area);
}

fn centered_modal(area: Rect, pct_w: u16, pct_h: u16) -> Rect {
    // At least 24×8, but never more than the area: `clamp` would panic when the area is
    // smaller than that minimum.
    let w = ((area.width as u32 * pct_w as u32 / 100) as u16)
        .max(24)
        .min(area.width);
    let h = ((area.height as u32 * pct_h as u32 / 100) as u16)
        .max(8)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn draw_overlay(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    if area.width < 12 || area.height < 6 {
        return;
    }
    match &app.overlay {
        Overlay::None => {}
        Overlay::Output {
            agent_idx,
            scroll,
            follow,
        } => {
            let Some(agent) = app.agents.get(*agent_idx) else {
                return;
            };
            let output = &app.info[*agent_idx].output;
            let modal = centered_modal(area, 86, 80);
            let title = if *scroll > 0 {
                format!(
                    " OUTPUT · {} ({} lines, ↑{}) ",
                    agent.name,
                    output.len(),
                    scroll
                )
            } else if *follow {
                format!(" OUTPUT · {} ({} lines · live) ", agent.name, output.len())
            } else {
                format!(" OUTPUT · {} ({} lines) ", agent.name, output.len())
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(p.accent))
                .title(Span::styled(
                    title,
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(
                    Line::from(Span::styled(
                        " ↑↓/PgUp/PgDn scroll · End live · [o]/[Esc] close ",
                        Style::default().fg(p.dim),
                    ))
                    .right_aligned(),
                );
            let inner = block.inner(modal);
            let lines: Vec<Line> = if output.is_empty() {
                vec![Line::from(Span::styled(
                    format!(
                        "No live stream output captured yet for {}. Start a run with /run @{} <prompt>.",
                        agent.name, agent.id
                    ),
                    Style::default().fg(p.dim),
                ))]
            } else {
                let end = output.len().saturating_sub(*scroll);
                let start = end.saturating_sub(inner.height as usize);
                output
                    .iter()
                    .skip(start)
                    .take(end.saturating_sub(start))
                    .map(|l| {
                        let style = if l.starts_with("─── ▶") {
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
                        } else if l.starts_with("[tool]") {
                            Style::default().fg(Color::Rgb(115, 239, 247))
                        } else {
                            Style::default().fg(p.text)
                        };
                        Line::from(Span::styled(l.as_str(), style))
                    })
                    .collect()
            };
            f.render_widget(Clear, modal);
            f.render_widget(block, modal);
            f.render_widget(Paragraph::new(lines), inner);
        }
        Overlay::Diff {
            title,
            loading,
            branch,
            lines,
            scroll,
            error,
            ..
        } => {
            let modal = centered_modal(area, 88, 84);
            let heading = if *loading {
                format!(" {title} · loading… ")
            } else if !branch.is_empty() {
                format!(" {title} ({branch}) ")
            } else {
                format!(" {title} ")
            };
            let hint = if app.current_approval().is_some() {
                " ↑↓/PgUp/PgDn scroll · [r] refresh · [Y]/[N]/[A] gate · [d]/[Esc] close "
            } else {
                " ↑↓/PgUp/PgDn scroll · [r] refresh · [d]/[Esc] close "
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(p.accent))
                .title(Span::styled(
                    heading,
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(
                    Line::from(Span::styled(hint, Style::default().fg(p.dim))).right_aligned(),
                );
            let inner = block.inner(modal);
            let rendered: Vec<Line> = if *loading {
                vec![Line::from(Span::styled(
                    "Running git status & git diff…",
                    Style::default().fg(p.dim),
                ))]
            } else if let Some(err) = error {
                vec![Line::from(Span::styled(
                    err.as_str(),
                    Style::default().fg(Color::Rgb(215, 85, 100)),
                ))]
            } else {
                lines
                    .iter()
                    .skip(*scroll)
                    .take(inner.height as usize)
                    .map(|l| {
                        let style = match l.kind {
                            DiffLineKind::FileHeader => {
                                Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
                            }
                            DiffLineKind::Hunk => Style::default().fg(Color::Rgb(115, 239, 247)),
                            DiffLineKind::Added => Style::default().fg(Color::Rgb(56, 183, 100)),
                            DiffLineKind::Removed => Style::default().fg(Color::Rgb(215, 85, 100)),
                            DiffLineKind::Meta => Style::default().fg(Color::Yellow),
                            DiffLineKind::Context => Style::default().fg(p.text),
                        };
                        Line::from(Span::styled(l.text.as_str(), style))
                    })
                    .collect()
            };
            f.render_widget(Clear, modal);
            f.render_widget(block, modal);
            f.render_widget(Paragraph::new(rendered), inner);
        }
    }
}

/// The most completions shown at once; the list scrolls to keep the highlight in view.
const COMPLETION_ROWS: usize = 8;

/// The prompt bar's completion list, drawn at the bottom of `above` (the screen over the
/// prompt bar), as wide as it needs to be.
fn draw_completions(f: &mut Frame, above: Rect, app: &App, p: &Palette) {
    let list = app.completions();
    let rows = list
        .len()
        .min(COMPLETION_ROWS)
        .min(above.height.saturating_sub(2) as usize);
    if rows == 0 || above.width < 12 {
        return;
    }
    let sel = app.completion_index(list.len());
    let first = sel.saturating_sub(rows - 1);
    let text_w = list
        .iter()
        .map(|c| c.text.chars().count())
        .max()
        .unwrap_or(0);
    let detail_w = list
        .iter()
        .map(|c| c.detail.chars().count())
        .max()
        .unwrap_or(0);
    let width = ((text_w + detail_w + 5) as u16)
        .clamp(28, 90)
        .min(above.width);
    let area = Rect {
        x: above.x,
        y: above.y + above.height - rows as u16 - 2,
        width,
        height: rows as u16 + 2,
    };
    let more = if list.len() > rows {
        format!(" {}/{} ", sel + 1, list.len())
    } else {
        String::new()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border))
        .title(Span::styled(
            " Tab complete · ↑↓ choose ",
            Style::default().fg(p.dim),
        ))
        .title_bottom(Line::from(Span::styled(more, Style::default().fg(p.dim))).right_aligned());
    let inner = block.inner(area);
    let lines: Vec<Line> = list[first..first + rows]
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let chosen = first + i == sel;
            let line = Line::from(vec![
                Span::styled(
                    format!("{:<text_w$}", c.text),
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {}", c.detail), Style::default().fg(p.dim)),
            ]);
            if chosen {
                line.style(Style::default().bg(p.focus_bg))
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_prompt(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.accent));
    let inner = block.inner(area);
    // Keep the end of long input visible.
    let room = (inner.width as usize).saturating_sub(3);
    let shown: String = {
        let n = app.input.chars().count();
        app.input.chars().skip(n.saturating_sub(room)).collect()
    };
    let line = Line::from(vec![
        Span::styled(
            "› ",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(shown.clone(), Style::default().fg(p.text)),
        Span::styled(
            if app.tick % 30 < 15 { "▏" } else { " " },
            Style::default().fg(p.accent),
        ),
    ]);
    f.render_widget(Paragraph::new(line).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StudioConfig;
    use ratatui::{Terminal, backend::TestBackend};
    use unicode_width::UnicodeWidthStr;

    fn renderer() -> IsometricStudioRenderer {
        IsometricStudioRenderer::with_picker(
            &StudioConfig::default(),
            crate::studio_renderer::fixed_picker(1, 2),
        )
    }

    #[test]
    fn layout_mode_tracks_terminal_size() {
        let r = renderer();
        let mode = |w, h| layout_mode(Rect::new(0, 0, w, h), &r);
        assert_eq!(mode(30, 10), LayoutMode::Mini);
        assert_eq!(mode(80, 20), LayoutMode::Mini);
        assert_eq!(mode(80, 50), LayoutMode::Stacked);
        assert_eq!(mode(130, 40), LayoutMode::Standard);
        assert_eq!(mode(140, 45), LayoutMode::Wide);
        assert_eq!(mode(200, 50), LayoutMode::Wide);
    }

    #[test]
    fn every_render_mode_draws_inside_the_layout() {
        let app = App::from_config(&StudioConfig::default());
        let mut r = renderer();
        for _ in 0..6 {
            for (w, h) in [(60, 20), (100, 26), (160, 48)] {
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &app, &mut r)).unwrap();
            }
            r.cycle_protocol_offline();
        }
    }

    #[test]
    fn the_team_panel_shows_each_agents_harness() {
        let cfg = crate::config::StudioConfig::parse_toml(
            "[[agents]]\nid = \"sora\"\nharness = \"claude\"\n\n[[agents]]\nid = \"ren\"\nharness = \"gemini\"\n",
        )
        .unwrap();
        let app = App::from_config(&cfg);
        let mut r = renderer();
        let mut term = Terminal::new(TestBackend::new(160, 48)).unwrap();
        term.draw(|f| draw(f, &app, &mut r)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            screen.contains("claude"),
            "harness missing from the TEAM panel"
        );
        assert!(
            screen.contains("gemini"),
            "harness missing from the TEAM panel"
        );
    }

    #[test]
    fn the_team_panel_marks_running_and_queued_agents() {
        let cfg = crate::config::StudioConfig::parse_toml(
            "[[agents]]\nid = \"sora\"\nharness = \"claude\"\n\n[[agents]]\nid = \"ren\"\nharness = \"claude\"\n",
        )
        .unwrap();
        let mut app = App::from_config(&cfg);
        let mut r = renderer();
        let screen = |app: &App, r: &mut IsometricStudioRenderer| {
            let mut term = Terminal::new(TestBackend::new(160, 48)).unwrap();
            term.draw(|f| draw(f, app, r)).unwrap();
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        let before = screen(&app, &mut r);
        assert!(!before.contains("claude ▶"));
        app.run_status = vec![(true, 2), (false, 0)];
        let s = screen(&app, &mut r);
        assert!(s.contains("claude ▶+2"), "running badge missing");
        assert_eq!(
            s.matches('▶').count(),
            before.matches('▶').count() + 1,
            "only the running agent is marked"
        );
    }

    fn screen(app: &App, r: &mut IsometricStudioRenderer, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app, r)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn inspected_team() -> App {
        let cfg = crate::config::StudioConfig::parse_toml(
            "[[agents]]\nid = \"sora\"\nname = \"Sora\"\nrole = \"dev\"\nharness = \"claude\"\n\n[[agents]]\nid = \"ren\"\nname = \"Ren\"\n",
        )
        .unwrap();
        let mut app = App::from_config(&cfg);
        app.push_log("[Ren] unrelated work".into());
        app.push_log("[Sora] wrote the parser".into());
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(
            crate::dispatch::RunRecord {
                v: 1,
                agent: "sora".into(),
                run_id: None,
                prompt: "p".into(),
                ok: true,
                cancelled: false,
                session_id: None,
                exit_code: Some(0),
                result: Some("\nParser shipped".into()),
                cost_usd: None,
                error: None,
                tag: None,
            },
        ));
        app.set_focus(Some(0));
        app
    }

    #[test]
    fn the_inspector_shows_the_agents_card_and_only_its_log() {
        let app = inspected_team();
        let mut r = renderer();
        let s = screen(&app, &mut r, 160, 48);
        assert!(s.contains("ACTIVITY · Sora"), "{s}");
        assert!(s.contains("Sora · dev · claude"), "card heading");
        assert!(s.contains("✓ Parser shipped"), "last run result");
        assert!(s.contains("wrote the parser"));
        assert!(
            !s.contains("unrelated work"),
            "other agents' lines are hidden"
        );
        assert!(s.contains("›▐█▌"), "the TEAM row is marked");
    }

    #[test]
    fn the_log_shows_times_and_a_scroll_marker() {
        let mut app = inspected_team();
        app.set_focus(None);
        let mut r = renderer();
        let s = screen(&app, &mut r, 160, 48);
        let at = app.logs.back().unwrap().at.clone();
        // Hours and minutes: seconds cost room the message needs.
        assert!(s.contains(&format!("{} ", &at[..5])), "time column");
        assert!(!s.contains(&format!("{at} ")), "no seconds");
        assert!(!s.contains('↑'));
        app.scroll_log(2);
        let s = screen(&app, &mut r, 160, 48);
        assert!(s.contains("ACTIVITY ↑2"), "{s}");
    }

    fn log_entry(at: &str, agent: Option<usize>, text: &str) -> LogEntry {
        LogEntry {
            at: at.into(),
            agent,
            text: text.into(),
        }
    }

    fn row_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Two agents with distinct outfits, and the palette the log is drawn with.
    fn log_team() -> (App, Palette) {
        let cfg = crate::config::StudioConfig::parse_toml(
            "[[agents]]\nid = \"sora\"\nname = \"Sora\"\noutfit = \"#70C6FF\"\n\n\
             [[agents]]\nid = \"mina\"\nname = \"Mina\"\noutfit = \"#FF8AB3\"\n",
        )
        .unwrap();
        let app = App::from_config(&cfg);
        let p = palette(&app);
        (app, p)
    }

    #[test]
    fn words_wrap_between_words_and_only_a_too_long_word_is_split() {
        assert_eq!(
            wrap_words("Reading issue #12: login flow", 12),
            ["Reading", "issue #12:", "login flow"]
        );
        assert_eq!(wrap_words("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("a   b", 10), ["a b"]);
        assert_eq!(wrap_words("", 10), [""]);
        // Wide characters take two columns each.
        assert_eq!(
            wrap_words("日本語のテキスト", 6),
            ["日本語", "のテキ", "スト"]
        );
    }

    #[test]
    fn a_sidebar_log_wraps_instead_of_cutting_words() {
        let (app, p) = log_team();
        let e = log_entry(
            "23:01:55",
            Some(0),
            "[Sora] Reading issue #12: login flow, then writing docs/specs/login.md",
        );
        let rows = log_rows(&[&e], &app.agents, None, 40, 10, &p);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(text.len() > 1, "{text:?}");
        assert!(text.iter().all(|r| r.width() <= 40), "{text:?}");
        assert!(text[0].starts_with("23:01 Sora Reading"), "{text:?}");
        // Continuation rows start under the message, and every word arrives whole.
        let indent = "23:01 Sora ".len();
        for r in &text[1..] {
            assert!(r.starts_with(&" ".repeat(indent)), "{text:?}");
            assert!(!r[indent..].starts_with(' '), "{text:?}");
        }
        let words: Vec<&str> = text
            .iter()
            .enumerate()
            .flat_map(|(k, r)| r[if k == 0 { indent } else { 0 }..].split_whitespace())
            .collect();
        assert_eq!(
            words.join(" "),
            "Reading issue #12: login flow, then writing docs/specs/login.md"
        );
    }

    #[test]
    fn the_tag_column_fits_the_widest_tag_in_view() {
        let (app, p) = log_team();
        let a = log_entry("09:00:00", Some(0), "[Sora] hi");
        let b = log_entry("09:00:01", None, "[APPROVED] rm -rf target");
        let rows = log_rows(&[&a, &b], &app.agents, None, 40, 10, &p);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(text, ["09:00 Sora     hi", "09:00 APPROVED rm -rf target"]);
        // A wide tag scrolled out of view no longer widens the column.
        let rows = log_rows(&[&b, &a], &app.agents, None, 40, 1, &p);
        assert_eq!(row_text(&rows[0]), "09:00 Sora hi");
        // Untagged lines use the tag column for their message.
        let c = log_entry("09:00:02", None, "Pipeline finished");
        let rows = log_rows(&[&c], &app.agents, None, 40, 10, &p);
        assert_eq!(row_text(&rows[0]), "09:00 Pipeline finished");
    }

    #[test]
    fn the_focused_view_leaves_out_the_agents_own_name() {
        let (app, p) = log_team();
        let own = log_entry("09:00:00", Some(1), "[Mina] Wrote src/parser.rs");
        let gate = log_entry("09:00:01", Some(1), "[REJECTED] git push --force");
        let rows = log_rows(&[&own], &app.agents, Some(1), 40, 10, &p);
        assert_eq!(row_text(&rows[0]), "09:00 Wrote src/parser.rs");
        // A tag that isn't the agent still shows, and the agent's lines line up with it.
        let rows = log_rows(&[&own, &gate], &app.agents, Some(1), 40, 10, &p);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(
            text,
            [
                "09:00          Wrote src/parser.rs",
                "09:00 REJECTED git push --force"
            ]
        );
    }

    #[test]
    fn each_agents_tag_wears_its_outfit_colour() {
        let (app, p) = log_team();
        let entries = [
            log_entry("09:00:00", Some(0), "[Sora] a"),
            log_entry("09:00:00", Some(1), "[Mina] b"),
            log_entry("09:00:00", None, "[APPROVED] c"),
            log_entry("09:00:00", None, "[visitor] d"),
        ];
        let refs: Vec<&LogEntry> = entries.iter().collect();
        let rows = log_rows(&refs, &app.agents, None, 60, 10, &p);
        let tag_fg = |k: usize| rows[k].spans[1].style.fg;
        assert_eq!(tag_fg(0), Some(swatch(&app.agents[0])));
        assert_eq!(tag_fg(1), Some(swatch(&app.agents[1])));
        assert_ne!(tag_fg(0), tag_fg(1));
        assert_eq!(tag_fg(2), Some(Color::Rgb(56, 183, 100)));
        assert_eq!(tag_fg(3), Some(p.accent));
    }

    #[test]
    fn the_newest_rows_fill_the_bottom_and_scrolling_moves_by_entries() {
        let (app, p) = log_team();
        let entries: Vec<LogEntry> = (0..6)
            .map(|k| {
                log_entry(
                    "09:00:00",
                    Some(0),
                    &format!("[Sora] step {k} with a message long enough to wrap twice"),
                )
            })
            .collect();
        let refs: Vec<&LogEntry> = entries.iter().collect();
        let rows = log_rows(&refs, &app.agents, None, 30, 5, &p);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(text.len(), 5);
        assert!(text.iter().any(|r| r.contains("step 5")), "{text:?}");
        assert!(text.last().unwrap().contains("twice"), "{text:?}");
        // Scrolled up two entries (as `draw_log_lines` does): step 3 ends the view.
        let rows = log_rows(&refs[..4], &app.agents, None, 30, 5, &p);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(text.iter().any(|r| r.contains("step 3")), "{text:?}");
        assert!(!text.iter().any(|r| r.contains("step 4")), "{text:?}");
        assert!(text.last().unwrap().contains("twice"), "{text:?}");
    }

    #[test]
    fn a_narrow_log_drops_the_time_before_squeezing_the_message() {
        let (app, p) = log_team();
        let e = log_entry("09:00:00", Some(0), "[Sora] Reading the spec");
        let rows = log_rows(&[&e], &app.agents, None, 24, 10, &p);
        assert_eq!(row_text(&rows[0]), "Sora Reading the spec");
    }

    #[test]
    fn the_inspector_fits_every_layout() {
        let app = inspected_team();
        let mut r = renderer();
        for (w, h) in [
            (1, 1),
            (20, 8),
            (40, 14),
            (80, 24),
            (80, 50),
            (130, 40),
            (160, 48),
        ] {
            screen(&app, &mut r, w, h);
        }
        let mini = screen(&app, &mut r, 80, 24);
        assert!(
            mini.contains("✓ Parser shipped"),
            "Mini's one-line card: {mini}"
        );
    }

    #[test]
    fn typing_a_slash_lists_commands_above_the_prompt_bar() {
        let mut app = App::from_config(&StudioConfig::default());
        app.skills = crate::skills::SkillIndex {
            skills: vec![crate::skills::Skill {
                name: "grill".into(),
                description: "Ask hard questions".into(),
                source: crate::skills::Source::Project,
                claude: true,
                gemini: true,
                folder: std::path::PathBuf::new(),
            }],
        };
        let mut r = renderer();
        assert!(!screen(&app, &mut r, 160, 48).contains("Tab complete"));
        app.input = "/".into();
        let s = screen(&app, &mut r, 160, 48);
        assert!(s.contains("Tab complete"), "{s}");
        assert!(s.contains("start an agent's work"));
        let rows: Vec<&str> = s.lines().collect();
        // The prompt bar is the last 3 rows; the list's bottom border sits right above it.
        let n = rows.len();
        assert!(rows[n - 4].starts_with('╰'), "{}", rows[n - 4]);
        assert!(rows[n - 5].starts_with("│/"), "{}", rows[n - 5]);

        app.input = "/gr".into();
        let s = screen(&app, &mut r, 160, 48);
        assert!(
            s.contains("/grill") && s.contains("Ask hard questions"),
            "{s}"
        );
        assert!(s.contains("Tab complete · ↑↓ choose"), "the title fits");
        for (w, h) in [(1, 1), (12, 5), (20, 8), (40, 14), (80, 24)] {
            app.input = "/".into();
            screen(&app, &mut r, w, h);
        }
    }

    #[test]
    fn the_approval_bar_counts_queued_requests() {
        let mut app = App::from_config(&StudioConfig::default());
        for line in [
            r#"{"request_id":"r1","agent":"mina","approval":"Run cargo test"}"#,
            r#"{"request_id":"r2","agent":"ren","approval":"Push to main"}"#,
        ] {
            app.apply_event(crate::events::parse_jsonl_line(line).unwrap().unwrap());
        }
        let mut r = renderer();
        let mut term = Terminal::new(TestBackend::new(160, 48)).unwrap();
        term.draw(|f| draw(f, &app, &mut r)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("APPROVAL 1/2"), "queue position missing");
        assert!(screen.contains("Run cargo test"));
        assert!(
            !screen.contains("[A]"),
            "no [A] for a request that names no tool"
        );

        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(
            crate::events::parse_jsonl_line(
                r#"{"request_id":"r1","agent":"mina","approval":"Approve Bash: cargo test","tool":"Bash"}"#,
            )
            .unwrap()
            .unwrap(),
        );
        assert!(
            !screen_of(&app, &mut r, 160, 48).contains("[A]"),
            "no [A] for a shell request that names no command"
        );

        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(
            crate::events::parse_jsonl_line(
                r#"{"request_id":"r1","agent":"mina","approval":"Approve Bash: cargo test","tool":"Bash","command":"cargo test"}"#,
            )
            .unwrap()
            .unwrap(),
        );
        assert!(screen_of(&app, &mut r, 160, 48).contains("[A] always (exact)  [S] scope"));
        // The bar always names a rule wider than the exact command.
        app.cycle_scope();
        for w in [160, 90, 60] {
            let screen = screen_of(&app, &mut r, w, 48);
            assert!(screen.contains("cargo test …"), "{w}: {screen}");
        }

        // One word is no prefix, so there is nothing to choose.
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(
            crate::events::parse_jsonl_line(
                r#"{"request_id":"r1","agent":"mina","approval":"Wants to run make","tool":"Bash","command":"make"}"#,
            )
            .unwrap()
            .unwrap(),
        );
        let screen = screen_of(&app, &mut r, 160, 48);
        assert!(
            screen.contains("[A] always") && !screen.contains("[S]"),
            "{screen}"
        );
    }

    #[test]
    fn a_hostile_approval_from_the_events_file_hides_nothing_in_the_bar() {
        let mut app = App::from_config(&StudioConfig::default());
        // As written to events.jsonl by any script: a bidi override in the summary, an OSC 52
        // clipboard write in the branch, and a command whose second line does the damage.
        app.apply_event(
            crate::events::parse_jsonl_line(
                r#"{"request_id":"r1","agent":"mina","approval":"Run \u202e~ fr- mr\u202c tests","branch":"main\u001b]52;c;cm0=\u0007","tool":"Bash","command":"cargo test\nrm -rf ~"}"#,
            )
            .unwrap()
            .unwrap(),
        );
        let mut r = renderer();
        let screen = screen_of(&app, &mut r, 200, 48);
        assert!(
            screen.contains("Run ⟨U+202E⟩~ fr- mr⟨U+202C⟩ tests"),
            "{screen}"
        );
        assert!(screen.contains("main␛]52;c;cm0=␇"), "{screen}");
        for hidden in ['\u{202e}', '\u{202c}', '\u{1b}', '\u{7}'] {
            assert!(!screen.contains(hidden), "{hidden:?} reached the screen");
        }
        // The command is kept as sent, and one with a second line can't be a rule.
        assert!(!screen.contains("[A]"), "{screen}");
        assert_eq!(
            app.current_approval().unwrap().command.as_deref(),
            Some("cargo test\nrm -rf ~")
        );
    }

    fn screen_of(app: &App, r: &mut IsometricStudioRenderer, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app, r)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn overlays_fit_terminals_smaller_than_their_minimum() {
        for (w, h) in [(20, 7), (12, 6), (23, 30), (80, 7)] {
            let area = Rect::new(0, 0, w, h);
            let m = centered_modal(area, 84, 80);
            assert!(m.width <= w && m.height <= h, "{w}x{h}: {m:?}");
        }
        assert_eq!(centered_modal(Rect::new(0, 0, 100, 40), 84, 80).width, 84);
        assert_eq!(centered_modal(Rect::new(0, 0, 25, 40), 50, 10).width, 24);

        // And the whole screen draws with an overlay open.
        let mut app = App::from_config(&StudioConfig::default());
        app.overlay = crate::app::Overlay::Output {
            agent_idx: 0,
            scroll: 0,
            follow: true,
        };
        let mut r = renderer();
        for (w, h) in [(20, 7), (23, 12), (40, 7)] {
            screen_of(&app, &mut r, w, h);
        }
    }

    #[test]
    fn draws_without_panicking_at_many_sizes() {
        let mut app = App::from_config(&StudioConfig::default());
        let mut r = renderer();
        for (w, h) in [
            (1, 1),
            (20, 8),
            (40, 14),
            (60, 20),
            (80, 24),
            (80, 50),
            (100, 30),
            (120, 40),
            (160, 48),
            (240, 70),
        ] {
            for (night, zoom) in [(false, false), (true, false), (false, true)] {
                app.midnight_mode = night;
                app.hide_sidebar = zoom;
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &app, &mut r)).unwrap();
                app.on_tick();
            }
        }
    }

    #[test]
    fn usage_meters_bubbles_hit_targets_and_modals_render_cleanly() {
        use crate::diff::{DiffLine, DiffLineKind, DiffResult};
        use crate::dispatch::{RunUpdate, UsageStats};

        let mut app = App::from_config(&StudioConfig::default());
        app.apply_run_update(&RunUpdate::Output {
            agent: "mina".into(),
            line: "[tool] Bash: cargo test".into(),
        });
        app.apply_run_update(&RunUpdate::Usage {
            agent: "mina".into(),
            usage: UsageStats {
                input_tokens: 12_000,
                output_tokens: 3_000,
                cached_tokens: 0,
                cost_usd: 0.42,
            },
        });
        let mut r = renderer();
        let mut hits = UiHitTargets::default();
        let mut term = Terminal::new(TestBackend::new(160, 48)).unwrap();
        term.draw(|f| {
            hits = draw_with_hits(f, &app, &mut r);
        })
        .unwrap();
        assert_eq!(hits.team_rows.len(), app.agents.len());
        let s: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(s.contains("$0.42"), "header cost missing");
        assert!(s.contains("15.0k tok"), "header token count missing");
        assert!(s.contains("Mina:"), "speech bubble missing");

        app.open_output_for(1);
        let out_screen = screen(&app, &mut r, 120, 36);
        assert!(out_screen.contains("OUTPUT · Mina"), "{out_screen}");
        assert!(out_screen.contains("cargo test"), "{out_screen}");

        app.open_diff_for(Some(1));
        let reqs = app.take_diff_requests();
        app.apply_diff_result(DiffResult {
            worktree: reqs[0].clone(),
            branch: "hakoniwa/mina".into(),
            lines: vec![
                DiffLine {
                    kind: DiffLineKind::FileHeader,
                    text: "diff --git a/src/lib.rs b/src/lib.rs".into(),
                },
                DiffLine {
                    kind: DiffLineKind::Added,
                    text: "+fn added() {}".into(),
                },
            ],
            error: None,
        });
        let diff_screen = screen(&app, &mut r, 120, 36);
        assert!(diff_screen.contains("DIFF · Mina"), "{diff_screen}");
        assert!(diff_screen.contains("+fn added() {}"), "{diff_screen}");
    }
}

/// Visual snapshots for art and layout work. Run with:
/// `cargo test snapshots -- --ignored`, then open the files in `target/snapshots/`.
#[cfg(test)]
mod snapshots {
    use super::*;
    use crate::config::StudioConfig;
    use crate::scene::{AgentLook, AgentSprite, BASE_H, BASE_W, Pose, Scene};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::fmt::Write as _;

    fn color_css(c: Color, default: &str) -> String {
        match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Color::Reset => default.to_string(),
            Color::Black => "#000".into(),
            Color::Yellow => "#e5c07b".into(),
            Color::Green => "#98c379".into(),
            Color::Red => "#e06c75".into(),
            Color::Cyan => "#56b6c2".into(),
            Color::DarkGray => "#5c6370".into(),
            Color::Gray | Color::White => "#dcdfe4".into(),
            other => format!("{other:?}"),
        }
    }

    fn buffer_html(buf: &Buffer) -> String {
        let mut html = String::from(
            "<html><body style=\"margin:0;background:#12131c\"><pre style=\"font:16px/18px 'DejaVu Sans Mono',monospace;margin:8px\">",
        );
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                let fg = color_css(cell.fg, "#dcdfe4");
                let bg = color_css(cell.bg, "#12131c");
                let sym = match cell.symbol() {
                    "<" => "&lt;",
                    ">" => "&gt;",
                    "&" => "&amp;",
                    s => s,
                };
                let bold = if cell.modifier.contains(Modifier::BOLD) {
                    "font-weight:bold;"
                } else {
                    ""
                };
                let _ = write!(
                    html,
                    "<span style=\"color:{fg};background:{bg};{bold}\">{sym}</span>"
                );
            }
            html.push('\n');
        }
        html.push_str("</pre></body></html>");
        html
    }

    #[test]
    #[ignore]
    fn snapshots() {
        let dir = std::path::Path::new("target/snapshots");
        std::fs::create_dir_all(dir).unwrap();

        // Native art at 6x, both themes, with agents in every pose.
        for (theme, name) in [(Theme::Day, "day"), (Theme::Night, "night")] {
            let mut scene = Scene::new(theme, None);
            let agents = [
                AgentSprite {
                    look: AgentLook::for_id("sora"),
                    pos: (0.85, 2.6),
                    pose: Pose::Work,
                    front: false,
                    flip: true,
                    alert: false,
                    focused: false,
                },
                AgentSprite {
                    look: AgentLook::for_id("mina"),
                    pos: (2.75, 1.75),
                    pose: Pose::Work,
                    front: false,
                    flip: false,
                    alert: false,
                    focused: false,
                },
                AgentSprite {
                    look: AgentLook::for_id("ren"),
                    pos: (5.15, 1.55),
                    pose: Pose::Work,
                    front: false,
                    flip: false,
                    alert: false,
                    focused: false,
                },
                AgentSprite {
                    look: AgentLook::for_id("claude"),
                    pos: (6.05, 4.95),
                    pose: Pose::Idle,
                    front: true,
                    flip: false,
                    alert: true,
                    focused: false,
                },
                AgentSprite {
                    look: AgentLook::for_id("gemini"),
                    pos: (1.05, 5.45),
                    pose: Pose::Sit,
                    front: true,
                    flip: false,
                    alert: false,
                    focused: false,
                },
                AgentSprite {
                    look: AgentLook::for_id("qa-bot"),
                    pos: (4.0, 5.6),
                    pose: Pose::Walk,
                    front: true,
                    flip: true,
                    alert: false,
                    focused: false,
                },
            ];
            let img = scene.compose(&agents, 10);
            scene.set_detail(2);
            let hd = scene.compose(&agents, 10);
            let big_hd = image::imageops::resize(
                &hd,
                BASE_W * 6,
                BASE_H * 6,
                image::imageops::FilterType::Nearest,
            );
            big_hd
                .save(dir.join(format!("scene-{name}-hd.png")))
                .unwrap();
            let big = image::imageops::resize(
                &img,
                BASE_W * 6,
                BASE_H * 6,
                image::imageops::FilterType::Nearest,
            );
            big.save(dir.join(format!("scene-{name}.png"))).unwrap();
        }

        // What a graphics terminal (8x16 px cells) receives for the office panel at 130x40.
        {
            let mut app = App::from_config(&StudioConfig::default());
            for _ in 0..40 {
                app.on_tick();
            }
            let mut picker = crate::studio_renderer::fixed_picker(8, 16);
            picker.set_protocol_type(ratatui_image::picker::ProtocolType::Iterm2);
            for (night, name) in [(false, "day"), (true, "night")] {
                let mut r =
                    IsometricStudioRenderer::with_picker(&StudioConfig::default(), picker.clone());
                r.set_theme(if night { Theme::Night } else { Theme::Day });
                let area = Rect::new(0, 0, 96, 33);
                let base = r.compose(area, &app.agents, app.tick, None);
                r.fit(&base, area)
                    .save(dir.join(format!("graphics-office-{name}.png")))
                    .unwrap();
            }
        }

        // Whole TUI in half-block mode at several terminal sizes.
        let mut app = App::from_config(&StudioConfig::default());
        for _ in 0..40 {
            app.on_tick();
        }
        for (w, h, zoom) in [
            (200, 56, false),
            (130, 40, false),
            (90, 48, false),
            (70, 20, false),
            (100, 26, false),
            (100, 26, true),
        ] {
            app.hide_sidebar = zoom;
            for night in [false, true] {
                app.midnight_mode = night;
                let mut r = IsometricStudioRenderer::with_picker(
                    &StudioConfig::default(),
                    crate::studio_renderer::fixed_picker(1, 2),
                );
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &app, &mut r)).unwrap();
                let theme = if night { "night" } else { "day" };
                std::fs::write(
                    dir.join(format!(
                        "tui-{w}x{h}{}-{theme}.html",
                        if zoom { "-zoom" } else { "" }
                    )),
                    buffer_html(term.backend().buffer()),
                )
                .unwrap();
            }
        }
    }
}
