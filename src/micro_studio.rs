//! Responsive native terminal-scale isometric pixel-art diorama renderer.
//!
//! Fits the Hakoniwa studio to any viewport size without an artificial ceiling, selects an
//! integer pixel scale tier (`1×`, `2×`, or `3×`) with progressive detail so pixel art never blurs,
//! and resolves floating agent badge collisions cleanly inside the canvas bounds.

use std::ops::RangeInclusive;

use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption},
    layout::Rect,
    style::{Color, Modifier, Style},
};

use crate::{
    config::{AgentStyle, WorkProp},
    studio_renderer::{AnimState, Facing, IsometricAgent},
};

pub type Rgb = [u8; 3];

/// Constrained integer pixel scale tier selected monotonically from room radius `rx`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PixelScale {
    Scale1,
    Scale2,
    Scale3,
}

impl PixelScale {
    pub fn from_rx(rx: f32) -> Self {
        if rx < 56.0 {
            Self::Scale1
        } else if rx < 98.0 {
            Self::Scale2
        } else {
            Self::Scale3
        }
    }

    #[inline]
    pub fn factor(self) -> i32 {
        match self {
            Self::Scale1 => 1,
            Self::Scale2 => 2,
            Self::Scale3 => 3,
        }
    }
}

/// Pure RGB pixel canvas sized `w` columns by `h` halfblock pixels (`h = area.height * 2`).
pub struct PixelGrid {
    pub w: i32,
    pub h: i32,
    pub pixels: Vec<Rgb>,
}

impl PixelGrid {
    pub fn new(w: i32, h: i32, fill: Rgb) -> Self {
        let len = (w.max(0) * h.max(0)) as usize;
        Self {
            w: w.max(0),
            h: h.max(0),
            pixels: vec![fill; len],
        }
    }

    #[inline]
    pub fn set(&mut self, x: i32, y: i32, c: Rgb) {
        if x >= 0 && x < self.w && y >= 0 && y < self.h {
            self.pixels[(y * self.w + x) as usize] = c;
        }
    }

    #[inline]
    pub fn get(&self, x: i32, y: i32) -> Rgb {
        if x >= 0 && x < self.w && y >= 0 && y < self.h {
            self.pixels[(y * self.w + x) as usize]
        } else {
            [0, 0, 0]
        }
    }

    pub fn blend(&mut self, x: i32, y: i32, c: Rgb, alpha: f32) {
        if x >= 0 && x < self.w && y >= 0 && y < self.h {
            let idx = (y * self.w + x) as usize;
            let dst = self.pixels[idx];
            let a = alpha.clamp(0.0, 1.0);
            self.pixels[idx] = [
                (dst[0] as f32 * (1.0 - a) + c[0] as f32 * a) as u8,
                (dst[1] as f32 * (1.0 - a) + c[1] as f32 * a) as u8,
                (dst[2] as f32 * (1.0 - a) + c[2] as f32 * a) as u8,
            ];
        }
    }

    pub fn add_light(&mut self, cx: i32, cy: i32, radius: f32, tint: Rgb, strength: f32) {
        let r = radius.ceil() as i32;
        for y in (cy - r).max(0)..=(cy + r).min(self.h - 1) {
            for x in (cx - r * 2).max(0)..=(cx + r * 2).min(self.w - 1) {
                let dx = (x - cx) as f32 * 0.65;
                let dy = (y - cy) as f32;
                let d = (dx * dx + dy * dy).sqrt();
                if d < radius {
                    let falloff = (1.0 - d / radius).powi(2) * strength;
                    let idx = (y * self.w + x) as usize;
                    let p = self.pixels[idx];
                    self.pixels[idx] = [
                        (p[0] as f32 + tint[0] as f32 * falloff).min(255.0) as u8,
                        (p[1] as f32 + tint[1] as f32 * falloff).min(255.0) as u8,
                        (p[2] as f32 + tint[2] as f32 * falloff).min(255.0) as u8,
                    ];
                }
            }
        }
    }

    pub fn rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, c: Rgb) {
        let x_start = x0.max(0);
        let y_start = y0.max(0);
        let x_end = (x0 + w).min(self.w);
        let y_end = (y0 + h).min(self.h);
        for y in y_start..y_end {
            for x in x_start..x_end {
                self.pixels[(y * self.w + x) as usize] = c;
            }
        }
    }

    /// Draws an integer-scaled sprite block `(dx, dy, w, h) * s` anchored at `(ax, ay)`.
    #[inline]
    #[allow(clippy::too_many_arguments)] // anchor, offset, size, scale and colour all vary per call
    pub fn sprite_rect(
        &mut self,
        ax: i32,
        ay: i32,
        dx: i32,
        dy: i32,
        w: i32,
        h: i32,
        s: i32,
        c: Rgb,
    ) {
        self.rect(ax + dx * s, ay + dy * s, w * s, h * s, c);
    }
}

/// Isometric room geometry computed purely from the target pixel dimensions without an upper cap.
#[derive(Clone, Copy, Debug)]
pub struct IsoRoom {
    pub cx: i32,
    pub top_y: i32,
    pub rx: f32,
    pub ry: f32,
    pub wall_h: i32,
    pub rim_h: i32,
    pub scale: PixelScale,
}

impl IsoRoom {
    pub fn fit(w: i32, h: i32) -> Self {
        const RY_RATIO: f32 = 0.42;
        const WALL_RATIO: f32 = 0.68;
        const HEIGHT_FACTOR: f32 = 2.0 * RY_RATIO + RY_RATIO * WALL_RATIO; // ~1.1256

        let est_rx = ((w - 4).max(12) as f32 * 0.46)
            .min(((h - 8).max(12) as f32) / HEIGHT_FACTOR)
            .max(10.0);
        let est_s = PixelScale::from_rx(est_rx).factor();
        let margin_y = 6 + est_s * 2;

        let max_rx_by_w = (w - 4).max(10) as f32 * 0.46;
        let max_rx_by_h = ((h - margin_y).max(10) as f32) / HEIGHT_FACTOR;
        let rx = max_rx_by_w.min(max_rx_by_h).max(10.0);

        let scale = PixelScale::from_rx(rx);
        let s = scale.factor();
        let rim_h = (2 * s).clamp(2, 6);
        let ry = (rx * RY_RATIO).max(5.0);
        let wall_h = (ry * WALL_RATIO).round().max(6.0) as i32;
        let total_h = wall_h + (ry * 2.0).round() as i32 + rim_h + 1;
        let top_y = ((h - total_h) / 2 + wall_h).max(wall_h + 1);

        Self {
            cx: w / 2,
            top_y,
            rx,
            ry,
            wall_h,
            rim_h,
            scale,
        }
    }

    /// Projects normalized room coordinates `u, v ∈ [0, 1]` and height `z` (in pixels) to `(x, y)`.
    #[inline]
    pub fn project(&self, u: f32, v: f32, z: f32) -> (i32, i32) {
        let x = self.cx as f32 + (u - v) * self.rx;
        let y = self.top_y as f32 + (u + v) * self.ry - z;
        (x.round() as i32, y.round() as i32)
    }

    /// Inverse floor projection `(z = 0)` -> `(u, v)`.
    #[inline]
    pub fn unproject_floor(&self, x: i32, y: i32) -> (f32, f32) {
        let nx = (x - self.cx) as f32 / self.rx;
        let ny = (y - self.top_y) as f32 / self.ry;
        let u = 0.5 * (ny + nx);
        let v = 0.5 * (ny - nx);
        (u, v)
    }
}

/// Raw anchor produced by sprite rendering before viewport-aware label formatting & de-overlap.
#[derive(Clone, Debug)]
pub struct BadgeAnchor {
    pub center_col: i32,
    pub head_row: i32,
    pub name: String,
    pub icon: &'static str,
    pub fg: Color,
    pub bg: Color,
}

/// Resolved terminal-cell badge guaranteed to fit inside `area` without overlapping peers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FloatingBadge {
    pub start_col: i32,
    pub row: i32,
    pub label: String,
    pub fg: Color,
    pub bg: Color,
}

/// What moves or changes in the room from one frame to the next, apart from the agents.
#[derive(Clone, Copy)]
struct Moment {
    tick: usize,
    has_approval: bool,
}

/// Draws one piece of furniture.
type Drawing = fn(&mut PixelGrid, &IsoRoom, Moment);

/// The furniture, each with its depth in the room (`u + v`): what is deeper is drawn first.
const FURNITURE: [(f32, Drawing); 8] = [
    (0.66, draw_whiteboard),
    (0.96, draw_monstera),
    (0.48, draw_dev_desk),
    (0.64, draw_server),
    (0.94, draw_bookshelf),
    (1.12, draw_coffee_bar),
    (1.30, draw_sofa),
    (1.50, draw_torii_gate),
];

enum Prop<'a> {
    Furniture(Drawing),
    Agent(&'a IsometricAgent),
}

/// Pure core: builds the halfblock RGB pixel canvas and resolved floating badges as plain data.
pub fn build_scene(
    pw: i32,
    ph: i32,
    agents: &[IsometricAgent],
    tick: usize,
    midnight_mode: bool,
    has_approval: bool,
) -> (PixelGrid, Vec<FloatingBadge>) {
    let bg_void = if midnight_mode {
        [13, 17, 28]
    } else {
        [18, 21, 33]
    };
    let mut grid = PixelGrid::new(pw, ph, bg_void);
    if pw < 4 || ph < 8 {
        return (grid, Vec::new());
    }

    let room = IsoRoom::fit(pw, ph);
    let now = Moment { tick, has_approval };
    draw_ambient_backdrop(&mut grid, &room, tick, midnight_mode);
    draw_walls(&mut grid, &room, tick);
    draw_floor(&mut grid, &room);
    draw_base_rim(&mut grid, &room);
    draw_light_pools(&mut grid, &room, now);
    let anchors = draw_props(&mut grid, &room, agents, now);
    (grid, resolve_badge_layout(anchors, pw, ph / 2))
}

/// Draws the furniture and the agents from the back of the room to the front, and returns
/// the agents' badge anchors.
fn draw_props(
    grid: &mut PixelGrid,
    room: &IsoRoom,
    agents: &[IsometricAgent],
    now: Moment,
) -> Vec<BadgeAnchor> {
    let furniture = FURNITURE.map(|(depth, draw)| (depth, Prop::Furniture(draw)));
    let mut props: Vec<(f32, Prop)> = furniture.into_iter().collect();
    props.extend(agents.iter().map(|agent| {
        let (u, v) = agent_uv(agent);
        (u + v, Prop::Agent(agent))
    }));
    props.sort_by(|(a, _), (b, _)| a.total_cmp(b));

    let mut anchors = Vec::with_capacity(agents.len());
    for (_, prop) in props {
        match prop {
            Prop::Furniture(draw) => draw(grid, room, now),
            Prop::Agent(agent) => anchors.push(draw_agent(grid, room, agent, now.tick)),
        }
    }
    anchors
}

/// Thin shell: renders the pure scene onto a Ratatui terminal `Buffer`.
pub fn render_micro_studio(
    buf: &mut Buffer,
    area: Rect,
    agents: &[IsometricAgent],
    tick: usize,
    midnight_mode: bool,
    has_approval: bool,
) {
    if area.width < 4 || area.height < 4 {
        return;
    }

    let (grid, badges) = build_scene(
        area.width as i32,
        area.height as i32 * 2,
        agents,
        tick,
        midnight_mode,
        has_approval,
    );
    blit_halfblocks_to_buffer(&grid, buf, area);
    overlay_badges(buf, area, &badges);
}

/// Pure badge layout solver: adapts label density (`Full` / `Initial+Icon` / `Icon`) to canvas
/// width, clamps strictly inside `[0, area_w) × [0, area_h)`, and resolves same-row overlaps.
pub fn resolve_badge_layout(
    mut anchors: Vec<BadgeAnchor>,
    area_w: i32,
    area_h: i32,
) -> Vec<FloatingBadge> {
    if area_w <= 0 || area_h <= 0 {
        return Vec::new();
    }
    anchors.sort_by_key(|a| (a.head_row, a.center_col));
    let mut placed: Vec<FloatingBadge> = Vec::with_capacity(anchors.len());
    for anchor in anchors {
        let badge = place_badge(anchor, &placed, area_w, area_h);
        placed.push(badge);
    }
    placed
}

/// Puts a badge above its agent's head, or as near to there as the `placed` ones leave room.
fn place_badge(
    anchor: BadgeAnchor,
    placed: &[FloatingBadge],
    area_w: i32,
    area_h: i32,
) -> FloatingBadge {
    let label = format_badge_label(&anchor.name, anchor.icon, area_w);
    let len = (label.chars().count() as i32).min(area_w);
    let max_col = (area_w - len).max(0);
    let ideal = (
        anchor.head_row.clamp(0, area_h - 1),
        (anchor.center_col - len / 2).clamp(0, max_col),
    );
    // Keep at least a 1-cell gap when canvas width permits, else 0-cell strict non-overlap
    let pad = i32::from(area_w >= 40);
    let (row, start_col) = badge_spots(ideal, max_col, area_h)
        .find(|&(row, col)| !placed.iter().any(|p| overlaps(p, row, col, len, pad)))
        .unwrap_or(ideal);
    FloatingBadge {
        start_col,
        row,
        label: label.chars().take(len as usize).collect(),
        fg: anchor.fg,
        bg: anchor.bg,
    }
}

/// Where to try a badge, best first, as `(row, column)`: up to ±5 cells beside its ideal
/// spot, then on nearby rows (upward above the head before downward).
fn badge_spots(
    (row, col): (i32, i32),
    max_col: i32,
    area_h: i32,
) -> impl Iterator<Item = (i32, i32)> {
    let beside = [0, -1, 1, -2, 2, -3, 3, -4, 4, -5, 5].map(|nudge| (row, nudge));
    let nearby = (1..area_h)
        .flat_map(move |dist| [row - dist, row + dist])
        .filter(move |r| (0..area_h).contains(r))
        .flat_map(|r| [0, -2, 2, -4, 4].map(|nudge| (r, nudge)));
    beside
        .into_iter()
        .chain(nearby)
        .map(move |(r, nudge)| (r, (col + nudge).clamp(0, max_col)))
}

/// Whether a label of `len` cells at `row`, `col` would come within `pad` cells of `badge`.
fn overlaps(badge: &FloatingBadge, row: i32, col: i32, len: i32, pad: i32) -> bool {
    let badge_end = badge.start_col + badge.label.chars().count() as i32;
    badge.row == row && col < badge_end + pad && col + len + pad > badge.start_col
}

fn format_badge_label(name: &str, icon: &str, area_w: i32) -> String {
    if area_w >= 64 {
        format!("{name} {icon}")
    } else if area_w >= 32 {
        let initial = name.chars().next().unwrap_or('•');
        format!("{initial} {icon}")
    } else {
        icon.to_string()
    }
}

/// Where an agent stands in this room, straight from its room tile position.
///
/// This room's furniture sits in other places than the tile room's, so the map is a fit
/// through the stations of both rather than a plain `tile / 7`.
pub(crate) fn agent_uv(agent: &IsometricAgent) -> (f32, f32) {
    let (i, j) = agent.pos;
    let u = -0.0792 + 0.0957 * i + 0.0853 * j;
    let v = 0.3873 - 0.0819 * i + 0.1136 * j;
    (u.clamp(0.11, 0.88), v.clamp(0.14, 0.88))
}

fn draw_ambient_backdrop(grid: &mut PixelGrid, room: &IsoRoom, tick: usize, midnight: bool) {
    let s = room.scale.factor();
    let stars = [
        (7, 6),
        (18, 12),
        (88, 7),
        (93, 19),
        (10, 82),
        (87, 86),
        (95, 64),
        (5, 48),
        (26, 91),
        (76, 92),
    ];
    for (i, &(px, py)) in stars.iter().enumerate() {
        let x = (px * grid.w) / 100;
        let y = (py * grid.h) / 100;
        let pulse = ((tick / 6 + i * 3) % 8) as i32;
        let bright = if pulse == 0 { 98 } else { 48 };
        let c = if midnight {
            [bright / 2, bright, bright + 30]
        } else {
            [bright, bright - 8, bright + 24]
        };
        draw_star(grid, x, y, c, s >= 3 && pulse == 0);
    }
}

fn draw_star(grid: &mut PixelGrid, x: i32, y: i32, c: Rgb, glimmer: bool) {
    grid.set(x, y, c);
    if glimmer {
        // Subtle 4-point star glimmer on ultrawide Scale3 canvases
        let dim = [c[0] / 2, c[1] / 2, c[2] / 2];
        grid.set(x - 1, y, dim);
        grid.set(x + 1, y, dim);
        grid.set(x, y - 1, dim);
        grid.set(x, y + 1, dim);
    }
}

/// How the back walls divide by height, in pixels.
struct WallBands {
    h: i32,
    wainscot: i32,
    beam: i32,
}

impl WallBands {
    fn of(room: &IsoRoom) -> Self {
        let s = room.scale.factor();
        Self {
            h: room.wall_h,
            wainscot: (room.wall_h / 3).max(2 * s),
            beam: s.clamp(1, 2),
        }
    }
}

struct WallPaint {
    beam: Rgb,
    groove: Rgb,
    panel: Rgb,
    plaster: Rgb,
}

const LEFT_WALL: WallPaint = WallPaint {
    beam: [92, 62, 42],
    groove: [98, 65, 42],
    panel: [118, 80, 54],
    plaster: [226, 209, 181],
};

/// Darker than the left one: the light comes from the left.
const RIGHT_WALL: WallPaint = WallPaint {
    beam: [78, 52, 35],
    groove: [86, 57, 38],
    panel: [104, 70, 46],
    plaster: [206, 189, 162],
};

impl WallPaint {
    fn at(&self, z: i32, bands: &WallBands, in_groove: bool) -> Rgb {
        if z > bands.h - bands.beam {
            self.beam
        } else if z > bands.wainscot {
            self.plaster
        } else if in_groove {
            self.groove
        } else {
            self.panel
        }
    }
}

/// Points along an edge of the room, enough to leave no gap between two.
fn edge_steps(room: &IsoRoom) -> i32 {
    (room.rx.ceil() as i32 * 2).max(24)
}

fn draw_walls(grid: &mut PixelGrid, room: &IsoRoom, tick: usize) {
    let bands = WallBands::of(room);
    draw_wall(grid, room, &bands, &LEFT_WALL, |t| (0.0, t));
    draw_wall(grid, room, &bands, &RIGHT_WALL, |t| (t, 0.0));

    // Center cedar corner pillar (u=0, v=0)
    let s = room.scale.factor();
    let (cx, cy) = room.project(0.0, 0.0, 0.0);
    grid.rect(cx - s / 2, cy - bands.h, s, bands.h + 1, [88, 58, 39]);

    draw_window(grid, room, &bands, tick);
    draw_string_lights(grid, room, tick);
}

/// Draws one back wall; `along` gives the room coordinates of a point `t ∈ [0, 1]` of its foot.
fn draw_wall(
    grid: &mut PixelGrid,
    room: &IsoRoom,
    bands: &WallBands,
    paint: &WallPaint,
    along: fn(f32) -> (f32, f32),
) {
    let steps = edge_steps(room);
    let panels = (10 + room.scale.factor() * 4) as f32;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let (u, v) = along(t);
        let (bx, by) = room.project(u, v, 0.0);
        let in_groove = (t * panels).fract() < 0.14;
        for z in 0..=bands.h {
            grid.set(bx, by - z, paint.at(z, bands, in_groove));
        }
    }
}

/// The Tokyo night window on the left-back wall (v in 0.16..0.54).
struct Window {
    z0: i32,
    z1: i32,
    beam: i32,
    s: i32,
}

/// A point of the window: `i` counts along the wall's foot, `v` is where that is in the
/// room, and `z` is the height.
#[derive(Clone, Copy)]
struct Pane {
    i: i32,
    v: f32,
    z: i32,
}

fn draw_window(grid: &mut PixelGrid, room: &IsoRoom, bands: &WallBands, tick: usize) {
    let s = room.scale.factor();
    let z0 = bands.wainscot + s;
    let window = Window {
        z0,
        z1: (bands.h - bands.beam - s).max(z0 + 3),
        beam: bands.beam,
        s,
    };
    let steps = edge_steps(room);
    let columns = (0..=steps).map(|i| (i, i as f32 / steps as f32));
    for (i, v) in columns.filter(|(_, v)| (0.16..=0.54).contains(v)) {
        let (bx, by) = room.project(0.0, v, 0.0);
        for z in window.z0..=window.z1 {
            grid.set(bx, by - z, window.color(Pane { i, v, z }, tick));
        }
    }
}

impl Window {
    fn color(&self, at: Pane, tick: usize) -> Rgb {
        if self.is_mullion(at.v) || self.is_rail(at.z) {
            [82, 54, 36]
        } else {
            self.view(at, tick)
        }
    }

    /// The upright parts of the frame.
    fn is_mullion(&self, v: f32) -> bool {
        !(0.175..=0.525).contains(&v)
            || (v - 0.35).abs() < 0.010
            || (self.s >= 3 && ((v - 0.26).abs() < 0.007 || (v - 0.44).abs() < 0.007))
    }

    /// The level parts of the frame.
    fn is_rail(&self, z: i32) -> bool {
        z < self.z0 + self.beam
            || z > self.z1 - self.beam
            || (self.s >= 3 && z == (self.z0 + self.z1) / 2)
    }

    /// Tokyo skyline + miniature red/white Tokyo Tower under a starry sky.
    fn view(&self, at: Pane, tick: usize) -> Rgb {
        let height = at.z - self.z0;
        let odd_floor = (height / self.s) % 2 == 1;
        if self.is_tower(at.v, height) {
            return tower_color(odd_floor);
        }
        if height <= self.building_height(at.v) {
            return building_color(odd_floor && (at.i / self.s) % 2 == 0);
        }
        if self.is_star(at, tick) {
            return [235, 242, 255];
        }
        self.sky(height)
    }

    fn span(&self) -> i32 {
        self.z1 - self.z0
    }

    fn is_tower(&self, v: f32, height: i32) -> bool {
        let half_width = 0.014 / (self.s as f32).sqrt();
        (v - 0.42).abs() < half_width && height <= self.span() * 3 / 4
    }

    fn building_height(&self, v: f32) -> i32 {
        let building = (v * 18.0).floor() as i32;
        (((building * 7 + 3).rem_euclid(5) + 2) * self.s).min(self.span() - 2 * self.s)
    }

    fn is_star(&self, at: Pane, tick: usize) -> bool {
        (at.i + at.z) % (11 * self.s) == 0 && !(tick / 8 + at.i as usize).is_multiple_of(4)
    }

    fn sky(&self, height: i32) -> Rgb {
        let t = height as f32 / self.span() as f32;
        [
            (20.0 + (1.0 - t) * 18.0) as u8,
            (28.0 + (1.0 - t) * 24.0) as u8,
            (58.0 + (1.0 - t) * 32.0) as u8,
        ]
    }
}

fn tower_color(white_band: bool) -> Rgb {
    if white_band {
        [245, 228, 210]
    } else {
        [235, 84, 76]
    }
}

fn building_color(lit_window: bool) -> Rgb {
    if lit_window {
        [245, 206, 118]
    } else {
        [30, 39, 64]
    }
}

/// Draped warm string lights (more bulbs at larger tiers).
fn draw_string_lights(grid: &mut PixelGrid, room: &IsoRoom, tick: usize) {
    let s = room.scale.factor();
    let bulbs = 6 + s * 2;
    for b in 1..bulbs {
        let t = b as f32 / bulbs as f32;
        let sag = ((t * std::f32::consts::PI * 3.0).sin().abs() * (1.4 * s as f32)) as i32;
        let pulse = (tick / 5 + b as usize).is_multiple_of(4) as u8 * 25;
        let color = [255, 218 + pulse, 135];
        let size = (s - 1).clamp(1, 2);
        for (u, v) in [(0.0, t), (t, 0.0)] {
            let (x, y) = room.project(u, v, (room.wall_h - 2 * s - sag) as f32);
            grid.rect(x, y, size, size, color);
            grid.blend(x, y + size, [255, 196, 110], 0.35);
        }
    }
}

/// The wood floor, with the woven rug in the Coffee Lounge.
fn draw_floor(grid: &mut PixelGrid, room: &IsoRoom) {
    let s = room.scale.factor();
    let (_, top_y) = room.project(0.0, 0.0, 0.0);
    let (_, bot_y) = room.project(1.0, 1.0, 0.0);
    let (left_x, _) = room.project(0.0, 1.0, 0.0);
    let (right_x, _) = room.project(1.0, 0.0, 0.0);
    for y in top_y..=bot_y {
        for x in left_x..=right_x {
            let (u, v) = room.unproject_floor(x, y);
            if within(0.0..=1.0, 0.0..=1.0, u, v) {
                // Subtle oak wood-grain highlight fleck on Scale3
                let fleck = s >= 3 && (x + y * 3) % 13 == 0;
                grid.set(x, y, floor_color(u, v, s, fleck));
            }
        }
    }
}

fn within(us: RangeInclusive<f32>, vs: RangeInclusive<f32>, u: f32, v: f32) -> bool {
    us.contains(&u) && vs.contains(&v)
}

fn floor_color(u: f32, v: f32, s: i32, fleck: bool) -> Rgb {
    if within(0.16..=0.46, 0.62..=0.92, u, v) {
        rug_color(u, v, s)
    } else {
        plank_color(u, v, s, fleck)
    }
}

fn rug_color(u: f32, v: f32, s: i32) -> Rgb {
    let threads = 18.0 + s as f32 * 6.0;
    if !within(0.185..=0.435, 0.645..=0.895, u, v) {
        [216, 184, 142]
    } else if ((u * threads) as i32 + (v * threads) as i32) % 2 == 0 {
        [176, 86, 68]
    } else {
        [154, 72, 58]
    }
}

fn plank_color(u: f32, v: f32, s: i32, fleck: bool) -> Rgb {
    const WOOD: [Rgb; 3] = [[152, 105, 68], [142, 97, 62], [162, 113, 74]];
    // More, narrower planks at larger tiers: 10, 14 or 18.
    let planks = v * (6 + 4 * s) as f32;
    let plank = planks.floor() as i32;
    let joint = (u * 5.0 + (plank % 2) as f32 * 0.5).fract();
    if planks.fract() < 0.10 || joint < 0.035 {
        return [108, 72, 46];
    }
    let [r, g, b] = WOOD[plank.rem_euclid(3) as usize];
    if fleck {
        [r + 10, g + 7, b + 5]
    } else {
        [r, g, b]
    }
}

/// 3D floating diorama cedar base rim + contact shadow.
fn draw_base_rim(grid: &mut PixelGrid, room: &IsoRoom) {
    let steps = edge_steps(room);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        for (u, v, color) in [(t, 1.0, [96, 63, 41]), (1.0, t, [76, 49, 32])] {
            let (x, y) = room.project(u, v, 0.0);
            for d in 1..=room.rim_h {
                grid.set(x, y + d, color);
            }
            grid.blend(x, y + room.rim_h + 1, [6, 8, 14], 0.55);
        }
    }
}

/// Warm & cool ambient floor lighting pools; the gate's pulses while an approval waits.
fn draw_light_pools(grid: &mut PixelGrid, room: &IsoRoom, now: Moment) {
    let gate_strength = if now.has_approval {
        0.24 + ((now.tick as f32 * 0.25).sin() * 0.06)
    } else {
        0.16
    };
    let pools = [
        (0.14, 0.35, 0.42, [90, 140, 230], 0.16),
        (0.28, 0.24, 0.50, [255, 195, 110], 0.20),
        (0.78, 0.72, 0.44, [255, 176, 84], gate_strength),
    ];
    for (u, v, radius, tint, strength) in pools {
        let (x, y) = room.project(u, v, 0.0);
        grid.add_light(x, y, room.ry * radius, tint, strength);
    }
}

/// The whiteboard's lowest and highest pixel on the wall.
fn whiteboard_span(room: &IsoRoom) -> (i32, i32) {
    let s = room.scale.factor();
    let z_bot = (room.wall_h / 3).max(2 * s);
    (z_bot, (room.wall_h - 2 * s).max(z_bot + 4 * s))
}

fn draw_whiteboard(grid: &mut PixelGrid, room: &IsoRoom, _: Moment) {
    let s = room.scale.factor();
    let (z_bot, z_top) = whiteboard_span(room);
    let steps = ((room.rx * 0.52).round() as i32).max(10);
    for i in 0..=steps {
        let v = 0.60 + (i as f32 / steps as f32) * 0.24;
        let (bx, by) = room.project(0.02, v, 0.0);
        let side = i < s || i > steps - s;
        for z in z_bot..=z_top {
            grid.set(bx, by - z, board_color(side, z - z_bot, z_top - z, s));
        }
    }
    draw_whiteboard_notes(grid, room);
}

/// The board, or its frame: `s` pixels wide, at its sides and wherever `above` the lowest
/// pixel or `below` the highest one is less than that.
fn board_color(side: bool, above: i32, below: i32, s: i32) -> Rgb {
    if side || above < s || below < s {
        [116, 76, 48]
    } else {
        [244, 246, 250]
    }
}

fn draw_whiteboard_notes(grid: &mut PixelGrid, room: &IsoRoom) {
    let s = room.scale.factor();
    let (z_bot, z_top) = whiteboard_span(room);
    let notes: &[(f32, f32, Rgb)] = &[
        (0.65, 0.72, [255, 134, 180]),
        (0.71, 0.58, [112, 198, 255]),
        (0.77, 0.72, [255, 216, 102]),
        (0.69, 0.32, [138, 232, 168]),
    ];
    let span = (z_top - z_bot).max(4) as f32;
    for &(v, z_frac, col) in notes {
        let z = z_bot as f32 + span * z_frac;
        let (nx, ny) = room.project(0.02, v, z);
        grid.rect(nx, ny, 2 * s, 2 * s, col);
        if s >= 2 {
            // Flowchart connector dot beside sticky note at Scale2+
            grid.rect(nx + 2 * s, ny + s, s, 1, [140, 152, 176]);
        }
    }
}

fn draw_monstera(grid: &mut PixelGrid, room: &IsoRoom, _: Moment) {
    let s = room.scale.factor();
    let (px, py) = room.project(0.08, 0.90, 0.0);
    grid.sprite_rect(px, py, -2, -3, 4, 3, s, [178, 96, 62]);
    grid.sprite_rect(px, py, -3, -4, 6, 1, s, [196, 110, 74]);
    let leaves = [
        (-3, -6, [52, 138, 78]),
        (-2, -8, [72, 168, 96]),
        (0, -9, [86, 188, 108]),
        (2, -7, [62, 154, 88]),
        (1, -5, [46, 122, 68]),
    ];
    for &(dx, dy, c) in &leaves {
        grid.sprite_rect(px, py, dx, dy, 2, 2, s, c);
    }
}

fn draw_dev_desk(grid: &mut PixelGrid, room: &IsoRoom, now: Moment) {
    let s = room.scale.factor();
    let (cx, cy) = room.project(0.25, 0.20, 0.0);
    grid.sprite_rect(cx, cy, -7, -1, 15, 2, s, [92, 62, 42]);
    grid.sprite_rect(cx, cy, -7, -5, 2, 5, s, [104, 70, 46]);
    grid.sprite_rect(cx, cy, 6, -5, 2, 5, s, [104, 70, 46]);
    grid.sprite_rect(cx, cy, -8, -7, 17, 3, s, [176, 122, 78]);
    grid.sprite_rect(cx, cy, -7, -8, 15, 1, s, [192, 136, 88]);
    if s >= 3 {
        // Fine 1px oak bevel highlight on tabletop
        grid.rect(cx - 7 * s, cy - 8 * s, 15 * s, 1, [214, 158, 106]);
    }

    // Dual dark-mode monitors + stands at Scale2+
    if s >= 2 {
        grid.sprite_rect(cx, cy, -4, -8, 1, 1, s, [54, 62, 82]);
        grid.sprite_rect(cx, cy, 2, -8, 1, 1, s, [54, 62, 82]);
        // Crisp mechanical keyboard keycap strip on tabletop
        grid.rect(cx - 4 * s, cy - 6 * s, 7 * s, s.max(1), [46, 52, 68]);
    }
    grid.sprite_rect(cx, cy, -6, -13, 5, 5, s, [30, 36, 52]);
    grid.sprite_rect(cx, cy, 0, -13, 5, 5, s, [30, 36, 52]);

    let scroll = (now.tick / 6) % 3;
    let code_cols = [[112, 198, 255], [138, 232, 168], [255, 134, 180]];
    for row in 0..3 {
        let c1 = code_cols[(row + scroll) % 3];
        let c2 = code_cols[(row + scroll + 1) % 3];
        grid.sprite_rect(cx, cy, -5, -12 + row as i32, 3, 1, s, c1);
        grid.sprite_rect(cx, cy, 1, -12 + row as i32, 3, 1, s, c2);
    }

    // Brass desk lamp
    grid.sprite_rect(cx, cy, 6, -9, 1, 1, s, [218, 172, 84]);
    grid.sprite_rect(cx, cy, 6, -10, 1, 1, s, [240, 198, 102]);
    grid.sprite_rect(cx, cy, 5, -10, 1, 1, s, [255, 232, 156]);
}

fn draw_server(grid: &mut PixelGrid, room: &IsoRoom, now: Moment) {
    let s = room.scale.factor();
    let (sx, sy) = room.project(0.60, 0.10, 0.0);
    grid.sprite_rect(sx, sy, -4, -14, 8, 14, s, [36, 42, 58]);
    grid.sprite_rect(sx, sy, -5, -14, 1, 14, s, [50, 58, 78]);
    grid.sprite_rect(sx, sy, -4, -15, 8, 1, s, [58, 66, 88]);
    for r in 0..4 {
        let dy_bay = -12 + r * 3;
        grid.sprite_rect(sx, sy, -3, dy_bay, 6, 2, s, [24, 28, 40]);
        let blink = (now.tick / 4 + r as usize) % 3;
        let led1 = if blink == 0 {
            [138, 232, 168]
        } else {
            [58, 148, 96]
        };
        let led2 = if blink == 1 {
            [112, 198, 255]
        } else {
            [255, 196, 92]
        };
        grid.sprite_rect(sx, sy, -2, dy_bay, 1, 1, s, led1);
        grid.sprite_rect(sx, sy, 0, dy_bay, 1, 1, s, led2);
        grid.sprite_rect(sx, sy, 2, dy_bay, 1, 1, s, [138, 232, 168]);
        if s >= 2 {
            // Extra secondary blade activity LEDs at Scale2+
            grid.rect(sx - 2 * s, sy + dy_bay * s + s, 1, 1, [112, 198, 255]);
            grid.rect(sx + s, sy + dy_bay * s + s, 1, 1, led1);
        }
    }
}

fn draw_bookshelf(grid: &mut PixelGrid, room: &IsoRoom, _: Moment) {
    let s = room.scale.factor();
    let (bx, by) = room.project(0.84, 0.11, 0.0);
    grid.sprite_rect(bx, by, -4, -11, 8, 11, s, [118, 78, 50]);
    if s >= 3 {
        grid.rect(bx - 4 * s, by - 11 * s, 8 * s, 1, [146, 98, 64]);
    }
    let books = [
        [224, 102, 102],
        [112, 182, 235],
        [238, 198, 102],
        [138, 212, 152],
    ];
    for (i, c) in books.iter().enumerate() {
        grid.sprite_rect(bx, by, -3 + (i as i32) * 2, -9, 1, 3, s, *c);
        grid.sprite_rect(bx, by, -3 + (i as i32) * 2, -5, 1, 3, s, books[(i + 2) % 4]);
    }
    grid.sprite_rect(bx, by, -1, -12, 3, 1, s, [82, 98, 116]);
    grid.sprite_rect(bx, by, -2, -14, 4, 2, s, [76, 172, 102]);
}

fn draw_coffee_bar(grid: &mut PixelGrid, room: &IsoRoom, now: Moment) {
    let s = room.scale.factor();
    let (cx, cy) = room.project(0.22, 0.82, 0.0);
    grid.sprite_rect(cx, cy, -5, -5, 11, 5, s, [122, 82, 54]);
    grid.sprite_rect(cx, cy, -6, -6, 13, 2, s, [168, 116, 76]);
    grid.sprite_rect(cx, cy, -4, -9, 4, 3, s, [186, 194, 208]);
    grid.sprite_rect(cx, cy, 2, -8, 2, 2, s, [245, 242, 235]);
    if s >= 2 {
        // Espresso portafilter handle detail at Scale2+
        grid.rect(cx - 2 * s, cy - 7 * s, s + 1, 1, [48, 52, 64]);
    }
    let steam_step = ((now.tick / 5) % 3) as i32;
    grid.blend(
        cx + (2 + (steam_step % 2)) * s,
        cy - (9 + steam_step) * s,
        [235, 240, 248],
        0.65,
    );
    if s >= 2 {
        grid.blend(
            cx + (3 - (steam_step % 2)) * s,
            cy - (10 + steam_step) * s,
            [235, 240, 248],
            0.45,
        );
    }
}

fn draw_sofa(grid: &mut PixelGrid, room: &IsoRoom, _: Moment) {
    let s = room.scale.factor();
    let (sx, sy) = room.project(0.40, 0.86, 0.0);
    grid.sprite_rect(sx, sy, -6, -4, 6, 2, s, [156, 104, 66]);
    grid.sprite_rect(sx, sy, 1, -5, 8, 5, s, [224, 206, 182]);
    grid.sprite_rect(sx, sy, 2, -7, 7, 2, s, [238, 222, 198]);
}

fn draw_torii_gate(grid: &mut PixelGrid, room: &IsoRoom, now: Moment) {
    let s = room.scale.factor();
    let (gx, gy) = room.project(0.78, 0.72, 0.0);
    grid.sprite_rect(gx, gy, -4, -9, 2, 9, s, [142, 88, 54]);
    grid.sprite_rect(gx, gy, 3, -9, 2, 9, s, [142, 88, 54]);
    grid.sprite_rect(gx, gy, -6, -11, 13, 2, s, [58, 44, 42]);
    grid.sprite_rect(gx, gy, -5, -8, 11, 1, s, [158, 98, 60]);
    grid.sprite_rect(gx, gy, 6, -4, 4, 4, s, [126, 82, 52]);
    let glow = if now.has_approval && (now.tick / 4).is_multiple_of(2) {
        [255, 236, 162]
    } else {
        [255, 204, 122]
    };
    grid.sprite_rect(gx, gy, 7, -7, 2, 3, s, glow);
}

/// The light of the floor ring and the badge of an agent being inspected.
const FOCUS_LIGHT: Rgb = [255, 231, 168];
/// The badge icon at each station, in the order of [`crate::config::Station`].
const STATION_ICONS: [&str; 5] = ["✎", "⌨", "⚡", "⚑", "☕"];
const SKIN: Rgb = [252, 220, 196];

/// How an agent is drawn in this frame, and where.
struct Pose<'a> {
    agent: &'a IsometricAgent,
    tick: usize,
    s: i32,
    /// The point on the floor between its feet, raised by its bobbing.
    x: i32,
    y: i32,
    facing_back: bool,
    /// The side it faces: -1 left, 1 right.
    dir: i32,
}

/// Draws an integer-scaled (`1×` / `2×` / `3×`) character sprite and returns its badge anchor.
fn draw_agent(
    grid: &mut PixelGrid,
    room: &IsoRoom,
    agent: &IsometricAgent,
    tick: usize,
) -> BadgeAnchor {
    let s = room.scale.factor();
    let (u, v) = agent_uv(agent);
    let (x, floor_y) = room.project(u, v, 0.0);
    if agent.focused {
        draw_focus_ring(grid, x, floor_y, s);
    }
    draw_shadow(grid, x, floor_y, s);

    let pose = Pose::new(agent, tick, s, x, floor_y);
    pose.draw_silhouette(grid);
    pose.draw_legs(grid);
    pose.draw_torso(grid);
    pose.draw_hair(grid);
    pose.draw_face(grid);
    pose.draw_extras(grid);

    let (fg, bg) = badge_colors(agent, tick);
    BadgeAnchor {
        center_col: x,
        head_row: (pose.y - 13 * s - 2).max(0) / 2,
        name: agent.name.clone(),
        icon: badge_icon(agent, tick),
        fg,
        bg,
    }
}

/// A light ring on the floor around the shadow of an agent being inspected: a short back
/// arc, the two ends, and a longer front arc.
fn draw_focus_ring(grid: &mut PixelGrid, x: i32, y: i32, s: i32) {
    for dx in (-3 * s)..=(3 * s) {
        grid.blend(x + dx, y - s - 1, FOCUS_LIGHT, 0.5);
    }
    for dx in (4 * s)..=(5 * s) {
        for dy in -s..=s {
            grid.blend(x + dx, y + dy, FOCUS_LIGHT, 0.55);
            grid.blend(x - dx, y + dy, FOCUS_LIGHT, 0.55);
        }
    }
    for dx in (-4 * s)..=(4 * s) {
        grid.blend(x + dx, y + s + 1, FOCUS_LIGHT, 0.6);
    }
}

/// Soft elliptical contact shadow scaled by `s`.
fn draw_shadow(grid: &mut PixelGrid, x: i32, y: i32, s: i32) {
    for dx in (-3 * s)..=(3 * s) {
        grid.blend(x + dx, y, [12, 14, 22], 0.45);
    }
    for dx in (-2 * s)..=(2 * s) {
        for dy in 1..=s {
            grid.blend(x + dx, y + dy, [12, 14, 22], 0.28);
        }
    }
}

/// How far up an agent bobs in this frame, in unscaled pixels: faster the busier it is.
fn bob(anim: AnimState, tick: usize) -> i32 {
    let ticks = match anim {
        AnimState::Walk => 2,
        AnimState::Work => 4,
        AnimState::Idle => 10,
    };
    ((tick / ticks) % 2) as i32
}

impl<'a> Pose<'a> {
    fn new(agent: &'a IsometricAgent, tick: usize, s: i32, x: i32, floor_y: i32) -> Self {
        let left = matches!(agent.facing, Facing::DownLeft | Facing::UpLeft);
        let back = matches!(agent.facing, Facing::UpLeft | Facing::UpRight);
        Self {
            agent,
            tick,
            s,
            x,
            y: floor_y - bob(agent.anim, tick) * s,
            facing_back: back && agent.anim == AnimState::Walk,
            dir: if left { -1 } else { 1 },
        }
    }

    /// Draws a block of the sprite, relative to the feet and in unscaled pixels.
    fn block(&self, grid: &mut PixelGrid, (dx, dy): (i32, i32), (w, h): (i32, i32), c: Rgb) {
        grid.sprite_rect(self.x, self.y, dx, dy, w, h, self.s, c);
    }

    /// Crisp dark silhouette backing.
    fn draw_silhouette(&self, grid: &mut PixelGrid) {
        const OUTLINE: Rgb = [22, 24, 36];
        self.block(grid, (-3, -13), (7, 6), OUTLINE);
        self.block(grid, (-4, -8), (9, 5), OUTLINE);
    }

    /// Legs & animated stride.
    fn draw_legs(&self, grid: &mut PixelGrid) {
        const PANTS: Rgb = [46, 54, 74];
        const SHOE: Rgb = [30, 32, 44];
        let stride = if self.agent.anim == AnimState::Walk {
            [-1, 0, 1, 0][(self.tick / 2) % 4]
        } else {
            0
        };
        for x in [-2 + stride, 1 - stride] {
            self.block(grid, (x, -3), (2, 2), PANTS);
            self.block(grid, (x, -1), (2, 1), SHOE);
        }
    }

    fn draw_torso(&self, grid: &mut PixelGrid) {
        let outfit_dark = self.agent.outfit.shaded();
        self.block(grid, (-3, -7), (7, 4), self.agent.outfit.0);
        self.block(grid, (-3, -7), (1, 4), outfit_dark);
        self.block(grid, (3, -7), (1, 4), outfit_dark);
        if self.facing_back {
            return;
        }
        if self.agent.open_cardigan {
            self.block(grid, (-1, -7), (3, 3), [246, 248, 252]);
        }
        if self.agent.prop == WorkProp::Headphones {
            let color = self.agent.prop.color();
            self.block(grid, (-2, -7), (1, 1), color);
            self.block(grid, (2, -7), (1, 1), color);
        }
    }

    /// The head, with its hair or cap.
    fn draw_hair(&self, grid: &mut PixelGrid) {
        let hair = self.agent.hair.0;
        let cap = self.agent.style == AgentStyle::Cap;
        let top = if cap {
            self.agent.outfit.shaded()
        } else {
            hair
        };
        self.block(grid, (-2, -12), (5, 5), SKIN);
        self.block(grid, (-3, -13), (7, 2), top);
        self.block(grid, (-3, -12), (1, 3), hair);
        self.block(grid, (3, -12), (1, 3), hair);
        if self.s >= 3 {
            // Subtle 1px hair sheen highlight on Scale3
            let [r, g, b] = hair;
            let sheen = [
                r.saturating_add(28),
                g.saturating_add(28),
                b.saturating_add(34),
            ];
            let (x, y) = (self.x - 2 * self.s, self.y - 13 * self.s);
            grid.rect(x, y, 3 * self.s, 1, sheen);
        }
        if cap {
            self.block(grid, (self.dir, -12), (3, 1), self.agent.outfit.0);
        }
    }

    /// The eyes, or from behind the back of the head.
    fn draw_face(&self, grid: &mut PixelGrid) {
        if self.facing_back {
            return self.block(grid, (-2, -12), (5, 4), self.agent.hair.0);
        }
        let blink = (self.tick + self.agent.x as usize).is_multiple_of(37);
        let eye_color = if blink { SKIN } else { [28, 30, 42] };
        // The near eye, then the one on the side it faces.
        let near = (self.dir - 1) / 2;
        let far = (near + 2 * self.dir).clamp(-2, 2);
        self.block(grid, (near, -10), (1, 1), eye_color);
        self.block(grid, (far, -10), (1, 1), eye_color);
        if self.agent.style == AgentStyle::Glasses && !blink {
            self.draw_glasses(grid, near, far);
        }
    }

    fn draw_glasses(&self, grid: &mut PixelGrid, near: i32, far: i32) {
        let s = self.s;
        self.block(grid, (near - self.dir, -10), (1, 1), [195, 232, 255]);
        if s >= 2 {
            // Fine 1px glasses bridge between eyes at Scale2+
            let bridge_x = self.x + ((near + far) * s) / 2;
            grid.rect(bridge_x, self.y - 10 * s, s, 1, [160, 206, 240]);
        }
    }

    /// The ponytail, and what it holds while it works.
    fn draw_extras(&self, grid: &mut PixelGrid) {
        let agent = self.agent;
        if agent.style == AgentStyle::Ponytail {
            self.block(grid, (-4 * self.dir, -12), (1, 3), agent.hair.0);
        }
        if agent.anim == AnimState::Work && agent.prop != WorkProp::None {
            let hand_dy = -6 + ((self.tick / 3) % 2) as i32;
            self.block(grid, (2 * self.dir, hand_dy), (2, 2), agent.prop.color());
        }
    }
}

/// An alerted agent's badge flashes: whether this frame shows the alert.
fn shows_alert(agent: &IsometricAgent, tick: usize) -> bool {
    agent.is_alert && (tick / 5).is_multiple_of(2)
}

fn badge_icon(agent: &IsometricAgent, tick: usize) -> &'static str {
    if shows_alert(agent, tick) {
        "!"
    } else if agent.anim == AnimState::Walk {
        "→"
    } else {
        STATION_ICONS[agent.station as usize]
    }
}

/// The badge's text and background colours.
fn badge_colors(agent: &IsometricAgent, tick: usize) -> (Color, Color) {
    if shows_alert(agent, tick) {
        (Color::Black, Color::LightRed)
    } else if agent.focused {
        let [r, g, b] = FOCUS_LIGHT;
        (Color::Black, Color::Rgb(r, g, b))
    } else {
        (agent.outfit.to_ratatui(), Color::Rgb(22, 26, 40))
    }
}

fn blit_halfblocks_to_buffer(grid: &PixelGrid, buf: &mut Buffer, area: Rect) {
    for row in 0..area.height {
        let py_top = (row as i32) * 2;
        let py_bot = py_top + 1;
        for col in 0..area.width {
            let px = col as i32;
            let top = grid.get(px, py_top);
            let bot = grid.get(px, py_bot);
            if let Some(cell) = buf.cell_mut((area.x + col, area.y + row)) {
                cell.set_diff_option(CellDiffOption::None);
                if top == bot {
                    cell.set_symbol(" ");
                    cell.set_bg(Color::Rgb(top[0], top[1], top[2]));
                } else {
                    cell.set_symbol("▀");
                    cell.set_fg(Color::Rgb(top[0], top[1], top[2]));
                    cell.set_bg(Color::Rgb(bot[0], bot[1], bot[2]));
                }
            }
        }
    }
}

fn overlay_badges(buf: &mut Buffer, area: Rect, badges: &[FloatingBadge]) {
    for badge in badges {
        let style = Style::default()
            .fg(badge.fg)
            .bg(badge.bg)
            .add_modifier(Modifier::BOLD);
        for (col, ch) in (badge.start_col..).zip(badge.label.chars()) {
            if let Some(cell) = cell_in(buf, area, col, badge.row) {
                cell.set_symbol(ch.encode_utf8(&mut [0u8; 4]));
                cell.set_style(style);
                cell.set_diff_option(CellDiffOption::None);
            }
        }
    }
}

/// The buffer's cell at `col`, `row` of `area`, if that is inside it.
fn cell_in(buf: &mut Buffer, area: Rect, col: i32, row: i32) -> Option<&mut Cell> {
    let col = u16::try_from(col).ok().filter(|c| *c < area.width)?;
    let row = u16::try_from(row).ok().filter(|r| *r < area.height)?;
    buf.cell_mut((area.x + col, area.y + row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Station;

    fn save_scaled_png(grid: &PixelGrid, scale: u32, path: &std::path::Path) {
        let mut img = image::RgbaImage::new(grid.w as u32 * scale, grid.h as u32 * scale);
        for y in 0..grid.h {
            for x in 0..grid.w {
                let [r, g, b] = grid.get(x, y);
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(
                            x as u32 * scale + dx,
                            y as u32 * scale + dy,
                            image::Rgba([r, g, b, 255]),
                        );
                    }
                }
            }
        }
        img.save(path).unwrap();
    }

    #[test]
    fn pixel_scale_is_monotonic() {
        let mut prev = PixelScale::Scale1;
        for rx_int in 8..=160 {
            let cur = PixelScale::from_rx(rx_int as f32);
            assert!(
                cur >= prev,
                "scale regressed at rx={rx_int}: {prev:?} -> {cur:?}"
            );
            prev = cur;
        }
        assert_eq!(PixelScale::from_rx(30.0), PixelScale::Scale1);
        assert_eq!(PixelScale::from_rx(64.0), PixelScale::Scale2);
        assert_eq!(PixelScale::from_rx(105.0), PixelScale::Scale3);
    }

    #[test]
    fn every_station_has_its_icon() {
        let mut agent = IsometricAgent::new("sora", "Sora", "/to-spec", Station::Lounge, 0);
        for station in [
            Station::Whiteboard,
            Station::DevDesk,
            Station::ServerRack,
            Station::ApprovalGate,
            Station::Lounge,
        ] {
            // Doesn't compile until a new station is added here, a reminder that it needs an
            // icon too.
            let icon = match station {
                Station::Whiteboard => "✎",
                Station::DevDesk => "⌨",
                Station::ServerRack => "⚡",
                Station::ApprovalGate => "⚑",
                Station::Lounge => "☕",
            };
            agent.station = station;
            assert_eq!(badge_icon(&agent, 0), icon);
        }
        agent.anim = AnimState::Walk;
        assert_eq!(badge_icon(&agent, 0), "→");
        agent.is_alert = true;
        assert_eq!(badge_icon(&agent, 0), "!");
        assert_eq!(badge_icon(&agent, 5), "→", "the alert flashes");
    }

    #[test]
    fn a_crowded_badge_goes_to_a_nearby_row_and_stays_when_there_is_no_room() {
        let anchor = || BadgeAnchor {
            center_col: 2,
            head_row: 1,
            name: "Sora".into(),
            icon: "✎",
            fg: Color::Black,
            bg: Color::White,
        };
        // One cell a row, three rows: beside is taken, so above, then below, then on top.
        let badges = resolve_badge_layout(vec![anchor(), anchor(), anchor(), anchor()], 1, 3);
        let rows: Vec<i32> = badges.iter().map(|b| b.row).collect();
        assert_eq!(rows, [1, 0, 2, 1]);
        assert!(resolve_badge_layout(vec![anchor()], 0, 3).is_empty());
    }

    #[test]
    fn room_fills_viewport_without_cap() {
        // Large ultrawide canvas (230 cols x 70 rows -> 230 x 140 halfblocks)
        let room_xl = IsoRoom::fit(230, 140);
        assert!(
            room_xl.rx >= 98.0,
            "expected uncapped rx >= 98 on 230x140 canvas, got {}",
            room_xl.rx
        );
        assert_eq!(room_xl.scale, PixelScale::Scale3);

        // Check containment & fill law across representative canvas sizes
        for &(pw, ph) in &[(44, 26), (76, 44), (136, 76), (230, 140)] {
            let r = IsoRoom::fit(pw, ph);
            let (left_x, _) = r.project(0.0, 1.0, 0.0);
            let (right_x, _) = r.project(1.0, 0.0, 0.0);
            let (_, top_wall_y) = r.project(0.0, 0.0, r.wall_h as f32);
            let (_, bot_floor_y) = r.project(1.0, 1.0, 0.0);
            let bot_y = bot_floor_y + r.rim_h;

            assert!(
                left_x >= 0 && right_x < pw,
                "x overflow on {pw}x{ph}: {left_x}..={right_x}"
            );
            assert!(
                top_wall_y >= 0 && bot_y < ph,
                "y overflow on {pw}x{ph}: {top_wall_y}..={bot_y}"
            );

            let fill_w = (right_x - left_x) as f32 / pw as f32;
            let fill_h = (bot_y - top_wall_y) as f32 / ph as f32;
            assert!(
                fill_w.max(fill_h) >= 0.72,
                "expected limiting axis fill >= 72% on {pw}x{ph}, got w={fill_w:.2}, h={fill_h:.2}"
            );
        }
    }

    #[test]
    fn clustered_lounge_badges_never_overlap_and_adapt_density() {
        let agents = vec![
            IsometricAgent::new("sora", "Sora", "/to-spec", Station::Lounge, 0),
            IsometricAgent::new("mina", "Mina", "/tdd", Station::Lounge, 1),
            IsometricAgent::new("ren", "Ren", "/qa", Station::Lounge, 2),
            IsometricAgent::new("kai", "Kai", "/ops", Station::Lounge, 3),
        ];

        for &(area_w, area_h) in &[(24, 10), (46, 14), (78, 22), (160, 44)] {
            let (_grid, badges) = build_scene(area_w, area_h * 2, &agents, 4, false, true);
            assert_eq!(badges.len(), 4);

            // Label density rule
            if area_w < 32 {
                assert!(badges.iter().all(|b| b.label.chars().count() <= 2));
            } else if area_w < 64 {
                assert!(
                    badges
                        .iter()
                        .all(|b| b.label.starts_with(['S', 'M', 'R', 'K']))
                );
                assert!(badges.iter().all(|b| !b.label.contains("Sora")));
            } else {
                assert!(badges.iter().any(|b| b.label.contains("Sora")));
            }

            // Containment + pairwise non-overlap law
            for (i, a) in badges.iter().enumerate() {
                let a_end = a.start_col + a.label.chars().count() as i32;
                assert!(
                    a.start_col >= 0 && a_end <= area_w,
                    "badge out of x bounds: {a:?}"
                );
                assert!(a.row >= 0 && a.row < area_h, "badge out of y bounds: {a:?}");

                for b in &badges[(i + 1)..] {
                    if a.row == b.row {
                        let b_end = b.start_col + b.label.chars().count() as i32;
                        assert!(
                            a_end <= b.start_col || b_end <= a.start_col,
                            "overlapping badges on {area_w}x{area_h}: {a:?} vs {b:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn multi_tier_scenes_render_cleanly() {
        let agents = vec![
            IsometricAgent::new("sora", "Sora", "/to-spec", Station::Whiteboard, 0),
            IsometricAgent::new("mina", "Mina", "/tdd", Station::DevDesk, 1),
            IsometricAgent::new("ren", "Ren", "/qa", Station::ServerRack, 2),
        ];

        let tiers = [
            ("tier1_compact.png", 56, 36, 8u32, PixelScale::Scale1),
            ("tier2_desktop.png", 136, 76, 5u32, PixelScale::Scale2),
            ("tier3_ultrawide.png", 230, 134, 3u32, PixelScale::Scale3),
        ];

        let preview_dir = std::env::var("HAKONIWA_PREVIEW_DIR").ok();
        for (name, pw, ph, png_scale, expected_tier) in tiers {
            assert_eq!(IsoRoom::fit(pw, ph).scale, expected_tier);
            let (grid, badges) = build_scene(pw, ph, &agents, 4, false, true);
            assert_eq!(badges.len(), 3);
            if let Some(ref dir) = preview_dir {
                let p = std::path::Path::new(dir).join(name);
                save_scaled_png(&grid, png_scale, &p);
            }
        }
    }
}
