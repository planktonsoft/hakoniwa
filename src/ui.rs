use std::collections::VecDeque;

mod reviews;

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    app::{AgentInfo, App, ApprovalRequest, List, LogEntry, Overlay, RequestKind, Zoom},
    config::{StageStatus, Station},
    diff::{DiffLine, DiffLineKind},
    dispatch::RunRecord,
    scene::Theme,
    studio_renderer::{AnimState, IsometricAgent, IsometricStudioRenderer},
    usage::UsageTotal,
};

/// Clickable screen regions recorded during rendering for mouse interaction.
#[derive(Clone, Debug, Default)]
pub struct UiHitTargets {
    pub team_rows: Vec<(Rect, usize)>,
    /// Keys written out on the screen, such as `[Y] approve`.
    pub keys: Vec<(Rect, char)>,
    /// Where there is nothing to click.
    pub empty: Vec<Rect>,
    /// The row the open list starts at, when it was just opened.
    pub list_start: usize,
    /// How far it scrolls.
    pub list_end: usize,
}

impl UiHitTargets {
    /// Records the TEAM rows drawn in `area`, one for each of the `agents` that fits.
    fn add_team(&mut self, area: Rect, agents: usize) {
        let rows = area.rows().take(agents);
        self.team_rows.extend(rows.zip(0..));
        self.empty.extend(area.rows().skip(agents));
    }

    /// Records the keys in `bar`, which starts at `x` in the one row `area`.
    fn add_keys(&mut self, area: Rect, mut x: u16, bar: &[BarText]) {
        for (key, text) in bar {
            let width = text.width() as u16;
            let written = Rect::new(x, area.y, width, 1).intersection(area);
            self.keys.extend(key.map(|key| (written, key)));
            x = x.saturating_add(width);
        }
    }
}

/// A piece of the approval bar, and the key that a click on it presses. The key is kept apart
/// from the text because the text can hold an agent's command, which may look like a key.
type BarText = (Option<char>, String);

/// Writes out keys, each given as what comes before it, the key, and what it does.
fn key_bar(keys: &[(&str, char, &str)]) -> Vec<BarText> {
    let written = |&(before, key, label): &(&str, char, &str)| {
        [
            (None, before.to_string()),
            (Some(key), format!("[{key}]{label}")),
        ]
    };
    let end = (None, " ".to_string());
    keys.iter().flat_map(written).chain([end]).collect()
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
/// Rows of a log panel under the team list, with its borders, so that some lines show.
const MIN_LOG_PANEL: u16 = 5;
/// Rows of an office over the panels, with its borders.
const MIN_OFFICE_ROWS: u16 = 8;
/// Log lines the inspected agent's card must leave. If it can't, it is cut to one line.
const LOG_ROWS_UNDER_CARD: u16 = 6;
/// Rows used by the header, approval bar and command prompt.
const CHROME_ROWS: u16 = 1 + 1 + 3;

pub fn layout_mode(area: Rect, renderer: &IsometricStudioRenderer) -> LayoutMode {
    if area.width < 40 || area.height < 14 {
        LayoutMode::Mini
    } else if let Some(sidebar) = sidebar_width(area, renderer) {
        beside_mode(sidebar)
    } else if area.height >= 24 {
        LayoutMode::Stacked
    } else {
        LayoutMode::Mini
    }
}

fn beside_mode(sidebar: u16) -> LayoutMode {
    if sidebar >= WIDE_SIDEBAR {
        LayoutMode::Wide
    } else {
        LayoutMode::Standard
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

const GREEN: Color = Color::Rgb(56, 183, 100);
const RED: Color = Color::Rgb(177, 62, 83);
const LIGHT_RED: Color = Color::Rgb(215, 85, 100);
const CYAN: Color = Color::Rgb(115, 239, 247);

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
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

fn rounded(border: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(fg(border))
}

fn panel(title: &str, p: &Palette) -> Block<'static> {
    rounded(p.border).title(Span::styled(format!(" {title} "), bold(p.accent)))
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
    (hits.list_start, hits.list_end) = draw_overlay(f, f.area(), app, &p);
    // On top of everything but the last 4 rows: the approval bar, where a request may come
    // in while you type, and the prompt bar.
    let area = f.area();
    let above = Rect {
        height: area.height.saturating_sub(4),
        ..area
    };
    if app.typing && !app.has_overlay() {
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
    let p = &palette(app);
    let mode = layout_mode(f.area(), renderer);
    let [header, area, approval, prompt] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(f.area());

    draw_header(f, header, app, p, mode);
    draw_approval(f, approval, app, p, hits);
    draw_prompt(f, prompt, app, p);
    let mut body = Body {
        f,
        area,
        app,
        renderer,
        hits,
        p,
    };
    body.draw(mode);
}

/// Everything between the header and the approval bar.
struct Body<'a, 'f> {
    f: &'a mut Frame<'f>,
    area: Rect,
    app: &'a App,
    renderer: &'a mut IsometricStudioRenderer,
    hits: &'a mut UiHitTargets,
    p: &'a Palette,
}

impl Body<'_, '_> {
    fn draw(&mut self, mode: LayoutMode) {
        if let Some(zoom) = self.zoom() {
            return self.draw_zoomed(zoom);
        }
        match mode {
            LayoutMode::Wide | LayoutMode::Standard => self.draw_beside(mode == LayoutMode::Wide),
            LayoutMode::Stacked => self.draw_stacked(),
            LayoutMode::Mini => self.draw_mini(),
        }
    }

    /// The panel to fill the window with, unless the window is too small to gain from it.
    fn zoom(&self) -> Option<Zoom> {
        let fits = self.area.height >= 6 && self.area.width >= 20;
        self.app.zoom.filter(|_| fits)
    }

    fn draw_zoomed(&mut self, zoom: Zoom) {
        let [panel, chips] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(self.area);
        match zoom {
            Zoom::Office => self.office(panel),
            Zoom::Log => draw_log(self.f, panel, self.app, self.p),
        }
        draw_pipeline_chips(self.f, chips, self.app, self.p);
    }

    /// The office with the panels in a sidebar; `wide` ones show the agents' roles.
    fn draw_beside(&mut self, wide: bool) {
        let sidebar = sidebar_width(self.f.area(), self.renderer).unwrap_or(MIN_SIDEBAR);
        let [office, side] =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(sidebar)]).areas(self.area);
        self.office(office);

        // No stages, no panel: it comes back when one is added or sent by an event.
        let pipe_rows = match self.app.pipeline.len() as u16 {
            0 => 0,
            n => n + 2,
        };
        let [roster, pipe, log] = Layout::vertical([
            Constraint::Length(self.app.agents.len() as u16 + 2),
            Constraint::Length(pipe_rows),
            Constraint::Min(3),
        ])
        .areas(side);
        self.roster(roster, wide);
        draw_pipeline_list(self.f, pipe, self.app, self.p);
        draw_log(self.f, log, self.app, self.p);
    }

    /// The office over the panels.
    fn draw_stacked(&mut self) {
        let roster_rows = self.app.agents.len() as u16 + 2;
        let side_by_side = self.area.width >= 70;
        let panel_rows = if side_by_side {
            roster_rows.max(6)
        } else {
            roster_rows + MIN_LOG_PANEL
        };
        let [office, chips, lower] = Layout::vertical([
            Constraint::Length(self.stacked_office_rows(panel_rows)),
            Constraint::Length(1),
            Constraint::Min(3),
        ])
        .areas(self.area);
        self.office(office);
        draw_pipeline_chips(self.f, chips, self.app, self.p);
        let panels = if side_by_side {
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
        } else {
            let roster_rows = roster_rows.min(lower.height);
            Layout::vertical([Constraint::Length(roster_rows), Constraint::Min(0)])
        };
        let [roster, log] = panels.areas(lower);
        self.roster(roster, false);
        draw_log(self.f, log, self.app, self.p);
    }

    /// Rows for the largest crisp office that leaves room for the panels. A big team gets less
    /// room rather than no office.
    fn stacked_office_rows(&self, panel_rows: u16) -> u16 {
        let most = self.area.height.saturating_sub(panel_rows + 1);
        let most = most.max(MIN_OFFICE_ROWS);
        let width = self.area.width.saturating_sub(2);
        let scale = self.renderer.display_scale(width, most.saturating_sub(2));
        (self.renderer.rows_for_scale(scale) + 2).min(most)
    }

    /// Text only.
    fn draw_mini(&mut self) {
        let (app, p) = (self.app, self.p);
        let roster_rows = (app.agents.len() as u16).min(self.area.height);
        // The inspected agent's latest news, on one line under its highlighted row.
        let card = app
            .focus
            .and_then(|i| agent_card(app, i, p).pop())
            .filter(|_| self.area.height > roster_rows + 2);
        let [roster, card_row, chips, log] = Layout::vertical([
            Constraint::Length(roster_rows),
            Constraint::Length(card.is_some().into()),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(self.area);
        if let Some(line) = card {
            self.f.render_widget(Paragraph::new(line), card_row);
        }
        self.hits.add_team(roster, app.agents.len());
        let lines = roster_lines(app, p, false, roster.width);
        self.f.render_widget(Paragraph::new(lines), roster);
        draw_pipeline_chips(self.f, chips, app, p);
        draw_log_lines(self.f, log, app, p);
    }

    fn office(&mut self, area: Rect) {
        self.hits.empty.push(area);
        draw_office(self.f, area, self.app, self.renderer, self.p);
    }

    fn roster(&mut self, area: Rect, wide: bool) {
        let block = panel("TEAM", self.p);
        let inner = block.inner(area);
        self.hits.add_team(inner, self.app.agents.len());
        let lines = roster_lines(self.app, self.p, wide, inner.width);
        self.f
            .render_widget(Paragraph::new(lines).block(block), area);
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

/// The priced amount in dollars, after a `~` when any of it is estimated.
fn dollars(u: &UsageTotal) -> String {
    let mark = if u.estimated { "~" } else { "" };
    format!("{mark}${:.2}", u.priced_usd())
}

/// The studio's dollars, and the harnesses they leave out. A budget is compared against them, so
/// with one they show even at $0.
fn format_spend(u: &UsageTotal, budget: Option<f64>) -> Option<String> {
    let spend = format!("{}{}", dollars(u), u.unpriced.excluded(" ", ""));
    (u.priced_usd() > 0.0 || budget.is_some()).then_some(spend)
}

/// The parts there are, on one line.
fn joined(parts: [Option<String>; 2]) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn format_usage_summary(u: &UsageTotal, budget: Option<f64>) -> Option<String> {
    let total = u.tokens.total();
    let tokens = (total > 0).then(|| format!("{} tok", format_tokens(total)));
    joined([format_spend(u, budget), tokens])
}

/// The hotkeys in the header, `{keys}` standing for the agents' own. The first that fits is
/// shown.
const HINTS: [&str; 8] = [
    "{keys} move  [Tab] inspect  [o] out  [d] diff  [g] gate  [c] coffee  [t] theme  [p] mode  [z] zoom  [l] log  [q] quit  [?] help ",
    "{keys} move  [Tab] inspect  [o] out  [d] diff  [t] theme  [p] mode  [z] zoom  [l] log  [q] quit  [?] help ",
    "{keys} move  [Tab] inspect  [o] out  [d] diff  [z] zoom  [l] log  [q] quit  [?] help ",
    "[Tab] inspect  [z] zoom  [l] log  [q] quit  [?] help ",
    "[z] zoom  [l] log  [q] quit  [?] help ",
    "[z] zoom  [l] log  [?] help ",
    "[?] help ",
    "[?] ",
];

/// The keys in the header while typing.
const TYPING_HINTS: [&str; 4] = [
    "[Enter] send  [Tab] complete  [↑] earlier  [Esc] shortcuts ",
    "[Enter] send  [Esc] shortcuts ",
    "[Esc] shortcuts ",
    "[Esc] ",
];

fn draw_header(f: &mut Frame, area: Rect, app: &App, p: &Palette, mode: LayoutMode) {
    let status = header_status(app, p);
    let used: usize = status.iter().map(|s| s.content.chars().count()).sum();
    f.render_widget(Paragraph::new(Line::from(status)), area);

    let room = (area.width as usize).saturating_sub(used + 1);
    if let Some(hint) = header_hint(app, mode, room) {
        let hint = Line::from(lit(&hint, app, p));
        f.render_widget(Paragraph::new(hint).alignment(Alignment::Right), area);
    }
}

/// The hint with what is switched on lit up, so that you see what to press to get back.
fn lit(hint: &str, app: &App, p: &Palette) -> Vec<Span<'static>> {
    let switches = [
        ("[t] theme", app.midnight_mode),
        ("[z] zoom", app.zoom == Some(Zoom::Office)),
        ("[l] log", app.zoom == Some(Zoom::Log)),
    ];
    let mut spans = Vec::new();
    let mut rest = hint;
    for (name, _) in switches.iter().filter(|(_, on)| *on) {
        if let Some((before, after)) = rest.split_once(name) {
            spans.push(Span::styled(before.to_string(), fg(p.dim)));
            spans.push(Span::styled(*name, bold(p.accent)));
            rest = after;
        }
    }
    spans.push(Span::styled(rest.to_string(), fg(p.dim)));
    spans
}

/// The studio's name, how many agents there are and wait, and what they used.
fn header_status(app: &App, p: &Palette) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled(
            format!(" ✦ {} ", app.title),
            bold(Color::Black).bg(p.accent),
        ),
        Span::raw(" "),
        Span::styled(format!("{} agents", app.agents.len()), fg(p.text)),
    ];
    let waiting = app.agents.iter().filter(|a| a.is_alert).count();
    if waiting > 0 {
        spans.push(Span::styled(
            format!(" · {waiting} waiting"),
            fg(Color::Yellow),
        ));
    }
    let usage = app.total_usage();
    if let Some(summary) = format_usage_summary(&usage, app.budget_usd) {
        let color = cost_color(usage.priced_usd(), app.budget_usd, p);
        spans.push(Span::styled(format!(" · {summary}"), fg(color)));
    }
    spans
}

/// Red once the budget is spent, yellow from 80% of it.
fn cost_color(cost: f64, budget: Option<f64>, p: &Palette) -> Color {
    match budget {
        Some(b) if cost >= b => Color::Rgb(235, 95, 110),
        Some(b) if cost >= b * 0.8 => Color::Yellow,
        _ => p.dim,
    }
}

/// What the keys do now, in `room` columns.
fn header_hint(app: &App, mode: LayoutMode, room: usize) -> Option<String> {
    let theme = match mode {
        LayoutMode::Mini => "",
        _ if app.midnight_mode => "☾ ",
        _ => "☀ ",
    };
    let mut hints = hints(app).into_iter().map(|hint| format!("{theme}{hint}"));
    hints.find(|hint| hint.chars().count() <= room)
}

/// What the keys do now, the longest hint first.
fn hints(app: &App) -> Vec<String> {
    if app.typing {
        return TYPING_HINTS.map(str::to_string).to_vec();
    }
    let keys = hotkey_hint(app);
    HINTS.map(|hint| hint.replace("{keys}", &keys)).to_vec()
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
    let mode = Some(mode).filter(|mode| *mode != "Diorama");
    // Real images can't have the name over the agent's head, and zooming hides the panels.
    let inspected = app.focus.map(|i| app.agents[i].name.as_str());
    let title = ["OFFICE"].into_iter().chain(mode).chain(inspected);
    let title = title.collect::<Vec<_>>().join(" · ");
    let mut block = panel(&title, p);
    // On the bottom border, so graphics-protocol cells (Kitty/Sixel/iTerm2) inside the
    // diorama are never overwritten or corrupted.
    if let Some(bubbles) = speech_bubbles(app, p, area.width) {
        block = block.title_bottom(bubbles);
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

/// What the agents in `App::shown_bubbles` say, in a line for an office `width` columns wide.
fn speech_bubbles(app: &App, p: &Palette, width: u16) -> Option<Line<'static>> {
    let shown = app.shown_bubbles().into_iter();
    let bubbles: Vec<(&IsometricAgent, &str)> = shown.map(|(i, t)| (&app.agents[i], t)).collect();
    if bubbles.is_empty() || width < 20 {
        return None;
    }
    let each = ((width as usize - 4) / bubbles.len()).saturating_sub(2);
    let mut spans = vec![Span::raw(" ")];
    for (k, (a, text)) in bubbles.iter().enumerate() {
        if k > 0 {
            spans.push(Span::styled(" · ", fg(p.border)));
        }
        let room = each.saturating_sub(a.name.chars().count() + 4);
        spans.extend([
            Span::styled("● ", fg(swatch(a))),
            Span::styled(format!("{}: ", a.name), bold(p.text)),
            Span::styled(truncate(text, room.max(6)), fg(p.dim)),
        ]);
    }
    spans.push(Span::raw(" "));
    Some(Line::from(spans))
}

fn agent_status(a: &IsometricAgent) -> (&'static str, Color) {
    if a.is_alert {
        ("waiting", Color::Yellow)
    } else {
        match a.anim {
            AnimState::Walk => ("walking", CYAN),
            AnimState::Work => ("working", Color::Rgb(167, 240, 112)),
            AnimState::Idle => ("resting", Color::Rgb(148, 176, 194)),
        }
    }
}

/// In the order of [`Station`].
const STATION_LABELS: [&str; 5] = ["whiteboard", "desk", "servers", "gate", "lounge"];

fn station_label(station: Station) -> &'static str {
    STATION_LABELS[station as usize]
}

fn swatch(a: &IsometricAgent) -> Color {
    a.outfit.to_ratatui()
}

/// Whether an agent is in a run Hakoniwa started (`/run`), and how many prompts wait behind it.
type RunStatus = (bool, usize);

fn run_status(app: &App, i: usize) -> RunStatus {
    app.run_status.get(i).copied().unwrap_or((false, 0))
}

fn roster_line<'a>(
    a: &'a IsometricAgent,
    run: RunStatus,
    p: &Palette,
    wide: bool,
    width: u16,
) -> Line<'a> {
    let (status, color) = agent_status(a);
    let marker = if a.focused { "›" } else { " " };
    let place = format!(" {}", station_label(a.station));
    let harness = a.harness.map(|h| format!(" {}", h.as_str()));
    let [left, key, right] = key_swatch(a);
    let columns = [
        Some(Span::styled(marker, bold(p.accent))),
        Some(left),
        Some(key),
        Some(right),
        Some(Span::styled(format!(" {:<5}", a.name), bold(p.text))),
        Some(Span::styled(format!(" {status:<8}"), fg(color))),
        (width >= 30).then(|| Span::styled(place, fg(p.dim))),
        harness.map(|h| Span::styled(h, fg(p.dim).add_modifier(Modifier::ITALIC))),
        run_badge(run).map(|badge| Span::styled(badge, bold(GREEN))),
        wide.then(|| Span::styled(format!("  {}", a.role), fg(p.dim))),
    ];
    let line = Line::from_iter(columns.into_iter().flatten());
    if a.focused {
        line.style(Style::default().bg(p.focus_bg))
    } else {
        line
    }
}

/// The agent's outfit colour, with its hotkey inside: a column of its own would push the
/// harness off a narrow sidebar.
fn key_swatch(a: &IsometricAgent) -> [Span<'static>; 3] {
    let color = swatch(a);
    let middle = match a.hotkey {
        Some(key) => Span::styled(key.to_string(), bold(a.outfit.ink()).bg(color)),
        None => Span::styled("█", fg(color)),
    };
    [
        Span::styled("▐", fg(color)),
        middle,
        Span::styled("▌", fg(color)),
    ]
}

fn run_badge(run: RunStatus) -> Option<String> {
    match run {
        (false, 0) => None,
        (true, 0) => Some(" ▶".into()),
        (true, queued) => Some(format!(" ▶+{queued}")),
        (false, queued) => Some(format!(" +{queued}")),
    }
}

fn roster_lines<'a>(app: &'a App, p: &Palette, wide: bool, width: u16) -> Vec<Line<'a>> {
    let agents = app.agents.iter().enumerate();
    agents
        .map(|(i, a)| roster_line(a, run_status(app, i), p, wide, width))
        .collect()
}

fn stage_style(s: StageStatus, p: &Palette) -> (&'static str, Style) {
    match s {
        StageStatus::Done => ("✓", fg(GREEN)),
        StageStatus::Active => ("▶", bold(Color::Yellow)),
        StageStatus::Pending => ("·", fg(p.dim)),
        StageStatus::Failed => ("✗", fg(RED)),
    }
}

/// How much a stage says about who is on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum People {
    Hidden,
    /// A dot in each agent's colour.
    Dots,
    /// The dots, the first one's name, and how many more there are.
    Named,
}

fn stage_people(app: &App, i: usize, show: People, p: &Palette) -> Vec<Span<'static>> {
    let mut people = app.stage_people(i);
    people.retain(|_| show != People::Hidden);
    let Some(first) = people.first().map(|&who| &app.agents[who]) else {
        return Vec::new();
    };
    let dots = people.iter().map(|&who| fg(swatch(&app.agents[who])));
    let mut spans: Vec<Span> = dots.map(|color| Span::styled("●", color)).collect();
    spans.insert(0, Span::raw(" "));
    if show == People::Named {
        let more = match people.len() - 1 {
            0 => String::new(),
            n => format!(" +{n}"),
        };
        spans.push(Span::styled(format!(" {}{more}", first.name), fg(p.dim)));
    }
    spans
}

/// Stage `i` with its status and who is on it.
fn stage_spans(app: &App, i: usize, show: People, p: &Palette) -> Vec<Span<'static>> {
    let stage = &app.pipeline[i];
    let (icon, style) = stage_style(stage.status, p);
    let mut spans = vec![Span::styled(format!("{icon} {}", stage.name), style)];
    spans.extend(stage_people(app, i, show, p));
    spans
}

fn draw_pipeline_list(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let lines = (0..app.pipeline.len()).map(|i| {
        let mut line = Line::from(" ");
        line.extend(stage_spans(app, i, People::Named, p));
        line
    });
    let lines: Vec<Line> = lines.collect();
    f.render_widget(Paragraph::new(lines).block(panel("PIPELINE", p)), area);
}

/// The stages on one line, with as much about the agents as leaves room for every stage.
fn draw_pipeline_chips(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let fuller = [People::Named, People::Dots].map(|show| pipeline_chips(app, show, p));
    let mut fuller = fuller.into_iter();
    let line = fuller
        .find(|line| line.width() <= area.width as usize)
        .unwrap_or_else(|| pipeline_chips(app, People::Hidden, p));
    f.render_widget(Paragraph::new(line), area);
}

fn pipeline_chips(app: &App, show: People, p: &Palette) -> Line<'static> {
    let mut line = Line::from(" ");
    for i in 0..app.pipeline.len() {
        if i > 0 {
            line.push_span(Span::styled(" → ", fg(p.border)));
        }
        line.extend(stage_spans(app, i, show, p));
    }
    line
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
        "APPROVED" | "AUTO-APPROVED" => GREEN,
        "REJECTED" => RED,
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
    let mut wrap = Wrap {
        width: width.max(1),
        ..Wrap::default()
    };
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        wrap.word(word);
    }
    wrap.finish()
}

/// `text` exactly, spaces too, in rows of `width` columns.
fn cut_rows(text: &str, width: usize) -> Vec<String> {
    let mut wrap = Wrap {
        width: width.max(1),
        ..Wrap::default()
    };
    text.chars().for_each(|c| wrap.letter(c));
    wrap.finish()
}

/// Rows being filled from left to right.
#[derive(Default)]
struct Wrap {
    width: usize,
    rows: Vec<String>,
    /// The row being filled, and its width.
    row: String,
    used: usize,
}

impl Wrap {
    fn word(&mut self, word: &str) {
        let gap = if self.row.is_empty() { "" } else { " " };
        let wide = gap.len() + word.width();
        if self.used + wide <= self.width {
            self.row.push_str(gap);
            self.row.push_str(word);
            self.used += wide;
            return;
        }
        self.end_row();
        for c in word.chars() {
            self.letter(c);
        }
    }

    fn letter(&mut self, c: char) {
        let wide = c.width().unwrap_or(0);
        if self.used + wide > self.width {
            self.end_row();
        }
        self.row.push(c);
        self.used += wide;
    }

    fn end_row(&mut self) {
        if !self.row.is_empty() {
            self.rows.push(std::mem::take(&mut self.row));
            self.used = 0;
        }
    }

    /// At least one row, if an empty one.
    fn finish(mut self) -> Vec<String> {
        self.end_row();
        if self.rows.is_empty() {
            self.rows.push(String::new());
        }
        self.rows
    }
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
            .map(|(tag, _)| tag.width().min(MAX_TAG_WIDTH))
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
        Some((_, msg)) => (msg, fg(p.text)),
        None => (e.text.as_str(), fg(p.dim)),
    };
    let tag = tagged.map(|(tag, _)| tag);
    let indent = layout.indent(tag.is_some());
    // An untagged line also gets the tag column for its message.
    let width = layout.message_width + layout.indent(true) - indent;
    let rows = wrap_words(msg, width).into_iter().enumerate();
    rows.map(|(k, text)| {
        let mut spans = if k == 0 {
            log_columns(e, layout, tag, agents, p)
        } else {
            vec![Span::raw(" ".repeat(indent))]
        };
        spans.push(Span::styled(text, msg_style));
        Line::from(spans)
    })
    .collect()
}

/// The time and tag before an entry's message, where `layout` has room for them.
fn log_columns(
    e: &LogEntry,
    layout: &LogLayout,
    tag: Option<&str>,
    agents: &[IsometricAgent],
    p: &Palette,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if layout.time {
        let hhmm = e.at.get(..5).unwrap_or(&e.at);
        spans.push(Span::styled(format!("{hhmm} "), fg(p.dim)));
    }
    if let Some(tag) = tag.filter(|_| layout.tag_width > 0) {
        let w = layout.tag_width;
        spans.push(Span::styled(
            format!("{:<w$} ", truncate(tag, w)),
            bold(tag_color(tag, agents, p)),
        ));
    }
    spans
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
    let info = &app.info[i];
    let mut lines = vec![card_who(&app.agents[i], p), card_place(app, i, p)];
    let more = [card_checkout(info), card_usage(info)];
    let more = more.into_iter().flatten();
    lines.extend(more.map(|text| Line::from(Span::styled(text, fg(p.dim)))));
    lines.extend(card_work(run_status(app, i), info.last_run.as_ref(), p));
    lines
}

fn card_who<'a>(a: &'a IsometricAgent, p: &Palette) -> Line<'a> {
    let harness = a.harness.map(|h| h.as_str().to_string());
    let more = [card_roles(a), harness].into_iter().flatten();
    let more = more.map(|text| Span::styled(format!(" · {text}"), fg(p.dim)));
    let name = Span::styled(a.name.as_str(), bold(p.text));
    Line::from_iter(std::iter::once(name).chain(more))
}

/// The agent's role with its extra ones, `dev (+security, qa)`, or None without any.
fn card_roles(a: &IsometricAgent) -> Option<String> {
    let role = Some(a.role.clone()).filter(|role| !role.is_empty());
    let extra = (!a.roles.is_empty()).then(|| format!("(+{})", a.roles.join(", ")));
    let roles: Vec<String> = [role, extra].into_iter().flatten().collect();
    (!roles.is_empty()).then(|| roles.join(" "))
}

fn card_place(app: &App, i: usize, p: &Palette) -> Line<'static> {
    let a = &app.agents[i];
    let (status, color) = agent_status(a);
    let since = app.station_duration(i);
    let since = since.map(|d| format!(" for {}", short_duration(d)));
    let place = format!(" at {}", station_label(a.station));
    Line::from_iter([
        Span::styled(status, fg(color)),
        Span::styled(place, fg(p.dim)),
        Span::styled(since.unwrap_or_default(), fg(p.dim)),
    ])
}

/// The branch and worktree, where known.
fn card_checkout(info: &AgentInfo) -> Option<String> {
    let branch = info.branch.as_ref().map(|b| format!("branch {b}"));
    let worktree = info.worktree.as_ref();
    let worktree = worktree.map(|w| format!("worktree {}", w.display()));
    joined([branch, worktree])
}

/// The tokens and the cost, or which of them the agent's runs didn't report.
fn card_usage(info: &AgentInfo) -> Option<String> {
    let u = &info.usage;
    let tokens = (u.tokens.uncached_input() > 0 || u.tokens.output() > 0).then(|| {
        format!(
            "{} in · {} out",
            format_tokens(u.tokens.uncached_input()),
            format_tokens(u.tokens.output())
        )
    });
    let unpriced = || (u.tokens.total() > 0).then(|| "unpriced".to_string());
    let cost = u.priced.map(|_| dollars(u));
    let silent = || info.last_run.as_ref().map(|_| "usage not reported".into());
    joined([tokens, cost.or_else(unpriced)]).or_else(silent)
}

/// The run going on, else how the last one ended.
fn card_work(run: RunStatus, last: Option<&RunRecord>, p: &Palette) -> Option<Line<'static>> {
    let running = match run {
        (true, 0) => "▶ running".to_string(),
        (true, queued) => format!("▶ running (+{queued} queued)"),
        (false, _) => return last.map(|rec| last_run_line(rec, p)),
    };
    Some(Line::from(Span::styled(running, fg(GREEN))))
}

fn last_run_line(rec: &RunRecord, p: &Palette) -> Line<'static> {
    if rec.cancelled {
        return Line::from(Span::styled("■ last run cancelled", fg(p.dim)));
    }
    if !rec.ok {
        let code = rec.exit_code.map(|c| format!(" (exit {c})"));
        let text = format!("✗ last run failed{}", code.unwrap_or_default());
        return Line::from(Span::styled(text, fg(RED)));
    }
    let mut answer = rec.result.iter().flat_map(|r| r.lines()).map(str::trim);
    let text = answer.find(|line| !line.is_empty());
    let text = text.unwrap_or("last run done").to_string();
    Line::from(vec![
        Span::styled("✓ ", fg(GREEN)),
        Span::styled(text, fg(p.text)),
    ])
}

fn draw_log(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let mut block = panel(&log_title(app), p);
    if app.focus.is_some() && area.width >= 24 {
        let keys = Line::from(Span::styled(" [o] output · [d] diff ", fg(p.dim)));
        block = block.title_bottom(keys.right_aligned());
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let log = match app.focus {
        Some(i) => draw_card(f, inner, agent_card(app, i, p), p),
        None => inner,
    };
    draw_log_lines(f, log, app, p);
    draw_log_hint(f, area, log, app, p);
}

/// How to scroll, at the right of the title, when there is something to scroll to.
fn draw_log_hint(f: &mut Frame, area: Rect, log: Rect, app: &App, p: &Palette) {
    let hint = if app.log_scroll > 0 {
        " [End] newest "
    } else if has_older(log, app, p) {
        " [PgUp] older "
    } else {
        return;
    };
    // The corners, the title's spaces and a gap.
    let used = log_title(app).width() + 5;
    let width = hint.width() as u16;
    if used as u16 + width <= area.width {
        let at = Rect::new(area.right() - 1 - width, area.y, width, area.height.min(1));
        f.render_widget(Span::styled(hint, fg(p.dim)), at);
    }
}

/// Whether the newest lines don't all fit in `log`.
fn has_older(log: Rect, app: &App, p: &Palette) -> bool {
    let height = log.height as usize;
    let entries = app.visible_logs();
    let rows = log_rows(&entries, &app.agents, app.focus, log.width, height + 1, p);
    rows.len() > height
}

fn log_title(app: &App) -> String {
    let mut title = "ACTIVITY".to_string();
    if let Some(i) = app.focus {
        title.push_str(&format!(" · {}", app.agents[i].name));
    }
    if app.log_scroll > 0 {
        title.push_str(&format!(" ↑{}", app.log_scroll));
    }
    title
}

/// Draws the inspected agent's card at the top of `area`, or only its last line, the latest
/// news, when the log would get too short. Returns what is left under it for the log: at least
/// two rows, or all of it when not even the line fits.
fn draw_card(f: &mut Frame, area: Rect, mut card: Vec<Line>, p: &Palette) -> Rect {
    let rows = card.len() as u16;
    if area.height > rows + LOG_ROWS_UNDER_CARD {
        let [card_area, rule, log] = Layout::vertical([
            Constraint::Length(rows),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        f.render_widget(Paragraph::new(card), card_area);
        let line = Span::styled("─".repeat(rule.width as usize), fg(p.border));
        f.render_widget(Paragraph::new(line), rule);
        return log;
    }
    let Some(news) = card.pop().filter(|_| area.height >= 3) else {
        return area;
    };
    let [line, log] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    f.render_widget(Paragraph::new(news), line);
    log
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
fn approval_keys(app: &App, req: &ApprovalRequest, w: usize) -> Vec<BarText> {
    if app.typing {
        return vec![(None, "  [Esc] to answer ".to_string())];
    }
    if matches!(req.kind, RequestKind::Phrase(_)) {
        return phrase_keys(w);
    }
    if app.can_change_scope(req) {
        return scope_keys(app, req, w);
    }
    one_scope_keys(app.can_always_allow(req), w)
}

/// The keys for a plain phrase's question: whether to run its command.
fn phrase_keys(w: usize) -> Vec<BarText> {
    if w >= 80 {
        key_bar(&[
            ("  ", 'Y', " run"),
            ("  ", 'N', " cancel"),
            ("  ", 'v', " view"),
        ])
    } else {
        key_bar(&[(" ", 'Y', ""), ("/", 'N', ""), ("/", 'v', "")])
    }
}

/// The keys for a request without a scope to change; `[A]` only if it can `always` be allowed.
fn one_scope_keys(always: bool, w: usize) -> Vec<BarText> {
    let (long, short) = if always { (125, 100) } else { (110, 90) };
    let mut keys = if w >= long {
        vec![
            ("  ", 'Y', " approve"),
            ("  ", 'N', " reject"),
            ("  ", 'A', " always"),
            ("  ", 'd', " diff"),
            ("  ", 'v', " view"),
        ]
    } else if w >= short {
        vec![
            ("  ", 'Y', " ok"),
            ("  ", 'N', " no"),
            ("  ", 'A', " always"),
            ("  ", 'v', " view"),
        ]
    } else {
        vec![
            (" ", 'Y', ""),
            ("/", 'N', ""),
            ("/", 'A', ""),
            ("/", 'v', ""),
        ]
    };
    keys.retain(|(_, key, _)| always || *key != 'A');
    key_bar(&keys)
}

/// The keys for a request that `[S]` can change the scope of, with the commands that `[A]`
/// would allow: `cargo test …`, or `exact` for the exact command.
fn scope_keys(app: &App, req: &ApprovalRequest, w: usize) -> Vec<BarText> {
    let scope = match app.chosen_rule(req) {
        Ok(rule @ crate::allow::AllowPattern::ShellPrefix(_)) => truncate(&rule.scope(), 32),
        _ => "exact".to_string(),
    };
    let always = format!(" always ({scope})");
    if w >= 140 {
        key_bar(&[
            ("  ", 'Y', " approve"),
            ("  ", 'N', " reject"),
            ("  ", 'A', &always),
            ("  ", 'S', " scope"),
            ("  ", 'd', " diff"),
            ("  ", 'v', " view"),
        ])
    } else if w >= 100 {
        key_bar(&[
            ("  ", 'Y', ""),
            ("/", 'N', ""),
            ("  ", 'A', &always),
            ("  ", 'S', " scope"),
            ("  ", 'v', " view"),
        ])
    } else {
        key_bar(&[
            (" ", 'Y', ""),
            ("/", 'N', ""),
            (" ", 'A', &format!(" {scope}")),
            (" ", 'S', ""),
            (" ", 'v', ""),
        ])
    }
}

fn draw_approval(f: &mut Frame, area: Rect, app: &App, p: &Palette, hits: &mut UiHitTargets) {
    let w = area.width as usize;
    let line = match app.current_approval() {
        Some(req) => {
            let keys = approval_keys(app, req, w);
            let text: String = keys.iter().map(|(_, text)| text.as_str()).collect();
            let line = approval_line(app, req, w, &text, p);
            let before = line.width() - text.width();
            hits.add_keys(area, area.x + before as u16, &keys);
            line
        }
        None => no_approval_line(app, w, p),
    };
    f.render_widget(Paragraph::new(line), area);
}

fn approval_line(
    app: &App,
    req: &ApprovalRequest,
    w: usize,
    keys: &str,
    p: &Palette,
) -> Line<'static> {
    let badge = match app.approval_count() {
        1 => " ⚠ APPROVAL ".to_string(),
        n => format!(" ⚠ APPROVAL 1/{n} "),
    };
    let mut room = w.saturating_sub(badge.width() + keys.width() + 1);
    let mut spans = vec![Span::styled(badge, bold(Color::Black).bg(Color::Yellow))];
    // What doesn't fit is in the list that `[v]` opens.
    for part in [asker(app, req, p), countdown(app, req)] {
        let wide: usize = part.iter().map(Span::width).sum();
        if wide <= room {
            room -= wide;
            spans.extend(part);
        }
    }
    spans.push(Span::styled(asked_for(req, room), fg(p.text)));
    spans.push(Span::styled(keys.to_string(), fg(Color::Yellow)));
    Line::from(spans)
}

/// What the request is for, in `room` columns: the branch, too, if it fits. A phrase's question
/// is about no branch.
fn asked_for(req: &ApprovalRequest, room: usize) -> String {
    let about_branch = !matches!(req.kind, RequestKind::Phrase(_));
    if about_branch && room > req.summary.chars().count() + req.branch.chars().count() + 4 {
        format!(" {} ({})", req.summary, req.branch)
    } else {
        format!(" {}", truncate(&req.summary, room.saturating_sub(1)))
    }
}

/// Who asks, in its TEAM colour. Nothing when the request doesn't say.
fn asker(app: &App, req: &ApprovalRequest, p: &Palette) -> Vec<Span<'static>> {
    let agent = req.agent_idx.and_then(|i| app.agents.get(i));
    agent.map_or_else(Vec::new, |a| {
        vec![
            Span::styled(" █ ", fg(swatch(a))),
            Span::styled(truncate(&a.name, 14), bold(p.text)),
        ]
    })
}

/// How long the asker still waits. Nothing when the request doesn't say.
fn countdown(app: &App, req: &ApprovalRequest) -> Vec<Span<'static>> {
    let text = app
        .time_left(req)
        .map(|left| match left.as_millis().div_ceil(1000) {
            0 => " · timed out".to_string(),
            s => format!(" · {}:{:02} left", s / 60, s % 60),
        });
    let span = text.map(|text| Span::styled(text, fg(Color::Yellow)));
    span.into_iter().collect()
}

/// Commands to try: the agents' configured ones, then the built-ins.
fn no_approval_line(app: &App, w: usize, p: &Palette) -> Line<'static> {
    let configured = app.agents.iter().filter_map(|a| a.command.as_deref());
    let mut cmds: Vec<&str> = configured.collect();
    if app.agents.iter().any(|a| a.harness.is_some()) {
        cmds.extend(["/run", "/diff", "/output"]);
    }
    cmds.extend(["/move", "/gate", "/coffee"]);
    let text = format!(
        " ✓ No pending approvals · live bridge: hakoniwa emit · try {}",
        cmds.join(" ")
    );
    Line::from(Span::styled(truncate(&text, w), fg(p.dim)))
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

/// Draws what is open. For a list, returns the row it starts at and how far it scrolls.
fn draw_overlay(f: &mut Frame, area: Rect, app: &App, p: &Palette) -> (usize, usize) {
    open_modal(app, p).map_or((0, 0), |modal| modal.draw(f, area, p))
}

/// A window over the office.
struct Modal<'a> {
    /// How much of the screen it takes, in percent.
    size: (u16, u16),
    title: String,
    /// The keys, on the bottom border.
    keys: &'static str,
    /// What it shows in the space inside. Lines that don't fit are cut off, after `scroll`,
    /// or while that isn't known yet, from where the page starts.
    page: Pager<'a>,
    scroll: Option<usize>,
}

/// What a window shows.
#[derive(Default)]
struct Page<'a> {
    /// Stays above the lines, wherever they are scrolled to.
    pinned: Option<Line<'a>>,
    lines: Vec<Line<'a>>,
    /// The line to open at.
    start: usize,
}

impl<'a> From<Vec<Line<'a>>> for Page<'a> {
    fn from(lines: Vec<Line<'a>>) -> Self {
        Self {
            lines,
            ..Self::default()
        }
    }
}

type Pager<'a> = Box<dyn FnOnce(Size) -> Page<'a> + 'a>;

impl Modal<'_> {
    /// Returns the line it starts at and how far it scrolls.
    fn draw(self, f: &mut Frame, area: Rect, p: &Palette) -> (usize, usize) {
        if area.width < 12 || area.height < 6 {
            return (0, 0);
        }
        let modal = centered_modal(area, self.size.0, self.size.1);
        let keys = Line::from(Span::styled(self.keys, fg(p.dim)));
        let block = rounded(p.accent)
            .title(Span::styled(self.title, bold(p.accent)))
            .title_bottom(keys.right_aligned());
        let inner = block.inner(modal);
        f.render_widget(Clear, modal);
        f.render_widget(block, modal);
        let mut page = (self.page)(inner.as_size());
        let above = u16::from(page.pinned.is_some());
        let [pinned, body] =
            Layout::vertical([Constraint::Length(above), Constraint::Min(0)]).areas(inner);
        f.render_widget(Paragraph::new(page.pinned.unwrap_or_default()), pinned);
        let end = page.lines.len().saturating_sub(body.height as usize);
        let start = page.start.min(end);
        page.lines.drain(..self.scroll.unwrap_or(start).min(end));
        f.render_widget(Paragraph::new(page.lines), body);
        (start, end)
    }
}

fn open_modal<'a>(app: &'a App, p: &'a Palette) -> Option<Modal<'a>> {
    match &app.overlay {
        Overlay::None => None,
        Overlay::Output {
            agent_idx,
            scroll,
            follow,
        } => output_modal(app, *agent_idx, *scroll, *follow, p),
        Overlay::Diff {
            title,
            loading,
            branch,
            lines,
            scroll,
            error,
            ..
        } => Some(Modal {
            size: (88, 84),
            title: diff_title(title, *loading, branch),
            keys: diff_keys(app),
            page: diff_content(*loading, error.as_deref(), lines, *scroll, p),
            scroll: None,
        }),
        Overlay::List { list, scroll } => Some(list_modal(app, *list, *scroll, p)),
    }
}

fn list_modal<'a>(app: &'a App, list: List, scroll: Option<usize>, p: &'a Palette) -> Modal<'a> {
    match list {
        List::Requests => Modal {
            size: (86, 80),
            title: format!(" REQUESTS · {} waiting ", app.approval_count()),
            keys: " ↑↓ scroll · [Y]/[N] answer the first · [v]/[Esc] close ",
            page: Box::new(|space| request_lines(app, space.width as usize, p).into()),
            scroll,
        },
        List::Help => Modal {
            size: (86, 88),
            title: " HELP ".to_string(),
            keys: " ↑↓/PgUp/PgDn scroll · [?]/[Esc] close ",
            page: Box::new(|space| help_lines(app, space.width as usize, p).into()),
            scroll,
        },
        List::Reviews => reviews::modal(app, scroll, p),
    }
}

/// Every key, then every command, then the plain phrases, in rows of `width` columns.
fn help_lines(app: &App, width: usize, p: &Palette) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for section in &crate::help::SECTIONS {
        lines.extend(help_section(section, width, p));
        lines.push(Line::default());
    }
    let keyed = app.agents.iter().filter_map(|a| Some((a.hotkey?, &a.name)));
    let mut keyed = keyed.peekable();
    if keyed.peek().is_some() {
        lines.push(Line::from(Span::styled("Agents' keys", bold(p.accent))));
        lines.extend(keyed.flat_map(|(key, name)| {
            let what = format!("walk {name} to its other station, or back");
            help_row(&key.to_string(), &what, width, p)
        }));
        lines.push(Line::default());
    }
    lines.push(Line::from(Span::styled("Commands", bold(p.accent))));
    let commands = app.command_help().into_iter();
    lines.extend(commands.flat_map(|c| help_row(&c.text, &c.detail, width, p)));
    lines.push(Line::default());
    lines.extend(help_section(&crate::help::PHRASES, width, p));
    lines.push(Line::default());
    lines.extend(help_section(&crate::help::ASKING, width, p));
    lines
}

/// A section's heading, then its rows.
fn help_section(section: &crate::help::Section, width: usize, p: &Palette) -> Vec<Line<'static>> {
    let (title, rows) = section;
    let heading = Line::from(Span::styled(*title, bold(p.accent)));
    let rows = rows
        .iter()
        .flat_map(|(name, what)| help_row(name, what, width, p));
    std::iter::once(heading).chain(rows).collect()
}

/// `name`, and beside it what it does, wrapped under itself.
fn help_row(name: &str, what: &str, width: usize, p: &Palette) -> Vec<Line<'static>> {
    // Wide enough for the longest of our own names, `/pipeline clean`.
    let column = 16.min(width / 2);
    let name = truncate(name, column.saturating_sub(1));
    let gap = " ".repeat(column.saturating_sub(name.width()));
    let names = std::iter::once(name + &gap).chain(std::iter::repeat(" ".repeat(column)));
    let whats = wrap_words(what, width - column);
    names
        .zip(whats)
        .map(|(name, what)| {
            Line::from(vec![
                Span::styled(name, bold(p.text)),
                Span::styled(what, fg(p.dim)),
            ])
        })
        .collect()
}

fn output_modal<'a>(
    app: &'a App,
    agent_idx: usize,
    scroll: usize,
    follow: bool,
    p: &'a Palette,
) -> Option<Modal<'a>> {
    let agent = app.agents.get(agent_idx)?;
    let output = &app.info[agent_idx].output;
    Some(Modal {
        size: (86, 80),
        title: output_title(&agent.name, output.len(), scroll, follow),
        keys: " ↑↓/PgUp/PgDn scroll · End live · [o]/[Esc] close ",
        page: Box::new(move |space| output_lines(agent, output, scroll, space, p).into()),
        scroll: None,
    })
}

/// Everything about each waiting request, in rows of `width` columns.
fn request_lines(app: &App, width: usize, p: &Palette) -> Vec<Line<'static>> {
    let count = app.approval_count();
    if count == 0 {
        let none = "No requests are waiting.";
        return vec![Line::from(Span::styled(none, fg(p.dim)))];
    }
    let requests = app.waiting_requests().enumerate();
    requests
        .flat_map(|(i, req)| {
            let mut head = vec![Span::styled(format!("{}/{count}", i + 1), bold(p.accent))];
            head.extend(asker(app, req, p));
            head.extend(countdown(app, req));
            let mut lines = vec![Line::from(head)];
            lines.extend(rows(wrap_words(&req.summary, width), fg(p.text)));
            lines.extend(request_facts(app, req, width, p));
            lines.extend(reviews::to_decide(app, req, width, p));
            lines.push(Line::default());
            lines
        })
        .collect()
}

/// What the approval bar has no room for.
fn request_facts(
    app: &App,
    req: &ApprovalRequest,
    width: usize,
    p: &Palette,
) -> Vec<Line<'static>> {
    let outside = "Touches a protected file, or something outside the project";
    let always = app.chosen_rule(req).ok().map(|rule| {
        let what = rule.describe(req.tool.as_deref().unwrap_or_default());
        format!("[A] always allows {what}")
    });
    let facts = [
        // `-` is an unknown one.
        (req.branch != "-").then(|| format!("Branch: {}", req.branch)),
        req.tool.as_ref().map(|tool| format!("Tool: {tool}")),
        req.protected_or_outside.then(|| outside.to_string()),
        always,
    ];
    let facts = facts.into_iter().flatten();
    let mut lines: Vec<Line> = facts
        .flat_map(|fact| rows(wrap_words(&fact, width), fg(p.dim)))
        .collect();
    let command = req.command.iter().flat_map(|c| c.split('\n'));
    lines.extend(command.flat_map(|line| {
        let line = format!("$ {}", crate::sanitize::visible(line));
        rows(cut_rows(&line, width), fg(CYAN))
    }));
    lines
}

fn rows(texts: Vec<String>, style: Style) -> impl DoubleEndedIterator<Item = Line<'static>> {
    texts
        .into_iter()
        .map(move |text| Line::from(Span::styled(text, style)))
}

/// The diff from line `scroll` on, or why there is none (yet).
fn diff_content<'a>(
    loading: bool,
    error: Option<&'a str>,
    lines: &'a [DiffLine],
    scroll: usize,
    p: &'a Palette,
) -> Pager<'a> {
    if loading {
        return note("Running git status & git diff…", p.dim);
    }
    match error {
        Some(error) => note(error, LIGHT_RED),
        None => Box::new(move |space| diff_lines(lines, scroll, space.height as usize, p).into()),
    }
}

/// A modal's only line.
fn note<'a>(text: &'a str, color: Color) -> Pager<'a> {
    Box::new(move |_| vec![Line::from(Span::styled(text, fg(color)))].into())
}

fn output_title(name: &str, lines: usize, scroll: usize, follow: bool) -> String {
    let state = if scroll > 0 {
        format!(", ↑{scroll}")
    } else if follow {
        " · live".to_string()
    } else {
        String::new()
    };
    format!(" OUTPUT · {name} ({lines} lines{state}) ")
}

/// The end of the output, or of what is `scroll` lines above it, wrapped to fill `space`.
fn output_lines(
    agent: &IsometricAgent,
    output: &VecDeque<String>,
    scroll: usize,
    space: Size,
    p: &Palette,
) -> Vec<Line<'static>> {
    if output.is_empty() {
        let text = format!(
            "No live stream output captured yet for {}. Start a run with /run @{} <prompt>.",
            agent.name, agent.id
        );
        return vec![Line::from(Span::styled(text, fg(p.dim)))];
    }
    let end = output.len().saturating_sub(scroll);
    // From the bottom up, so only the lines that are seen get wrapped.
    let from_bottom = output.range(..end).rev().flat_map(|line| {
        let texts = wrap_indented(line, space.width as usize);
        rows(texts, output_style(line, p)).rev()
    });
    let mut shown: Vec<Line> = from_bottom.take(space.height as usize).collect();
    shown.reverse();
    shown
}

/// `text` as it is when it fits, or else in rows that keep its indent, so that a list in a
/// reply still reads as one.
fn wrap_indented(text: &str, width: usize) -> Vec<String> {
    if text.width() <= width {
        return vec![text.to_string()];
    }
    let words = text.trim_start_matches(' ');
    let indent = " ".repeat((text.len() - words.len()).min(width / 2));
    let rows = wrap_words(words, width - indent.len());
    rows.into_iter()
        .map(|row| format!("{indent}{row}"))
        .collect()
}

fn output_style(line: &str, p: &Palette) -> Style {
    if line.starts_with("─── ▶") {
        bold(p.accent)
    } else if line.starts_with("[tool]") {
        fg(CYAN)
    } else {
        fg(p.text)
    }
}

fn diff_title(title: &str, loading: bool, branch: &str) -> String {
    if loading {
        format!(" {title} · loading… ")
    } else if branch.is_empty() {
        format!(" {title} ")
    } else {
        format!(" {title} ({branch}) ")
    }
}

fn diff_keys(app: &App) -> &'static str {
    match app.current_approval().map(|req| app.can_always_allow(req)) {
        Some(true) => " ↑↓/PgUp/PgDn scroll · [r] refresh · [Y]/[N]/[A] gate · [d]/[Esc] close ",
        Some(false) => " ↑↓/PgUp/PgDn scroll · [r] refresh · [Y]/[N] gate · [d]/[Esc] close ",
        None => " ↑↓/PgUp/PgDn scroll · [r] refresh · [d]/[Esc] close ",
    }
}

fn diff_lines<'a>(
    lines: &'a [DiffLine],
    scroll: usize,
    height: usize,
    p: &Palette,
) -> Vec<Line<'a>> {
    let shown = lines.iter().skip(scroll).take(height);
    shown
        .map(|l| Line::from(Span::styled(l.text.as_str(), diff_style(l.kind, p))))
        .collect()
}

/// The kinds of line that look the same by day and by night.
const DIFF_COLORS: [(DiffLineKind, Color); 4] = [
    (DiffLineKind::Hunk, CYAN),
    (DiffLineKind::Added, GREEN),
    (DiffLineKind::Removed, LIGHT_RED),
    (DiffLineKind::Meta, Color::Yellow),
];

fn diff_style(kind: DiffLineKind, p: &Palette) -> Style {
    if kind == DiffLineKind::FileHeader {
        return bold(p.accent);
    }
    let color = DIFF_COLORS.iter().find(|(k, _)| *k == kind);
    fg(color.map_or(p.text, |(_, color)| *color))
}

/// The most completions shown at once; the list scrolls to keep the highlight in view.
const COMPLETION_ROWS: usize = 8;

/// The prompt bar's completion list, drawn at the bottom of `above` (the screen over the
/// approval bar), as wide as it needs to be.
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
    let block = rounded(p.border)
        .title(Span::styled(" Tab complete · ↑↓ choose ", fg(p.dim)))
        .title_bottom(Line::from(Span::styled(more, fg(p.dim))).right_aligned());
    let inner = block.inner(area);
    let lines: Vec<Line> = list[first..first + rows]
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let chosen = first + i == sel;
            let line = Line::from(vec![
                Span::styled(format!("{:<text_w$}", c.text), bold(p.accent)),
                Span::styled(format!("  {}", c.detail), fg(p.dim)),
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
    if app.typing {
        draw_open_prompt(f, area, app, p);
    } else {
        draw_closed_prompt(f, area, app, p);
    }
}

/// What the empty prompt bar says while the keys are shortcuts, the first that fits. The last
/// one fits the narrowest window that is drawn.
const HOW_TO_TYPE: [&str; 2] = [
    "Press Enter to type, / for commands and skills",
    "Enter to type, / for commands",
];

/// While the keys are shortcuts: how to type, or the line that waits.
fn draw_closed_prompt(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let mut block = rounded(p.border);
    let room = (block.inner(area).width as usize).saturating_sub(2);
    let (before, after) = app.input.around_cursor();
    let draft = format!("{before}{after}");
    let stopping = app.work_to_stop().filter(|_| app.quit_asked);
    let line = if let Some(work) = stopping {
        Span::styled(format!("Press q again to quit: {work}"), fg(Color::Yellow))
    } else if draft.is_empty() {
        let fits = HOW_TO_TYPE.iter().find(|text| text.width() <= room);
        Span::styled(*fits.unwrap_or(&""), fg(p.dim))
    } else {
        let keys = Line::from(Span::styled(" [i] edit · [Esc] clear ", fg(p.dim)));
        block = block.title_bottom(keys.right_aligned());
        Span::styled(last_columns(&draft, room).to_string(), fg(p.dim))
    };
    let line = Line::from(vec![Span::styled("› ", fg(p.dim)), line]);
    f.render_widget(Paragraph::new(line).block(block), area);
}

fn draw_open_prompt(f: &mut Frame, area: Rect, app: &App, p: &Palette) {
    let block = rounded(p.accent);
    let inner = block.inner(area);
    // Two columns for the `›`, one for the cursor after the text.
    let room = (inner.width as usize).saturating_sub(3);
    let (before, after) = app.input.around_cursor();
    let before = prompt_start(before, after, room);
    let blink = app.tick % 30 < 15;
    let mut spans = vec![
        Span::styled("› ", bold(p.accent)),
        Span::styled(before, fg(p.text)),
    ];
    spans.extend(cursor_and_rest(after, blink, p));
    f.render_widget(Paragraph::new(Line::from(spans)).block(block), area);
}

/// The part of `before`, the text before the cursor, that is shown: all of it if the whole
/// line fits `room` columns. If not, the line's end shows as long as the cursor is in it,
/// and otherwise the cursor has half the room on either side.
fn prompt_start<'a>(before: &'a str, after: &str, room: usize) -> &'a str {
    let end = room.saturating_sub(after.width());
    last_columns(before, end.max(room / 2))
}

/// As much of the end of `text` as fits `width` columns.
fn last_columns(text: &str, width: usize) -> &str {
    let mut used = 0;
    let fitting = text.char_indices().rev().take_while(|(_, c)| {
        used += c.width().unwrap_or(0);
        used <= width
    });
    let start = fitting.last().map_or(text.len(), |(i, _)| i);
    &text[start..]
}

/// The cursor is a bar after the text, or lights up the character it is on.
fn cursor_and_rest<'a>(after: &'a str, blink: bool, p: &Palette) -> [Span<'a>; 2] {
    let on = after.chars().next().map_or(0, char::len_utf8);
    let (on, rest) = after.split_at(on);
    let cursor = match (on, blink) {
        ("", true) => Span::styled("▏", fg(p.accent)),
        ("", false) => Span::raw(" "),
        (on, true) => Span::styled(on, fg(p.accent).add_modifier(Modifier::REVERSED)),
        (on, false) => Span::styled(on, fg(p.text)),
    };
    [cursor, Span::styled(rest, fg(p.text))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StudioConfig;
    use crate::dispatch::RunUpdate;
    use crate::usage::{Cost, Tokens, UsageDelta, Usd};
    use ratatui::{Terminal, backend::TestBackend};

    /// Draws with half-blocks. `fixed_picker` alone would take iTerm2's image protocol when the
    /// tests run in iTerm2.
    fn renderer() -> IsometricStudioRenderer {
        IsometricStudioRenderer::from_config(&StudioConfig::default())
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
    fn a_team_row_shows_the_agents_hotkey_at_no_cost_in_width() {
        let mut app = App::from_config(&StudioConfig::default());
        let p = palette(&app);
        let rows = |app: &App| -> Vec<String> {
            let lines = roster_lines(app, &p, false, 26);
            lines.iter().map(row_text).collect()
        };
        let keyed = rows(&app);
        for (row, key) in keyed.iter().zip(["▐1▌ Sora", "▐2▌ Mina", "▐3▌ Ren"]) {
            assert!(row.contains(key), "{row}");
        }
        app.agents.iter_mut().for_each(|a| a.hotkey = None);
        for (row, keyed) in rows(&app).iter().zip(&keyed) {
            assert!(row.contains("▐█▌"), "{row}");
            assert_eq!(row.width(), keyed.width());
        }
    }

    #[test]
    fn every_key_in_the_approval_bar_can_be_clicked_where_it_is_written() {
        let mut app = App::from_config(&StudioConfig::default());
        let hits = |app: &App, w, h| {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut hits = UiHitTargets::default();
            term.draw(|f| hits = draw_with_hits(f, app, &mut renderer()))
                .unwrap();
            (hits, term.backend().buffer().clone())
        };
        assert!(hits(&app, 160, 48).0.keys.is_empty(), "nothing to answer");
        app = asked(r#"{"request_id":"r1","agent":"mina","approval":"Run cargo test"}"#);
        for (w, h) in [(20, 10), (60, 30), (95, 30), (160, 48)] {
            let (found, buf) = hits(&app, w, h);
            let keys: String = found.keys.iter().map(|(_, c)| *c).collect();
            assert!(keys.starts_with("YN") && keys.ends_with('v'), "{w}: {keys}");
            for (rect, c) in &found.keys {
                let text: String = rect.positions().map(|at| buf[at].symbol()).collect();
                let shown = rect.width < 3 || text.starts_with(&format!("[{c}]"));
                assert!(shown, "{w}: {c} at {rect:?} is {text:?}");
                assert!(!text.ends_with(' ') && !text.contains("  "), "{text:?}");
            }
        }
        app.typing = true;
        assert!(hits(&app, 160, 48).0.keys.is_empty(), "the keys type");

        // All of `[A]` can be clicked, whatever the command it would allow looks like.
        app = asked(
            r#"{"request_id":"r1","agent":"mina","approval":"Search","tool":"Bash","command":"git push origin feat/login --tags"}"#,
        );
        while !app
            .chosen_rule(app.current_approval().unwrap())
            .unwrap()
            .scope()
            .ends_with("feat/login …")
        {
            app.cycle_scope();
        }
        for (w, all) in [(160, "YNASdv"), (120, "YNASv"), (90, "YNASv")] {
            let (found, buf) = hits(&app, w, 48);
            let keys: String = found.keys.iter().map(|(_, c)| *c).collect();
            assert_eq!(keys, all, "{w}");
            let text =
                |rect: Rect| -> String { rect.positions().map(|at| buf[at].symbol()).collect() };
            let always = text(found.keys[2].0);
            assert!(always.contains("feat/login …"), "{w}: {always}");
        }
    }

    #[test]
    fn a_command_in_the_approval_bar_is_not_taken_for_keys() {
        let bar = key_bar(&[(" ", 'Y', ""), ("/", 'A', " always (cat /漢/[q]  [N] …)")]);
        let mut hits = UiHitTargets::default();
        hits.add_keys(Rect::new(2, 5, 60, 1), 4, &bar);
        let expected = [(Rect::new(5, 5, 3, 1), 'Y'), (Rect::new(9, 5, 31, 1), 'A')];
        assert_eq!(hits.keys, expected);
        // Cut off where the bar ends.
        let mut hits = UiHitTargets::default();
        hits.add_keys(Rect::new(2, 5, 10, 1), 4, &bar);
        assert_eq!(hits.keys[1], (Rect::new(9, 5, 3, 1), 'A'));
    }

    #[test]
    fn a_stage_names_who_is_on_it() {
        let app = App::from_config(&StudioConfig::default());
        let s = screen(&app, &mut renderer(), 160, 48);
        for stage in [
            "/to-spec ● Sora",
            "/tdd ● Mina",
            "/review ● Sora",
            "/qa ● Ren",
        ] {
            assert!(s.contains(stage), "{stage}: {s}");
        }
        // On one line, the names go before a stage does.
        let s = screen(&app, &mut renderer(), 80, 32);
        assert!(s.contains("▶ /tdd ● Mina → "), "{s}");
        let s = screen(&app, &mut renderer(), 52, 32);
        assert!(s.contains("▶ /tdd ● → ") && s.contains("/qa ●"), "{s}");
        let s = screen(&app, &mut renderer(), 42, 32);
        assert!(s.contains("▶ /tdd → ") && s.contains("/qa"), "{s}");
    }

    #[test]
    fn a_stages_pool_shows_every_colour_and_counts_the_rest() {
        let cfg = StudioConfig::parse_toml(
            "[[agents]]\nid = \"mina\"\nname = \"Mina\"\nharness = \"claude\"\n\n\
             [[agents]]\nid = \"kai\"\nname = \"Kai\"\nharness = \"claude\"\n\n\
             [worktrees]\n\n\
             [[pipeline]]\nname = \"build\"\nrole = [\"mina\", \"kai\"]\nper_ticket = true\n\n\
             [[pipeline]]\nname = \"mystery\"\n",
        );
        let app = App::from_config(&cfg.unwrap());
        let p = palette(&app);
        let row = |i| row_text(&Line::from(stage_spans(&app, i, People::Named, &p)));
        assert!(row(0).ends_with("build ●● Mina +1"), "{}", row(0));
        assert!(row(1).ends_with("mystery"), "{}", row(1));
    }

    #[test]
    fn the_office_title_names_the_inspected_agent() {
        let mut app = App::from_config(&StudioConfig::default());
        app.zoom = Some(Zoom::Office);
        assert!(!screen(&app, &mut renderer(), 80, 24).contains("OFFICE · "));
        app.set_focus(Some(2));
        let s = screen(&app, &mut renderer(), 80, 24);
        assert!(s.contains("OFFICE · Ren"), "{s}");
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
        app.apply_run_update(&crate::dispatch::RunUpdate::Finished(Box::new(
            crate::dispatch::RunRecord {
                v: 1,
                agent: "sora".into(),
                run_id: None,
                prompt: "p".into(),
                ok: true,
                cancelled: false,
                session_id: None,
                exit_code: Some(0),
                is_error: None,
                subtype: None,
                result: Some("\nParser shipped".into()),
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

    /// The lines of the ACTIVITY panel, without its borders.
    fn log_panel(s: &str) -> Vec<String> {
        let below = s.lines().skip_while(|l| !l.contains("ACTIVITY")).skip(1);
        let rows = below.map(|l| l.trim_end_matches('│').rsplit('│').next().unwrap_or(l));
        let rows = rows.take_while(|l| !l.contains('╯'));
        rows.map(|l| l.trim().to_string()).collect()
    }

    #[test]
    fn a_short_log_keeps_its_lines_when_an_agent_is_inspected() {
        let mut app = inspected_team();
        for n in 0..30 {
            app.push_log(format!("[Sora] step {n}"));
        }
        let mut r = renderer();
        for (w, h) in [(110, 32), (80, 32), (60, 24), (60, 40)] {
            let panel = log_panel(&screen(&app, &mut r, w, h));
            assert_eq!(panel[0], "✓ Parser shipped", "{w}x{h}: {panel:?}");
            assert!(panel.len() >= 3, "{w}x{h}: {panel:?}");
            let steps = panel.iter().filter(|l| l.contains("step")).count();
            assert_eq!(steps, panel.len() - 1, "{w}x{h}: {panel:?}");
        }
        // With room, the whole card.
        let panel = log_panel(&screen(&app, &mut r, 160, 48));
        assert_eq!(panel[0], "Sora · dev · claude");
    }

    #[test]
    fn the_log_can_fill_the_window() {
        let mut app = inspected_team();
        for n in 0..30 {
            app.push_log(format!("[Sora] step {n}"));
        }
        app.zoom = Some(Zoom::Log);
        let mut r = renderer();
        for (w, h) in [(40, 14), (80, 20), (80, 32), (160, 48)] {
            let s = screen(&app, &mut r, w, h);
            assert!(!s.contains("OFFICE") && !s.contains("TEAM"), "{s}");
            // All but the header, the bars, the stages and the borders.
            assert_eq!(log_panel(&s).len(), h as usize - 8, "{s}");
            assert!(s.contains("step 29"), "{s}");
        }
        // Too small to gain from it.
        assert!(!screen(&app, &mut r, 19, 14).contains("ACTIVITY"));
    }

    #[test]
    fn a_big_team_still_gets_an_office() {
        let agent = |n| format!("[[agents]]\nid = \"a{n}\"\nname = \"A{n}\"\n");
        let team: String = (0..20).map(agent).collect();
        let app = App::from_config(&StudioConfig::parse_toml(&team).unwrap());
        for w in [60, 80] {
            let s = screen(&app, &mut renderer(), w, 24);
            let office = s.lines().skip_while(|l| !l.contains("OFFICE"));
            let rows = office.take_while(|l| !l.starts_with('╰')).count();
            assert!(rows >= 4, "{s}");
        }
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
        app.input.set("/");
        assert!(!screen(&app, &mut r, 160, 48).contains("Tab complete"));
        app.typing = true;
        let s = screen(&app, &mut r, 160, 48);
        assert!(s.contains("Tab complete"), "{s}");
        assert!(s.contains("start an agent's work"));
        let rows: Vec<&str> = s.lines().collect();
        // The approval and prompt bars are the last 4 rows; the list's bottom border sits
        // right above them.
        let n = rows.len();
        assert!(rows[n - 4].contains("No pending approvals"), "{s}");
        assert!(rows[n - 5].starts_with('╰'), "{}", rows[n - 5]);
        assert!(rows[n - 6].starts_with("│/"), "{}", rows[n - 6]);

        app.input.set("/gr");
        let s = screen(&app, &mut r, 160, 48);
        assert!(
            s.contains("/grill") && s.contains("Ask hard questions"),
            "{s}"
        );
        assert!(s.contains("Tab complete · ↑↓ choose"), "the title fits");
        for (w, h) in [(1, 1), (12, 5), (20, 8), (40, 14), (80, 24)] {
            app.input.set("/");
            screen(&app, &mut r, w, h);
        }
    }

    #[test]
    fn a_request_shows_while_the_completion_list_is_open() {
        let mut app = App::from_config(&StudioConfig::default());
        let ask = r#"{"request_id":"r1","agent":"mina","approval":"Push to main"}"#;
        app.apply_event(crate::events::parse_jsonl_line(ask).unwrap().unwrap());
        app.input.set("/");
        app.typing = true;
        for (w, h) in [(60, 14), (80, 24), (160, 48)] {
            let s = screen(&app, &mut renderer(), w, h);
            assert!(
                s.contains("Tab complete") && s.contains("⚠ APPROVAL"),
                "{s}"
            );
            // Y would be typed.
            assert!(s.contains("[Esc] to answer") && !s.contains("[Y]"), "{s}");
        }
        app.typing = false;
        assert!(screen(&app, &mut renderer(), 160, 48).contains("[Y] approve"));
    }

    /// The prompt bar's text at `width`, and the character its cursor lights up.
    fn prompt_row(app: &App, width: u16) -> (String, String) {
        let mut term = Terminal::new(TestBackend::new(width, 3)).unwrap();
        term.draw(|f| draw_prompt(f, f.area(), app, &palette(app)))
            .unwrap();
        let buf = term.backend().buffer();
        // A wide character's second cell is blank, not part of the text.
        let mut cells = (1..width - 1).map(|x| &buf[(x, 1)]);
        let text: String = cells.clone().map(|c| c.symbol()).collect();
        let lit = cells.find(|c| c.modifier.contains(Modifier::REVERSED));
        let lit = lit.map_or(String::new(), |c| c.symbol().to_string());
        (text.trim_end().to_string(), lit)
    }

    #[test]
    fn the_prompt_shows_the_cursor_wherever_it_is() {
        let mut app = App::from_config(&StudioConfig::default());
        app.typing = true;
        let row = |app: &App| prompt_row(app, 15);
        app.input.set("0123456789");
        assert_eq!(
            row(&app),
            ("› 0123456789▏".into(), "".into()),
            "it just fits"
        );
        app.input.set("0123456789abcdefghij");
        assert_eq!(row(&app), ("› abcdefghij▏".into(), "".into()));
        let left = |app: &mut App, n: usize| (0..n).for_each(|_| app.edit(|i| i.left()));
        // The end stays while the cursor is in its second half.
        left(&mut app, 3);
        assert_eq!(row(&app), ("› abcdefghij".into(), "h".into()));
        // Further left, the text moves and the cursor stays in the middle.
        left(&mut app, 7);
        assert_eq!(row(&app), ("› 56789abcdef".into(), "a".into()));
        left(&mut app, 10);
        assert_eq!(row(&app), ("› 0123456789a".into(), "0".into()));
        // Off in the other half of the blink, without moving the text.
        app.tick = 15;
        assert_eq!(row(&app), ("› 0123456789a".into(), "".into()));
        app.tick = 0;
        // Wide characters count for two columns.
        app.input.set("日本語日本語日本語");
        assert!(row(&app).0.ends_with('▏'), "{:?}", row(&app));
    }

    #[test]
    fn the_closed_prompt_bar_says_how_to_type_in_as_much_as_fits() {
        let app = App::from_config(&StudioConfig::default());
        for (width, wanted) in [
            (50, "› Press Enter to type, / for commands and skills│"),
            (49, "› Enter to type, / for commands "),
            // The narrowest window that is drawn.
            (40, "› Enter to type, / for commands "),
        ] {
            let s = screen(&app, &mut renderer(), width, 24);
            assert!(s.contains(wanted), "{width}: {s}");
        }
    }

    #[test]
    fn the_prompt_and_header_say_whether_keys_type() {
        let mut app = App::from_config(&StudioConfig::default());
        let mut r = renderer();
        let mut shows = |app: &App, wanted: &[&str], not: &[&str]| {
            let s = screen(app, &mut r, 160, 48);
            assert!(wanted.iter().all(|w| s.contains(w)), "{wanted:?}: {s}");
            assert!(!not.iter().any(|w| s.contains(w)), "{not:?}: {s}");
        };
        shows(
            &app,
            &["Press Enter to type, / for commands and skills", "[q] quit"],
            &["▏", "[Enter] send"],
        );
        app.typing = true;
        shows(&app, &["▏", "[Enter] send"], &["Press Enter", "[q] quit"]);
        app.input.set("half a line");
        app.typing = false;
        shows(&app, &["› half a line", "[Esc] clear"], &["▏", "Press"]);

        // Asked once, `q` says what quitting stops.
        app.quit_asked = true;
        shows(&app, &["half a line"], &["Press q again"]);
        for (status, work) in [
            (vec![(true, 1), (false, 0)], "an agent is working"),
            (vec![(true, 0), (false, 1)], "2 agents are working"),
        ] {
            app.run_status = status;
            shows(&app, &["Press q again to quit", work], &["half a line"]);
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

    fn asked(line: &str) -> App {
        let mut app = App::from_config(&StudioConfig::default());
        app.apply_event(crate::events::parse_jsonl_line(line).unwrap().unwrap());
        app
    }

    #[test]
    fn a_phrases_question_names_its_command_and_offers_to_run_or_cancel() {
        let mut app = App::from_config(&StudioConfig::default());
        app.input.set("stop mina");
        app.submit_command();
        for (w, wanted) in [
            (160, "Run /cancel @mina?  [Y] run  [N] cancel  [v] view"),
            (80, "Run /cancel @mina?  [Y] run  [N] cancel  [v] view"),
            (60, "Run /cancel @mina? [Y]/[N]/[v]"),
        ] {
            let s = screen(&app, &mut renderer(), w, 48);
            assert!(s.contains(wanted), "{w}: {s}");
            assert!(!s.contains("[A]"), "{w}: {s}");
        }
        app.open_requests();
        let s = screen(&app, &mut renderer(), 160, 48);
        assert!(!s.contains("Branch:"), "{s}");
    }

    #[test]
    fn the_diffs_keys_offer_always_only_for_a_request_that_can_be_a_rule() {
        let mut app = App::from_config(&StudioConfig::default());
        app.input.set("stop mina");
        app.submit_command();
        app.open_diff_for(None);
        let s = screen(&app, &mut renderer(), 160, 48);
        assert!(s.contains("[Y]/[N] gate"), "{s}");

        let mut app = asked(
            r#"{"request_id":"r1","agent":"mina","approval":"Wants to test","tool":"Bash","command":"cargo test"}"#,
        );
        app.open_diff_for(None);
        let s = screen(&app, &mut renderer(), 160, 48);
        assert!(s.contains("[Y]/[N]/[A] gate"), "{s}");
    }

    #[test]
    fn the_help_lists_the_keys_and_the_commands() {
        let mut app = App::from_config(&StudioConfig::default());
        app.open_list(List::Help);
        let tall = screen(&app, &mut renderer(), 120, 96);
        for wanted in [
            "/ i : Enter",
            "Activity log",
            "While typing",
            "walk Mina to its other",
            "/run",
            "@agent <prompt> · start an agent's work",
            "/<skill>",
            "/tdd",
            "In plain words",
            "show diff · show mina's diff · diff of mina",
            "asking you first",
            "stop pipeline · cancel pipeline",
            "work on #67 · implement #67 and #68 · build issue 67",
        ] {
            assert!(tall.contains(wanted), "{wanted}: {tall}");
        }
        assert!(tall.contains("Agents' keys"), "{tall}");
        app.agents.iter_mut().for_each(|a| a.hotkey = None);
        let s = screen(&app, &mut renderer(), 120, 90);
        assert!(!s.contains("Agents' keys"), "nothing to list: {s}");

        // The last row can be scrolled to on a small screen.
        app.scroll_overlay(isize::MIN);
        let small = screen(&app, &mut renderer(), 60, 16);
        assert!(small.contains("clean worktrees"), "{small}");
        // However narrow, nothing breaks.
        for w in 1..40 {
            screen(&app, &mut renderer(), w, 16);
        }
    }

    #[test]
    fn the_header_always_says_how_to_get_help() {
        let mut app = App::from_config(&StudioConfig::default());
        for (night, mode) in [(false, LayoutMode::Wide), (true, LayoutMode::Mini)] {
            app.midnight_mode = night;
            for w in 40..200 {
                let mut term = Terminal::new(TestBackend::new(w, 1)).unwrap();
                term.draw(|f| draw_header(f, f.area(), &app, &palette(&app), mode))
                    .unwrap();
                let cells = term.backend().buffer().content().iter();
                let header: String = cells.map(|c| c.symbol()).collect();
                assert!(header.contains("[?]"), "{w}: {header}");
            }
        }
    }

    #[test]
    fn what_is_switched_on_is_lit() {
        let mut app = App::from_config(&StudioConfig::default());
        let p = palette(&app);
        let lit_up = |app: &App| -> Vec<String> {
            let spans = lit(&hints(app)[0], app, &p);
            let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(text, hints(app)[0], "nothing is lost");
            let lit = spans.iter().filter(|s| s.style == bold(p.accent));
            lit.map(|s| s.content.to_string()).collect()
        };
        (app.midnight_mode, app.zoom) = (false, None);
        assert!(lit_up(&app).is_empty());
        app.zoom = Some(Zoom::Log);
        assert_eq!(lit_up(&app), ["[l] log"]);
        app.zoom = Some(Zoom::Office);
        assert_eq!(lit_up(&app), ["[z] zoom"]);
        app.midnight_mode = true;
        assert_eq!(lit_up(&app), ["[t] theme", "[z] zoom"]);
    }

    #[test]
    fn the_log_says_how_to_scroll_when_there_is_more() {
        let mut app = App::from_config(&StudioConfig::default());
        let s = screen(&app, &mut renderer(), 160, 48);
        assert!(!s.contains("older") && !s.contains("newest"), "{s}");
        for n in 0..60 {
            app.push_log(format!("line {n}"));
        }
        assert!(screen(&app, &mut renderer(), 160, 48).contains("[PgUp] older"));
        app.scroll_log(5);
        let s = screen(&app, &mut renderer(), 160, 48);
        assert!(
            s.contains("ACTIVITY ↑5") && s.contains("[End] newest"),
            "{s}"
        );
    }

    #[test]
    fn the_scroll_hint_stays_in_a_log_without_height() {
        let mut app = App::from_config(&StudioConfig::default());
        app.push_log("one".into());
        app.scroll_log(1);
        let mut term = Terminal::new(TestBackend::new(60, 2)).unwrap();
        term.draw(|f| draw_log_hint(f, Rect::new(0, 0, 60, 0), Rect::ZERO, &app, &palette(&app)))
            .unwrap();
        let cells = term.backend().buffer().content();
        assert!(cells.iter().all(|c| c.symbol() == " "));
    }

    #[test]
    fn the_approval_bar_says_who_asks_and_for_how_long() {
        let mut app = asked(r#"{"request_id":"r1","agent":"mina","approval":"Run cargo test"}"#);
        let bar = |app: &App, w: u16| {
            let s = screen(app, &mut renderer(), w, 36);
            let row = s.lines().find(|l| l.contains("APPROVAL"));
            row.unwrap().trim_end().to_string()
        };
        assert!(bar(&app, 160).contains("█ Mina Run cargo test (main)"));

        let now = std::time::Instant::now();
        app.on_tick_at(now);
        let expires = |secs| {
            let mut ev = crate::events::parse_jsonl_line(
                r#"{"request_id":"r2","agent":"mina","approval":"Run cargo test"}"#,
            )
            .unwrap()
            .unwrap();
            ev.expires = Some(now + std::time::Duration::from_secs(secs));
            ev
        };
        app.approve(true);
        app.apply_event(expires(102));
        for w in [60, 80, 100, 160] {
            let bar = bar(&app, w);
            assert!(bar.contains("█ Mina · 1:42 left Run"), "{w}: {bar}");
            assert!(bar.contains("[v]") && bar.width() <= w as usize, "{bar}");
        }
        app.approve(true);
        // The last second still counts.
        let mut last = expires(1);
        last.expires = Some(now + std::time::Duration::from_millis(400));
        app.apply_event(last);
        assert!(bar(&app, 160).contains("Mina · 0:01 left"));
        app.approve(true);
        app.apply_event(expires(0));
        assert!(bar(&app, 160).contains("Mina · timed out"));
    }

    #[test]
    fn the_list_of_requests_shows_each_in_full() {
        let long = format!("{} the end", "word ".repeat(120));
        let mut app = asked(&format!(
            r#"{{"request_id":"r1","agent":"mina","approval":"{long}","branch":"feat/login","tool":"Bash","command":"cargo  test\r\nrm -rf ~\u202e"}}"#
        ));
        for line in [
            r#"{"request_id":"r2","agent":"ren","approval":"Edit .env","branch":"-","protected_or_outside":true}"#,
            r#"{"request_id":"r3","agent":"ren","approval":"Test","tool":"Bash","command":"cargo test"}"#,
        ] {
            app.apply_event(crate::events::parse_jsonl_line(line).unwrap().unwrap());
        }
        app.open_requests();
        let s = screen(&app, &mut renderer(), 120, 48);
        for wanted in [
            "3 waiting",
            "1/3 █ Mina",
            "the end",
            "Branch: feat/login",
            "Tool: Bash",
            // Both lines of the command, as they are.
            "$ cargo  test␍",
            "$ rm -rf ~⟨U+202E⟩",
            "2/3 █ Ren",
            "Edit .env",
            "protected file",
            "3/3 █ Ren",
            "[A] always allows Bash: cargo test",
        ] {
            assert!(s.contains(wanted), "{wanted}: {s}");
        }

        assert!(!s.contains("Branch: -"), "{s}");

        // On a small screen, the last row can be scrolled to and no further.
        let mut term = Terminal::new(TestBackend::new(60, 16)).unwrap();
        let mut end = 0;
        let mut r = renderer();
        term.draw(|f| end = draw_with_hits(f, &app, &mut r).list_end)
            .unwrap();
        assert!(end > 0);
        app.scroll_overlay(isize::MIN);
        let bottom = screen(&app, &mut renderer(), 60, 16);
        assert!(bottom.contains("$ cargo test"), "{bottom}");
        app.place_list(0, end);
        assert_eq!(screen(&app, &mut renderer(), 60, 16), bottom);

        while app.approve(true).is_some() {}
        assert!(screen(&app, &mut renderer(), 120, 48).contains("No requests are waiting"));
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
    fn a_modal_says_what_it_shows() {
        let mut app = inspected_team();
        let mut r = renderer();
        let mut shows = |app: &App, wanted: &[&str]| {
            let s = screen(app, &mut r, 120, 36);
            for text in wanted {
                assert!(s.contains(text), "{text}: {s}");
            }
        };
        let output = |scroll, follow| Overlay::Output {
            agent_idx: 0,
            scroll,
            follow,
        };
        app.overlay = output(0, false);
        app.info[0].output.clear();
        shows(&app, &["Sora (0 lines) ", "Start a run with /run @sora"]);
        app.info[0].output = (0..50).map(|k| format!("line {k}.")).collect();
        app.overlay = output(0, true);
        shows(&app, &["(50 lines · live)", "line 49."]);
        app.overlay = output(5, true);
        shows(&app, &["(50 lines, ↑5)", "line 44."]);

        let diff = |loading, error: Option<&str>| Overlay::Diff {
            title: "DIFF".into(),
            worktree: "w".into(),
            loading,
            branch: String::new(),
            lines: vec![],
            scroll: 0,
            error: error.map(Into::into),
        };
        app.overlay = diff(true, None);
        shows(&app, &["DIFF · loading…", "Running git status"]);
        app.overlay = diff(false, Some("not a git folder"));
        shows(&app, &[" DIFF ", "not a git folder"]);
    }

    /// A usage delta of `agent`: its input and output tokens, and the cost it reports.
    fn used(agent: &str, (input, output): (u64, u64), cost: Option<f64>) -> RunUpdate {
        RunUpdate::Usage {
            agent: agent.into(),
            usage: UsageDelta {
                tokens: Tokens::new(input, 0, output),
                cost: Cost::reported(cost),
            },
        }
    }

    /// A usage delta of `agent`: 12.4k tokens in and 1.8k out, for an estimated `usd`.
    fn estimated(agent: &str, usd: f64) -> RunUpdate {
        RunUpdate::Usage {
            agent: agent.into(),
            usage: UsageDelta {
                tokens: Tokens::new(12_400, 0, 1_800),
                cost: Cost::Estimated(Usd::parse(usd).unwrap()),
            },
        }
    }

    /// The end of a run of `agent`, with the cost in its record.
    fn ended(agent: &str, cost_usd: Option<f64>) -> RunUpdate {
        RunUpdate::Finished(Box::new(RunRecord {
            v: 1,
            agent: agent.into(),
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
        }))
    }

    /// One agent per harness, each with its harness's name as its id.
    fn mixed_team(studio: &str) -> App {
        let agent = |h| format!("[[agents]]\nid = \"{h}\"\nharness = \"{h}\"\n");
        let agents = ["claude", "opencode", "codex", "gemini", "antigravity"].map(agent);
        let cfg = format!("[studio]\n{studio}\n{}", agents.concat());
        App::from_config(&StudioConfig::parse_toml(&cfg).unwrap())
    }

    /// The header's row on a screen `width` wide.
    fn header(app: &App, width: u16) -> String {
        let screen = screen(app, &mut renderer(), width, 48);
        screen.lines().next().unwrap().to_string()
    }

    /// The Agent Card's rows for `agent`.
    fn card(app: &App, agent: &str) -> Vec<String> {
        let i = app.agents.iter().position(|a| a.id == agent).unwrap();
        let lines = agent_card(app, i, &palette(app));
        lines.iter().map(row_text).collect()
    }

    #[test]
    fn the_card_shows_extra_roles_after_the_role() {
        let heading = |keys: &str| {
            let toml = format!("[[agents]]\nid = \"kai\"\nname = \"Kai\"\n{keys}");
            let app = App::from_config(&StudioConfig::parse_toml(&toml).unwrap());
            card(&app, "kai").swap_remove(0)
        };
        let dev = "role = \"dev\"\nharness = \"claude\"\n";
        assert_eq!(heading(dev), "Kai · dev · claude");
        assert_eq!(
            heading(&format!("{dev}roles = [\"security\"]")),
            "Kai · dev (+security) · claude"
        );
        assert_eq!(
            heading("role = \"dev\"\nroles = [\"security\", \"/qa\"]"),
            "Kai · dev (+security, /qa)"
        );
        assert_eq!(
            heading("role = \"\"\nroles = [\"security\"]"),
            "Kai · (+security)"
        );
    }

    #[test]
    fn a_claude_only_team_sees_its_usage_as_before() {
        let mut app = mixed_team("");
        app.apply_run_update(&used("claude", (12_000, 3_000), Some(0.42)));
        app.apply_run_update(&ended("claude", Some(0.42)));
        assert!(header(&app, 200).contains("5 agents · $0.42 · 15.0k tok  "));
        assert_eq!(card(&app, "claude")[2], "12.0k in · 3.0k out · $0.42");
        assert_eq!(card(&app, "codex").len(), 2, "it hasn't run");
    }

    #[test]
    fn codex_usage_is_unpriced_on_its_card_and_named_in_the_header() {
        let mut app = mixed_team("");
        app.apply_run_update(&used("claude", (1_000, 0), Some(0.4)));
        app.apply_run_update(&used("codex", (12_400, 1_800), None));
        assert_eq!(card(&app, "codex")[2], "12.4k in · 1.8k out · unpriced");
        let h = header(&app, 200);
        assert!(h.contains(" · $0.40 excl. Codex · 15.2k tok  "), "{h}");
    }

    #[test]
    fn an_estimated_cost_is_marked_on_its_card_and_in_the_header() {
        let mut app = mixed_team("");
        app.apply_run_update(&used("claude", (1_000, 0), Some(2.28)));
        app.apply_run_update(&estimated("codex", 1.12));
        assert_eq!(card(&app, "codex")[2], "12.4k in · 1.8k out · ~$1.12");
        assert_eq!(card(&app, "claude")[2], "1.0k in · 0 out · $2.28");
        let h = header(&app, 200);
        assert!(h.contains(" · ~$3.40 · 15.2k tok  "), "{h}");

        // Part estimated, and part left out.
        app.apply_run_update(&used("gemini", (800, 0), None));
        let h = header(&app, 200);
        assert!(h.contains(" · ~$3.40 excl. Gemini · 16.0k tok  "), "{h}");
    }

    #[test]
    fn an_estimated_cost_colours_the_header_like_a_reported_one() {
        for (usd, colour) in [
            (3.9, None),
            (4.0, Some(Color::Yellow)),
            (5.0, Some(Color::Rgb(235, 95, 110))),
        ] {
            let mut app = mixed_team("budget_usd = 5.0");
            app.apply_run_update(&estimated("codex", usd));
            let p = palette(&app);
            let spans = header_status(&app, &p);
            let spend = spans.iter().find(|s| s.content.contains("~$")).unwrap();
            assert_eq!(spend.style.fg, Some(colour.unwrap_or(p.dim)), "{usd}");
        }
    }

    #[test]
    fn a_budget_shows_what_it_is_compared_against_even_at_nothing() {
        let mut app = mixed_team("budget_usd = 5.0");
        assert!(header(&app, 200).contains("5 agents · $0.00  "));
        app.apply_run_update(&used("codex", (900, 0), None));
        let h = header(&app, 200);
        assert!(h.contains(" · $0.00 excl. Codex · 900 tok  "), "{h}");
    }

    #[test]
    fn an_antigravity_run_that_ends_says_its_usage_isnt_reported() {
        let mut app = mixed_team("budget_usd = 5.0");
        assert_eq!(card(&app, "antigravity").len(), 2, "it hasn't run");
        app.apply_run_update(&ended("antigravity", None));
        assert_eq!(card(&app, "antigravity")[2], "usage not reported");
        let h = header(&app, 200);
        assert!(h.contains(" · $0.00 excl. Antigravity  "), "{h}");
    }

    #[test]
    fn the_header_names_harnesses_in_the_same_order_whichever_ran_first() {
        for order in [["codex", "gemini"], ["gemini", "codex"]] {
            let mut app = mixed_team("");
            app.apply_run_update(&used("claude", (0, 0), Some(1.0)));
            for agent in order {
                app.apply_run_update(&used(agent, (500, 0), None));
            }
            let h = header(&app, 200);
            assert!(h.contains("$1.00 excl. Codex, Gemini · 1.0k tok  "), "{h}");
        }
    }

    #[test]
    fn a_narrow_header_drops_its_key_hints_before_what_the_dollars_leave_out() {
        let mut app = mixed_team("budget_usd = 5.0");
        app.apply_run_update(&used("codex", (900, 0), None));
        app.apply_run_update(&used("gemini", (100, 0), None));
        let spend = "$0.00 excl. Codex, Gemini · 1.0k tok";
        let wide = header(&app, 200);
        assert!(wide.contains(spend) && wide.contains("[?] help"), "{wide}");
        let end = wide[..wide.find(spend).unwrap() + spend.len()]
            .chars()
            .count();
        let narrow = header(&app, end as u16);
        assert!(narrow.ends_with(spend), "{narrow}");
        assert!(!narrow.contains("[?]"), "{narrow}");
    }

    #[test]
    fn an_opencode_run_reported_as_free_is_not_unpriced() {
        let mut app = mixed_team("budget_usd = 5.0");
        app.apply_run_update(&used("opencode", (800, 200), Some(0.0)));
        app.apply_run_update(&ended("opencode", Some(0.0)));
        assert_eq!(card(&app, "opencode")[2], "800 in · 200 out · $0.00");
        assert!(header(&app, 200).contains(" · $0.00 · 1.0k tok  "));
    }

    #[test]
    fn a_claude_run_cancelled_before_its_cost_leaves_the_total_as_it_was() {
        let mut app = mixed_team("");
        app.apply_run_update(&used("claude", (1_000, 0), Some(0.4)));
        app.apply_run_update(&ended("claude", None));
        assert!(header(&app, 200).contains(" · $0.40 · 1.0k tok  "));
    }

    #[test]
    fn the_cost_warns_near_the_budget_and_over_it() {
        let p = palette(&App::from_config(&StudioConfig::default()));
        assert_eq!(cost_color(9.0, None, &p), p.dim);
        assert_eq!(cost_color(7.9, Some(10.0), &p), p.dim);
        assert_eq!(cost_color(8.0, Some(10.0), &p), Color::Yellow);
        assert_ne!(cost_color(10.0, Some(10.0), &p), Color::Yellow);
        assert_ne!(cost_color(10.0, Some(10.0), &p), p.dim);
    }

    #[test]
    fn every_station_has_its_label() {
        for (station, label) in [
            (Station::Whiteboard, "whiteboard"),
            (Station::DevDesk, "desk"),
            (Station::ServerRack, "servers"),
            (Station::ApprovalGate, "gate"),
            (Station::Lounge, "lounge"),
        ] {
            assert_eq!(station_label(station), label);
        }
    }

    #[test]
    fn the_card_shows_the_checkout_the_usage_and_how_the_last_run_ended() {
        let mut app = inspected_team();
        app.info[0].branch = Some("login".into());
        app.info[0].worktree = Some("/w/sora".into());
        app.apply_run_update(&used("sora", (1_500, 20), Some(0.5)));
        let card = |app: &App| -> Vec<String> {
            let lines = agent_card(app, 0, &palette(app));
            lines.iter().map(row_text).collect()
        };
        let lines = card(&app);
        assert_eq!(lines[0], "Sora · dev · claude");
        assert_eq!(lines[2], "branch login · worktree /w/sora");
        assert_eq!(lines[3], "1.5k in · 20 out · $0.50");
        assert_eq!(lines[4], "✓ Parser shipped");

        let work = |app: &App| card(app).pop().unwrap();
        let ended = |app: &mut App, ok, cancelled, exit_code| {
            let rec = app.info[0].last_run.as_mut().unwrap();
            (rec.ok, rec.cancelled, rec.exit_code) = (ok, cancelled, exit_code);
        };
        ended(&mut app, false, false, Some(2));
        assert_eq!(work(&app), "✗ last run failed (exit 2)");
        ended(&mut app, false, false, None);
        assert_eq!(work(&app), "✗ last run failed");
        ended(&mut app, false, true, None);
        assert_eq!(work(&app), "■ last run cancelled");
        app.run_status = vec![(true, 0)];
        assert_eq!(work(&app), "▶ running");
        app.run_status = vec![(true, 2)];
        assert_eq!(work(&app), "▶ running (+2 queued)");
    }

    #[test]
    fn wrapped_rows_fit_and_lose_no_word() {
        let mut seed = 7_u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        for _ in 0..2_000 {
            let text: String = (0..next(40))
                .map(|_| ['a', 'b', ' ', '語'][next(4) as usize])
                .collect();
            let width = 2 + next(12) as usize;
            let rows = wrap_words(&text, width);
            assert!(rows.iter().all(|r| r.width() <= width), "{text:?} {rows:?}");
            let letters = |s: &str| s.replace(' ', "");
            assert_eq!(letters(&rows.concat()), letters(&text));
        }
    }

    #[test]
    fn a_long_output_line_wraps_to_the_window() {
        let mut app = App::from_config(&StudioConfig::default());
        let words: Vec<String> = (0..60).map(|k| format!("word{k}")).collect();
        app.info[0].output = [words.join(" "), "the last line".into()].into();
        app.open_output_for(0);
        let shown = screen(&app, &mut renderer(), 80, 36);
        for word in words.iter().map(String::as_str).chain(["the last line"]) {
            assert!(shown.contains(word), "{word}: {shown}");
        }
    }

    #[test]
    fn wrapped_output_keeps_its_indent_and_a_short_line_its_spaces() {
        assert_eq!(wrap_indented("a   b", 5), ["a   b"]);
        assert_eq!(
            wrap_indented("  - one two three", 9),
            ["  - one", "  two", "  three"]
        );
        // An indent wider than the window leaves room for the words.
        assert_eq!(wrap_indented("        ab cd", 4), ["  ab", "  cd"]);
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
            for (night, zoom) in [
                (false, None),
                (true, None),
                (false, Some(Zoom::Office)),
                (false, Some(Zoom::Log)),
            ] {
                app.midnight_mode = night;
                app.zoom = zoom;
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &app, &mut r)).unwrap();
                app.on_tick();
            }
        }
    }

    #[test]
    fn the_header_counts_a_codex_turns_cached_tokens_once() {
        use crate::config::Harness;
        use crate::dispatch::{StreamItem, parse_stream_line};

        let line = r#"{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":50}}"#;
        let Some(StreamItem::Usage(usage)) = parse_stream_line(Harness::Codex, line) else {
            panic!("the turn says what it used");
        };
        let mut app = App::from_config(&StudioConfig::default());
        let agent = "mina".into();
        app.apply_run_update(&RunUpdate::Usage { agent, usage });
        let shown = screen(&app, &mut renderer(), 160, 48);
        assert!(shown.contains("1.1k tok"), "{shown}");
    }

    #[test]
    fn usage_meters_bubbles_hit_targets_and_modals_render_cleanly() {
        use crate::diff::{DiffLine, DiffLineKind, DiffResult};

        let mut app = App::from_config(&StudioConfig::default());
        app.apply_run_update(&RunUpdate::Output {
            agent: "mina".into(),
            line: "[tool] Bash: cargo test".into(),
        });
        app.apply_run_update(&used("mina", (12_000, 3_000), Some(0.42)));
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
            (200, 56, None),
            (130, 40, None),
            (90, 48, None),
            (70, 20, None),
            (100, 26, None),
            (100, 26, Some(Zoom::Office)),
        ] {
            app.zoom = zoom;
            for night in [false, true] {
                app.midnight_mode = night;
                let mut r = IsometricStudioRenderer::from_config(&StudioConfig::default());
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &app, &mut r)).unwrap();
                let theme = if night { "night" } else { "day" };
                std::fs::write(
                    dir.join(format!(
                        "tui-{w}x{h}{}-{theme}.html",
                        if zoom.is_some() { "-zoom" } else { "" }
                    )),
                    buffer_html(term.backend().buffer()),
                )
                .unwrap();
            }
        }
    }
}
