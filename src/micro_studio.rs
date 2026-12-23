//! Responsive native terminal-scale isometric pixel-art diorama renderer.
//!
//! Fits the Hakoniwa studio to any viewport size without an artificial ceiling, selects an
//! integer pixel scale tier (`1×`, `2×`, or `3×`) with progressive detail so pixel art never blurs,
//! and resolves floating agent badge collisions cleanly inside the canvas bounds.

use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::{Color, Modifier, Style},
};

use crate::{
    config::{AgentStyle, Station, WorkProp},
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

enum DepthProp<'a> {
    Furniture(&'static str, f32),
    Agent(&'a IsometricAgent, f32),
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

    draw_ambient_backdrop(&mut grid, &room, tick, midnight_mode);
    draw_walls_and_window(&mut grid, &room, tick);
    draw_wood_floor_and_rug(&mut grid, &room, tick, has_approval);

    let mut props: Vec<DepthProp> = vec![
        DepthProp::Furniture("whiteboard", 0.66),
        DepthProp::Furniture("monstera", 0.96),
        DepthProp::Furniture("devdesk", 0.48),
        DepthProp::Furniture("server", 0.64),
        DepthProp::Furniture("bookshelf", 0.94),
        DepthProp::Furniture("coffee_bar", 1.12),
        DepthProp::Furniture("sofa", 1.30),
        DepthProp::Furniture("torii_gate", 1.50),
    ];

    for agent in agents {
        let (u, v) = agent_uv(agent);
        props.push(DepthProp::Agent(agent, u + v));
    }

    props.sort_by(|a, b| {
        let da = match a {
            DepthProp::Furniture(_, d) | DepthProp::Agent(_, d) => *d,
        };
        let db = match b {
            DepthProp::Furniture(_, d) | DepthProp::Agent(_, d) => *d,
        };
        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut anchors = Vec::with_capacity(agents.len());
    for prop in props {
        match prop {
            DepthProp::Furniture(kind, _) => {
                draw_furniture(&mut grid, &room, kind, tick, has_approval)
            }
            DepthProp::Agent(agent, _) => {
                anchors.push(draw_agent(&mut grid, &room, agent, tick));
            }
        }
    }

    let badges = resolve_badge_layout(anchors, pw, ph / 2);
    (grid, badges)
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
    if area_w <= 0 || area_h <= 0 || anchors.is_empty() {
        return Vec::new();
    }

    anchors.sort_by_key(|a| (a.head_row, a.center_col));

    let mut placed: Vec<FloatingBadge> = Vec::with_capacity(anchors.len());
    for anchor in anchors {
        let label = format_badge_label(&anchor.name, anchor.icon, area_w);
        let len = (label.chars().count() as i32).min(area_w);
        let truncated: String = label.chars().take(len as usize).collect();
        let max_col = (area_w - len).max(0);
        let ideal_col = (anchor.center_col - len / 2).clamp(0, max_col);
        let ideal_row = anchor.head_row.clamp(0, area_h - 1);

        let conflicts = |r: i32, c: i32, placed: &[FloatingBadge]| -> bool {
            let end = c + len;
            placed.iter().any(|p| {
                if p.row != r {
                    return false;
                }
                let p_len = p.label.chars().count() as i32;
                let p_end = p.start_col + p_len;
                // Keep at least a 1-cell gap when canvas width permits, else 0-cell strict non-overlap
                let pad = i32::from(area_w >= 40);
                c < p_end + pad && end + pad > p.start_col
            })
        };

        // 1. Try horizontal nudges up to ±5 cells on the ideal row
        let mut chosen = None;
        for delta in [0, -1, 1, -2, 2, -3, 3, -4, 4, -5, 5] {
            let cand_col = (ideal_col + delta).clamp(0, max_col);
            if !conflicts(ideal_row, cand_col, &placed) {
                chosen = Some((ideal_row, cand_col));
                break;
            }
        }

        // 2. Otherwise search nearby rows (preferring upward above head, then downward)
        if chosen.is_none() {
            'row_search: for dist in 1..area_h {
                for cand_row in [ideal_row - dist, ideal_row + dist] {
                    if cand_row < 0 || cand_row >= area_h {
                        continue;
                    }
                    for delta in [0, -2, 2, -4, 4] {
                        let cand_col = (ideal_col + delta).clamp(0, max_col);
                        if !conflicts(cand_row, cand_col, &placed) {
                            chosen = Some((cand_row, cand_col));
                            break 'row_search;
                        }
                    }
                }
            }
        }

        let (row, start_col) = chosen.unwrap_or((ideal_row, ideal_col));
        placed.push(FloatingBadge {
            start_col,
            row,
            label: truncated,
            fg: anchor.fg,
            bg: anchor.bg,
        });
    }

    placed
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
        grid.set(x, y, c);
        if s >= 3 && pulse == 0 {
            // Subtle 4-point star glimmer on ultrawide Scale3 canvases
            let dim = [c[0] / 2, c[1] / 2, c[2] / 2];
            grid.set(x - 1, y, dim);
            grid.set(x + 1, y, dim);
            grid.set(x, y - 1, dim);
            grid.set(x, y + 1, dim);
        }
    }
}

fn draw_walls_and_window(grid: &mut PixelGrid, room: &IsoRoom, tick: usize) {
    let s = room.scale.factor();
    let wh = room.wall_h;
    let wainscot_h = (wh / 3).max(2 * s);
    let beam_h = s.clamp(1, 2);

    let steps = (room.rx.ceil() as i32 * 2).max(24);
    // Left-back wall (u = 0, v in 0..=1)
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let (bx, by) = room.project(0.0, t, 0.0);
        let panel_groove = ((t * (10 + s * 4) as f32).fract()) < 0.14;
        for z in 0..=wh {
            let c = if z > wh - beam_h {
                [92, 62, 42]
            } else if z <= wainscot_h {
                if panel_groove {
                    [98, 65, 42]
                } else {
                    [118, 80, 54]
                }
            } else {
                [226, 209, 181]
            };
            grid.set(bx, by - z, c);
        }
    }

    // Right-back wall (v = 0, u in 0..=1)
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let (bx, by) = room.project(t, 0.0, 0.0);
        let panel_groove = ((t * (10 + s * 4) as f32).fract()) < 0.14;
        for z in 0..=wh {
            let c = if z > wh - beam_h {
                [78, 52, 35]
            } else if z <= wainscot_h {
                if panel_groove {
                    [86, 57, 38]
                } else {
                    [104, 70, 46]
                }
            } else {
                [206, 189, 162]
            };
            grid.set(bx, by - z, c);
        }
    }

    // Center cedar corner pillar (u=0, v=0)
    let (cx, cy) = room.project(0.0, 0.0, 0.0);
    grid.rect(cx - s / 2, cy - wh, s, wh + 1, [88, 58, 39]);

    // Tokyo night window on left-back wall (v in 0.16..0.54)
    let win_z0 = wainscot_h + s;
    let win_z1 = (wh - beam_h - s).max(win_z0 + 3);
    if win_z1 > win_z0 + 2 {
        for i in 0..=steps {
            let v = i as f32 / steps as f32;
            if !(0.16..=0.54).contains(&v) {
                continue;
            }
            let (bx, by) = room.project(0.0, v, 0.0);
            let is_mullion_v = !(0.175..=0.525).contains(&v)
                || (v - 0.35).abs() < 0.010
                || (s >= 3 && ((v - 0.26).abs() < 0.007 || (v - 0.44).abs() < 0.007));
            let mid_z = (win_z0 + win_z1) / 2;

            for z in win_z0..=win_z1 {
                let is_frame = is_mullion_v
                    || z < win_z0 + beam_h
                    || z > win_z1 - beam_h
                    || (s >= 3 && z == mid_z);
                if is_frame {
                    grid.set(bx, by - z, [82, 54, 36]);
                    continue;
                }

                let span_z = (win_z1 - win_z0).max(1);
                let rel_z = z - win_z0;
                let sky_t = rel_z as f32 / span_z as f32;
                let mut col = [
                    (20.0 + (1.0 - sky_t) * 18.0) as u8,
                    (28.0 + (1.0 - sky_t) * 24.0) as u8,
                    (58.0 + (1.0 - sky_t) * 32.0) as u8,
                ];

                // Tokyo skyline + miniature red/white Tokyo Tower
                let tower_w = 0.014 / (s as f32).sqrt();
                let tower = (v - 0.42).abs() < tower_w && rel_z <= span_z * 3 / 4;
                let bldg_band = (v * 18.0).floor() as i32;
                let bldg_h = (((bldg_band * 7 + 3).rem_euclid(5) + 2) * s).min(span_z - 2 * s);
                if tower {
                    col = if (rel_z / s) % 2 == 0 {
                        [235, 84, 76]
                    } else {
                        [245, 228, 210]
                    };
                } else if rel_z <= bldg_h {
                    let lit_window = (rel_z / s) % 2 == 1 && (i / s.max(1)) % 2 == 0;
                    col = if lit_window {
                        [245, 206, 118]
                    } else {
                        [30, 39, 64]
                    };
                } else if (i + z) % (11 * s) == 0 && !(tick / 8 + i as usize).is_multiple_of(4) {
                    col = [235, 242, 255];
                }
                grid.set(bx, by - z, col);
            }
        }
    }

    // Draped warm string lights (more bulbs at larger tiers)
    let bulbs = 6 + s * 2;
    for b in 1..bulbs {
        let t = b as f32 / bulbs as f32;
        let sag = ((t * std::f32::consts::PI * 3.0).sin().abs() * (1.4 * s as f32)) as i32;
        let pulse = (tick / 5 + b as usize).is_multiple_of(4) as u8 * 25;
        let bulb_col = [255, 218 + pulse.min(35), 135];
        let bulb_sz = (s - 1).clamp(1, 2);

        let (lx, ly) = room.project(0.0, t, (wh - 2 * s - sag) as f32);
        grid.rect(lx, ly, bulb_sz, bulb_sz, bulb_col);
        grid.blend(lx, ly + bulb_sz, [255, 196, 110], 0.35);

        let (rx_p, ry_p) = room.project(t, 0.0, (wh - 2 * s - sag) as f32);
        grid.rect(rx_p, ry_p, bulb_sz, bulb_sz, bulb_col);
        grid.blend(rx_p, ry_p + bulb_sz, [255, 196, 110], 0.35);
    }
}

fn draw_wood_floor_and_rug(grid: &mut PixelGrid, room: &IsoRoom, tick: usize, has_approval: bool) {
    let s = room.scale.factor();
    let (_, top_y) = room.project(0.0, 0.0, 0.0);
    let (_, bot_y) = room.project(1.0, 1.0, 0.0);
    let (left_x, _) = room.project(0.0, 1.0, 0.0);
    let (right_x, _) = room.project(1.0, 0.0, 0.0);

    let plank_count = match room.scale {
        PixelScale::Scale1 => 10.0,
        PixelScale::Scale2 => 14.0,
        PixelScale::Scale3 => 18.0,
    };

    for y in top_y..=bot_y {
        for x in left_x..=right_x {
            let (u, v) = room.unproject_floor(x, y);
            if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                continue;
            }

            let plank_idx = (v * plank_count).floor() as i32;
            let plank_frac = (v * plank_count).fract();
            let joint_frac = (u * 5.0 + (plank_idx % 2) as f32 * 0.5).fract();

            let mut col = if plank_frac < 0.10 || joint_frac < 0.035 {
                [108, 72, 46]
            } else {
                let mut base = match plank_idx.rem_euclid(3) {
                    0 => [152, 105, 68],
                    1 => [142, 97, 62],
                    _ => [162, 113, 74],
                };
                if s >= 3 && (x + y * 3) % 13 == 0 {
                    // Subtle oak wood-grain highlight fleck on Scale3
                    base = [base[0] + 10, base[1] + 7, base[2] + 5];
                }
                base
            };

            // Woven rug in the Coffee Lounge
            if (0.16..=0.46).contains(&u) && (0.62..=0.92).contains(&v) {
                let border = !(0.185..=0.435).contains(&u) || !(0.645..=0.895).contains(&v);
                let motif = ((u * (18.0 + s as f32 * 6.0)) as i32
                    + (v * (18.0 + s as f32 * 6.0)) as i32)
                    % 2
                    == 0;
                col = if border {
                    [216, 184, 142]
                } else if motif {
                    [176, 86, 68]
                } else {
                    [154, 72, 58]
                };
            }

            grid.set(x, y, col);
        }
    }

    // 3D floating diorama cedar base rim + contact shadow
    let steps = (room.rx.ceil() as i32 * 2).max(24);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let (lx, ly) = room.project(t, 1.0, 0.0);
        for d in 1..=room.rim_h {
            grid.set(lx, ly + d, [96, 63, 41]);
        }
        grid.blend(lx, ly + room.rim_h + 1, [6, 8, 14], 0.55);

        let (rx_p, ry_p) = room.project(1.0, t, 0.0);
        for d in 1..=room.rim_h {
            grid.set(rx_p, ry_p + d, [76, 49, 32]);
        }
        grid.blend(rx_p, ry_p + room.rim_h + 1, [6, 8, 14], 0.55);
    }

    // Warm & cool ambient floor lighting pools
    let (wx, wy) = room.project(0.14, 0.35, 0.0);
    grid.add_light(wx, wy, room.ry * 0.42, [90, 140, 230], 0.16);

    let (dx, dy) = room.project(0.28, 0.24, 0.0);
    grid.add_light(dx, dy, room.ry * 0.50, [255, 195, 110], 0.20);

    let (gx, gy) = room.project(0.78, 0.72, 0.0);
    let gate_strength = if has_approval {
        0.24 + ((tick as f32 * 0.25).sin() * 0.06)
    } else {
        0.16
    };
    grid.add_light(gx, gy, room.ry * 0.44, [255, 176, 84], gate_strength);
}

fn draw_furniture(
    grid: &mut PixelGrid,
    room: &IsoRoom,
    kind: &str,
    tick: usize,
    has_approval: bool,
) {
    let s = room.scale.factor();
    match kind {
        "whiteboard" => {
            let z_bot = (room.wall_h / 3).max(2 * s);
            let z_top = (room.wall_h - 2 * s).max(z_bot + 4 * s);
            let steps = ((room.rx * 0.52).round() as i32).max(10);
            for i in 0..=steps {
                let v = 0.60 + (i as f32 / steps as f32) * 0.24;
                let (bx, by) = room.project(0.02, v, 0.0);
                for z in z_bot..=z_top {
                    let border = i < s || i > steps - s || z < z_bot + s || z > z_top - s;
                    let c = if border {
                        [116, 76, 48]
                    } else {
                        [244, 246, 250]
                    };
                    grid.set(bx, by - z, c);
                }
            }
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
        "monstera" => {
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
        "devdesk" => {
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

            let scroll = (tick / 6) % 3;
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
        "server" => {
            let (sx, sy) = room.project(0.60, 0.10, 0.0);
            grid.sprite_rect(sx, sy, -4, -14, 8, 14, s, [36, 42, 58]);
            grid.sprite_rect(sx, sy, -5, -14, 1, 14, s, [50, 58, 78]);
            grid.sprite_rect(sx, sy, -4, -15, 8, 1, s, [58, 66, 88]);
            for r in 0..4 {
                let dy_bay = -12 + r * 3;
                grid.sprite_rect(sx, sy, -3, dy_bay, 6, 2, s, [24, 28, 40]);
                let blink = (tick / 4 + r as usize) % 3;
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
        "bookshelf" => {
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
        "coffee_bar" => {
            let (cx, cy) = room.project(0.22, 0.82, 0.0);
            grid.sprite_rect(cx, cy, -5, -5, 11, 5, s, [122, 82, 54]);
            grid.sprite_rect(cx, cy, -6, -6, 13, 2, s, [168, 116, 76]);
            grid.sprite_rect(cx, cy, -4, -9, 4, 3, s, [186, 194, 208]);
            grid.sprite_rect(cx, cy, 2, -8, 2, 2, s, [245, 242, 235]);
            if s >= 2 {
                // Espresso portafilter handle detail at Scale2+
                grid.rect(cx - 2 * s, cy - 7 * s, s + 1, 1, [48, 52, 64]);
            }
            let steam_step = ((tick / 5) % 3) as i32;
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
        "sofa" => {
            let (sx, sy) = room.project(0.40, 0.86, 0.0);
            grid.sprite_rect(sx, sy, -6, -4, 6, 2, s, [156, 104, 66]);
            grid.sprite_rect(sx, sy, 1, -5, 8, 5, s, [224, 206, 182]);
            grid.sprite_rect(sx, sy, 2, -7, 7, 2, s, [238, 222, 198]);
        }
        "torii_gate" => {
            let (gx, gy) = room.project(0.78, 0.72, 0.0);
            grid.sprite_rect(gx, gy, -4, -9, 2, 9, s, [142, 88, 54]);
            grid.sprite_rect(gx, gy, 3, -9, 2, 9, s, [142, 88, 54]);
            grid.sprite_rect(gx, gy, -6, -11, 13, 2, s, [58, 44, 42]);
            grid.sprite_rect(gx, gy, -5, -8, 11, 1, s, [158, 98, 60]);
            grid.sprite_rect(gx, gy, 6, -4, 4, 4, s, [126, 82, 52]);
            let glow = if has_approval && (tick / 4).is_multiple_of(2) {
                [255, 236, 162]
            } else {
                [255, 204, 122]
            };
            grid.sprite_rect(gx, gy, 7, -7, 2, 3, s, glow);
        }
        _ => {}
    }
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
    let (fx, fy) = room.project(u, v, 0.0);

    // Being inspected: a light ring on the floor around the shadow — a short back arc,
    // the two ends, and a longer front arc.
    if agent.focused {
        const LIGHT: Rgb = [255, 231, 168];
        for dx in (-3 * s)..=(3 * s) {
            grid.blend(fx + dx, fy - s - 1, LIGHT, 0.5);
        }
        for dx in (4 * s)..=(5 * s) {
            for dy in -s..=s {
                grid.blend(fx + dx, fy + dy, LIGHT, 0.55);
                grid.blend(fx - dx, fy + dy, LIGHT, 0.55);
            }
        }
        for dx in (-4 * s)..=(4 * s) {
            grid.blend(fx + dx, fy + s + 1, LIGHT, 0.6);
        }
    }

    // Soft elliptical contact shadow scaled by `s`
    for dx in (-3 * s)..=(3 * s) {
        grid.blend(fx + dx, fy, [12, 14, 22], 0.45);
    }
    for dx in (-2 * s)..=(2 * s) {
        for dy in 1..=s {
            grid.blend(fx + dx, fy + dy, [12, 14, 22], 0.28);
        }
    }

    let hair = agent.hair.0;
    let outfit = agent.outfit.0;
    let outfit_dark = agent.outfit.shaded();
    let badge_fg = agent.outfit.to_ratatui();
    let prop_col = agent.prop.color();

    let skin = [252, 220, 196];
    let pants = [46, 54, 74];
    let shoe = [30, 32, 44];

    let bob = match agent.anim {
        AnimState::Walk => ((tick / 2) % 2) as i32 * s,
        AnimState::Work => ((tick / 4) % 2) as i32 * s,
        AnimState::Idle => ((tick / 10) % 2) as i32 * s,
    };
    let facing_back =
        matches!(agent.facing, Facing::UpLeft | Facing::UpRight) && agent.anim == AnimState::Walk;
    let flip = matches!(agent.facing, Facing::DownLeft | Facing::UpLeft);
    let dir = if flip { -1 } else { 1 };

    let oy = fy - bob;
    let outline = [22, 24, 36];

    // Crisp dark silhouette backing
    grid.sprite_rect(fx, oy, -3, -13, 7, 6, s, outline);
    grid.sprite_rect(fx, oy, -4, -8, 9, 5, s, outline);

    // Legs & animated stride
    let stride = if agent.anim == AnimState::Walk {
        match (tick / 2) % 4 {
            0 => -1,
            2 => 1,
            _ => 0,
        }
    } else {
        0
    };
    grid.sprite_rect(fx, oy, -2 + stride, -3, 2, 2, s, pants);
    grid.sprite_rect(fx, oy, 1 - stride, -3, 2, 2, s, pants);
    grid.sprite_rect(fx, oy, -2 + stride, -1, 2, 1, s, shoe);
    grid.sprite_rect(fx, oy, 1 - stride, -1, 2, 1, s, shoe);

    // Torso
    grid.sprite_rect(fx, oy, -3, -7, 7, 4, s, outfit);
    grid.sprite_rect(fx, oy, -3, -7, 1, 4, s, outfit_dark);
    grid.sprite_rect(fx, oy, 3, -7, 1, 4, s, outfit_dark);
    if !facing_back && agent.open_cardigan {
        grid.sprite_rect(fx, oy, -1, -7, 3, 3, s, [246, 248, 252]);
    }
    if !facing_back && agent.prop == WorkProp::Headphones {
        grid.sprite_rect(fx, oy, -2, -7, 1, 1, s, prop_col);
        grid.sprite_rect(fx, oy, 2, -7, 1, 1, s, prop_col);
    }

    // Head & hair / cap
    grid.sprite_rect(fx, oy, -2, -12, 5, 5, s, skin);
    let cap_color = if agent.style == AgentStyle::Cap {
        outfit_dark
    } else {
        hair
    };
    grid.sprite_rect(fx, oy, -3, -13, 7, 2, s, cap_color);
    grid.sprite_rect(fx, oy, -3, -12, 1, 3, s, hair);
    grid.sprite_rect(fx, oy, 3, -12, 1, 3, s, hair);
    if s >= 3 {
        // Subtle 1px hair sheen highlight on Scale3
        grid.rect(
            fx - 2 * s,
            oy - 13 * s,
            3 * s,
            1,
            [
                hair[0].saturating_add(28),
                hair[1].saturating_add(28),
                hair[2].saturating_add(34),
            ],
        );
    }
    if agent.style == AgentStyle::Cap {
        grid.sprite_rect(fx, oy, dir, -12, 3, 1, s, outfit);
    }

    if facing_back {
        grid.sprite_rect(fx, oy, -2, -12, 5, 4, s, hair);
    } else {
        let blink = (tick + agent.x as usize).is_multiple_of(37);
        let eye_c = if blink { skin } else { [28, 30, 42] };
        let ex1 = if dir > 0 { 0 } else { -1 };
        let ex2 = (ex1 + 2 * dir).clamp(-2, 2);
        grid.sprite_rect(fx, oy, ex1, -10, 1, 1, s, eye_c);
        grid.sprite_rect(fx, oy, ex2, -10, 1, 1, s, eye_c);

        if agent.style == AgentStyle::Glasses && !blink {
            grid.sprite_rect(fx, oy, ex1 - dir, -10, 1, 1, s, [195, 232, 255]);
            if s >= 2 {
                // Fine 1px glasses bridge between eyes at Scale2+
                let bridge_x = fx + ((ex1 + ex2) * s) / 2;
                grid.rect(bridge_x, oy - 10 * s, s, 1, [160, 206, 240]);
            }
        }
    }

    if agent.style == AgentStyle::Ponytail {
        grid.sprite_rect(fx, oy, -4 * dir, -12, 1, 3, s, hair);
    }

    if agent.anim == AnimState::Work && !facing_back && agent.prop != WorkProp::None {
        let hand_dy = -6 + ((tick / 3) % 2) as i32;
        grid.sprite_rect(fx, oy, 2 * dir, hand_dy, 2, 2, s, prop_col);
    }

    let icon = if agent.is_alert && (tick / 5).is_multiple_of(2) {
        "!"
    } else {
        match (agent.anim, agent.station) {
            (AnimState::Walk, _) => "→",
            (_, Station::Lounge) => "☕",
            (_, Station::ApprovalGate) => "⚑",
            (_, Station::Whiteboard) => "✎",
            (_, Station::DevDesk) => "⌨",
            (_, Station::ServerRack) => "⚡",
        }
    };

    let (fg, bg) = if agent.is_alert && (tick / 5).is_multiple_of(2) {
        (Color::Black, Color::LightRed)
    } else if agent.focused {
        // Being inspected: the badge takes the floor ring's light.
        (Color::Black, Color::Rgb(255, 231, 168))
    } else {
        (badge_fg, Color::Rgb(22, 26, 40))
    };

    BadgeAnchor {
        center_col: fx,
        head_row: (oy - 13 * s - 2).max(0) / 2,
        name: agent.name.clone(),
        icon,
        fg,
        bg,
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

        for (i, ch) in badge.label.chars().enumerate() {
            let cx = badge.start_col + i as i32;
            if cx >= 0
                && cx < area.width as i32
                && badge.row >= 0
                && badge.row < area.height as i32
                && let Some(cell) = buf.cell_mut((area.x + cx as u16, area.y + badge.row as u16))
            {
                let mut tmp = [0u8; 4];
                cell.set_symbol(ch.encode_utf8(&mut tmp));
                cell.set_style(style);
                cell.set_diff_option(CellDiffOption::None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
