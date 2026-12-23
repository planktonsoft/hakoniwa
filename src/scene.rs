//! Procedural pixel-art diorama of the office.
//!
//! The scene is described in base units of a 96x64 canvas and drawn at a detail level:
//! 1 = native 96x64 pixel art (for half-block terminals), 2 = HD 192x128 with finer edges,
//! outlines and characters (for graphics terminals). The renderer then scales it to fit.
//!
//! Room coordinates are isometric tile coordinates `(i, j)` in `[0, ROOM_TILES]`:
//! `i` runs from the top corner towards the right corner, `j` from the top corner towards
//! the left corner. The two back walls stand on the `i = 0` (left) and `j = 0` (right) edges.

use image::{Rgba, RgbaImage, imageops};

use crate::config::Station;

pub const BASE_W: u32 = 96;
pub const BASE_H: u32 = 64;
pub const ROOM_TILES: f32 = 7.0;

const ORIGIN_X: f32 = 48.0;
const ORIGIN_Y: f32 = 18.0;
const TILE_HALF_W: f32 = 6.0;
const TILE_HALF_H: f32 = 3.0;
const WALL_H: f32 = 16.0;
const SLAB_H: f32 = 3.0;

pub const SPRITE_W: u32 = 10;
pub const SPRITE_H: u32 = 14;

type Px = Rgba<u8>;

const fn rgb(hex: u32) -> Px {
    Rgba([(hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255])
}

const TRANSPARENT: Px = Rgba([0, 0, 0, 0]);
pub const OUTLINE: Px = rgb(0x1a1c2c);

/// Projects room coordinates (tiles) plus height (pixels) onto the base canvas.
pub fn project(i: f32, j: f32, z: f32) -> (f32, f32) {
    (
        ORIGIN_X + (i - j) * TILE_HALF_W,
        ORIGIN_Y + (i + j) * TILE_HALF_H - z,
    )
}

/// Inverse of [`project`] for `z = 0`.
fn unproject(x: f32, y: f32) -> (f32, f32) {
    let a = (x - ORIGIN_X) / TILE_HALF_W;
    let b = (y - ORIGIN_Y) / TILE_HALF_H;
    ((a + b) / 2.0, (b - a) / 2.0)
}

fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

fn hash_str(s: &str) -> u32 {
    s.bytes().fold(2_166_136_261u32, |h, b| {
        (h ^ b as u32).wrapping_mul(16_777_619)
    })
}

fn shade(c: Px, f: f32) -> Px {
    let ch = |v: u8| (v as f32 * f).clamp(0.0, 255.0) as u8;
    Rgba([ch(c[0]), ch(c[1]), ch(c[2]), c[3]])
}

fn mix(a: Px, b: Px, t: f32) -> Px {
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Rgba([
        ch(a[0], b[0]),
        ch(a[1], b[1]),
        ch(a[2], b[2]),
        a[3].max(b[3]),
    ])
}

fn put(img: &mut RgbaImage, x: i32, y: i32, c: Px) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, c);
    }
}

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Theme {
    Day,
    Night,
}

struct Env {
    backdrop: Px,
    floor: [Px; 3],
    seam: Px,
    slab: Px,
    slab_side: Px,
    wall_l: Px,
    wall_r: Px,
    wainscot_l: Px,
    wainscot_r: Px,
    trim: Px,
    baseboard: Px,
    sky_top: Px,
    sky_bottom: Px,
    rug: Px,
    rug_border: Px,
}

impl Theme {
    fn env(self) -> Env {
        match self {
            Theme::Day => Env {
                backdrop: rgb(0x1a1c2c),
                floor: [rgb(0xc9925d), rgb(0xbd8654), rgb(0xd39d68)],
                seam: rgb(0x9a6a43),
                slab: rgb(0x8a5a3a),
                slab_side: rgb(0x6e452c),
                wall_l: rgb(0xe8dcc6),
                wall_r: rgb(0xf6eedf),
                wainscot_l: rgb(0x7b8fa6),
                wainscot_r: rgb(0x94a9bf),
                trim: rgb(0xffffff),
                baseboard: rgb(0x4a5674),
                sky_top: rgb(0x41a6f6),
                sky_bottom: rgb(0x9fe6f7),
                rug: rgb(0x5f8f6e),
                rug_border: rgb(0xe8c170),
            },
            Theme::Night => Env {
                backdrop: rgb(0x10111c),
                floor: [rgb(0x6a4f45), rgb(0x60473f), rgb(0x73564a)],
                seam: rgb(0x4a3530),
                slab: rgb(0x4a3530),
                slab_side: rgb(0x382624),
                wall_l: rgb(0x3d4569),
                wall_r: rgb(0x4a537c),
                wainscot_l: rgb(0x2c3352),
                wainscot_r: rgb(0x343c5e),
                trim: rgb(0x6c78a6),
                baseboard: rgb(0x1f2338),
                sky_top: rgb(0x14183a),
                sky_bottom: rgb(0x29366f),
                rug: rgb(0x3b5a4f),
                rug_border: rgb(0x9c8256),
            },
        }
    }

    /// Multiplier applied to non-emissive furniture and characters.
    fn tint(self) -> [f32; 3] {
        match self {
            Theme::Day => [1.0, 1.0, 1.0],
            Theme::Night => [0.62, 0.66, 0.88],
        }
    }

    pub fn backdrop(self) -> Px {
        self.env().backdrop
    }
}

fn tint_image(img: &mut RgbaImage, t: [f32; 3]) {
    if t == [1.0, 1.0, 1.0] {
        return;
    }
    for p in img.pixels_mut() {
        p[0] = (p[0] as f32 * t[0]) as u8;
        p[1] = (p[1] as f32 * t[1]) as u8;
        p[2] = (p[2] as f32 * t[2]) as u8;
    }
}

// ---------------------------------------------------------------------------
// Stations & navigation
// ---------------------------------------------------------------------------

/// How many agents a station has room for side by side. More than this share spots.
pub const STATION_SLOTS: usize = 5;

/// Where agents stand at each station, in tile coordinates. The first spot is the one a
/// lone agent takes. The others were picked from the open floor within 1.6 tiles of it, at
/// least 0.8 tiles from other stations' spots, to spread out on screen in both the
/// diorama and Native Pixel rooms: spots far apart on the floor can still line up one
/// behind the other. In order, each is as far from the ones before it as the floor allows.
const SPOTS: [[(f32, f32); STATION_SLOTS]; 5] = [
    // Whiteboard
    [
        (0.85, 2.6),
        (1.95, 1.45),
        (2.25, 2.9),
        (1.15, 3.95),
        (0.65, 1.15),
    ],
    // DevDesk
    [
        (2.75, 1.75),
        (3.95, 0.7),
        (1.65, 2.35),
        (4.25, 2.15),
        (3.1, 2.95),
    ],
    // ServerRack
    [
        (5.15, 1.55),
        (3.6, 1.65),
        (6.7, 1.6),
        (5.5, 3.1),
        (4.6, 3.05),
    ],
    // ApprovalGate: under the torii first.
    [
        (6.05, 4.95),
        (4.65, 5.7),
        (6.7, 3.5),
        (5.2, 5.15),
        (6.7, 4.55),
    ],
    // Lounge: the sofa first.
    [
        (1.05, 4.75),
        (2.25, 3.7),
        (1.3, 6.3),
        (1.8, 4.45),
        (2.6, 4.65),
    ],
];

/// The least floor distance between two spots of one station, in tiles.
#[cfg(test)]
pub const MIN_SLOT_GAP: f32 = 0.6;

/// Where an agent stands at a station, in tile coordinates, and which way it faces there.
/// Slots past [`STATION_SLOTS`] wrap around.
pub fn station_spot(station: Station, slot: usize) -> ((f32, f32), crate::studio_renderer::Facing) {
    use crate::studio_renderer::Facing::*;
    let (row, facing) = match station {
        Station::Whiteboard => (0, UpLeft),
        Station::DevDesk => (1, UpRight),
        Station::ServerRack => (2, UpRight),
        Station::ApprovalGate => (3, DownRight),
        Station::Lounge => (4, DownRight),
    };
    (SPOTS[row][slot % STATION_SLOTS], facing)
}

/// Axis-aligned footprints (i0, j0, i1, j1) that agents must walk around.
const OBSTACLES: [(f32, f32, f32, f32); 8] = [
    (1.15, 0.0, 3.65, 1.15),  // desk
    (4.65, 0.0, 6.65, 0.95),  // server racks
    (0.2, 0.2, 0.8, 0.8),     // plant
    (0.0, 3.95, 0.75, 6.85),  // sofa
    (0.0, 1.2, 0.35, 3.6),    // whiteboard
    (5.85, 3.85, 6.25, 4.25), // torii post (back)
    (5.85, 5.65, 6.25, 6.05), // torii post (front)
    (1.65, 4.95, 2.35, 6.05), // coffee table
];

const NAV_RES: f32 = 4.0; // grid cells per tile

fn blocked(i: f32, j: f32) -> bool {
    let m = 0.2;
    if i < m || j < m || i > ROOM_TILES - m || j > ROOM_TILES - m {
        return true;
    }
    OBSTACLES
        .iter()
        .any(|&(i0, j0, i1, j1)| i > i0 - m && i < i1 + m && j > j0 - m && j < j1 + m)
}

fn line_clear(a: (f32, f32), b: (f32, f32)) -> bool {
    let d = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let steps = (d * 8.0).ceil().max(1.0) as usize;
    (0..=steps).all(|s| {
        let t = s as f32 / steps as f32;
        !blocked(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
    })
}

/// Shortest walkable path from `from` to `to` (exclusive of `from`), around furniture.
pub fn find_path(from: (f32, f32), to: (f32, f32)) -> Vec<(f32, f32)> {
    if line_clear(from, to) {
        return vec![to];
    }
    let n = (ROOM_TILES * NAV_RES) as i32;
    let cell = |p: (f32, f32)| {
        (
            ((p.0 * NAV_RES) as i32).clamp(0, n - 1),
            ((p.1 * NAV_RES) as i32).clamp(0, n - 1),
        )
    };
    let center = |c: (i32, i32)| ((c.0 as f32 + 0.5) / NAV_RES, (c.1 as f32 + 0.5) / NAV_RES);
    let idx = |c: (i32, i32)| (c.0 * n + c.1) as usize;
    let (start, goal) = (cell(from), cell(to));

    let mut dist = vec![f32::INFINITY; (n * n) as usize];
    let mut prev = vec![usize::MAX; (n * n) as usize];
    let mut open = vec![start];
    dist[idx(start)] = 0.0;
    let h = |c: (i32, i32)| (((c.0 - goal.0).pow(2) + (c.1 - goal.1).pow(2)) as f32).sqrt();

    while let Some(pos) = open
        .iter()
        .enumerate()
        .min_by(|a, b| {
            (dist[idx(*a.1)] + h(*a.1))
                .partial_cmp(&(dist[idx(*b.1)] + h(*b.1)))
                .unwrap()
        })
        .map(|(k, _)| k)
    {
        let cur = open.swap_remove(pos);
        if cur == goal {
            break;
        }
        for (di, dj) in [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ] {
            let nb = (cur.0 + di, cur.1 + dj);
            if nb.0 < 0 || nb.1 < 0 || nb.0 >= n || nb.1 >= n {
                continue;
            }
            let c = center(nb);
            // Refuse steps (including diagonal corner cuts) that clip furniture.
            let target = if nb == goal { to } else { c };
            if !line_clear(center(cur), target) {
                continue;
            }
            let step = if di != 0 && dj != 0 { 1.414 } else { 1.0 };
            let nd = dist[idx(cur)] + step;
            if nd < dist[idx(nb)] {
                dist[idx(nb)] = nd;
                prev[idx(nb)] = idx(cur);
                if !open.contains(&nb) {
                    open.push(nb);
                }
            }
        }
    }

    if prev[idx(goal)] == usize::MAX {
        return vec![to];
    }
    let mut cells = vec![];
    let mut k = idx(goal);
    while k != idx(start) && k != usize::MAX {
        cells.push(center(((k as i32) / n, (k as i32) % n)));
        k = prev[k];
    }
    cells.reverse();
    if let Some(last) = cells.last_mut() {
        *last = to;
    }

    // String-pull: keep only the waypoints needed for line of sight.
    let mut out = vec![];
    let mut anchor = from;
    let mut k = 0;
    while k < cells.len() {
        let mut far = k;
        while far + 1 < cells.len() && line_clear(anchor, cells[far + 1]) {
            far += 1;
        }
        out.push(cells[far]);
        anchor = cells[far];
        k = far + 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------

/// A drawing surface with `d` output pixels per base pixel.
///
/// Geometry (floors, walls, boxes, glows) is sampled at the full output resolution, so a
/// higher detail level gets finer edges and one-pixel outlines instead of bigger blocks.
pub struct Canvas {
    pub img: RgbaImage,
    d: f32,
}

impl Canvas {
    fn new(detail: u32, fill: Px) -> Self {
        Self {
            img: RgbaImage::from_pixel(BASE_W * detail, BASE_H * detail, fill),
            d: detail as f32,
        }
    }

    fn hd(&self) -> bool {
        self.d >= 2.0
    }

    /// One output pixel at base coordinates.
    fn dot(&mut self, x: f32, y: f32, c: Px) {
        put(
            &mut self.img,
            (x * self.d).floor() as i32,
            (y * self.d).floor() as i32,
            c,
        );
    }

    /// One base pixel (a `d` x `d` block) at base coordinates.
    fn block(&mut self, x: f32, y: f32, c: Px) {
        let d = self.d as i32;
        let (x0, y0) = ((x * self.d).floor() as i32, (y * self.d).floor() as i32);
        for dy in 0..d {
            for dx in 0..d {
                put(&mut self.img, x0 + dx, y0 + dy, c);
            }
        }
    }

    /// A one-output-pixel line between two base points.
    fn line(&mut self, a: (f32, f32), b: (f32, f32), c: Px) {
        let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let steps = (len * self.d * 2.0).ceil().max(1.0) as usize;
        for s in 0..=steps {
            let t = s as f32 / steps as f32;
            self.dot(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, c);
        }
    }

    fn fill_quad(&mut self, q: [(f32, f32); 4], c: Px) {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in q {
            x0 = x0.min(p.0);
            y0 = y0.min(p.1);
            x1 = x1.max(p.0);
            y1 = y1.max(p.1);
        }
        let d = self.d;
        for y in ((y0 * d).floor() as i32)..=((y1 * d).ceil() as i32) {
            for x in ((x0 * d).floor() as i32)..=((x1 * d).ceil() as i32) {
                if in_quad(((x as f32 + 0.5) / d, (y as f32 + 0.5) / d), &q) {
                    put(&mut self.img, x, y, c);
                }
            }
        }
    }

    /// Calls `f(base_x, base_y)` for every output pixel inside an ellipse.
    fn ellipse(&mut self, center: (f32, f32), r: (f32, f32), mut f: impl FnMut(&mut Px, f32, f32)) {
        let d = self.d;
        let (w, h) = (self.img.width() as i32, self.img.height() as i32);
        for y in (((center.1 - r.1) * d).floor() as i32).max(0)
            ..(((center.1 + r.1) * d).ceil() as i32).min(h)
        {
            for x in (((center.0 - r.0) * d).floor() as i32).max(0)
                ..(((center.0 + r.0) * d).ceil() as i32).min(w)
            {
                let (bx, by) = ((x as f32 + 0.5) / d, (y as f32 + 0.5) / d);
                let k = ((bx - center.0) / r.0).powi(2) + ((by - center.1) / r.1).powi(2);
                if k <= 1.0 {
                    f(self.img.get_pixel_mut(x as u32, y as u32), bx, by);
                }
            }
        }
    }
}

/// Light for the inspected agent's floor ring and head marker.
const SPOTLIGHT: Px = rgb(0xffe7a8);

/// A small chevron pointing down at the inspected agent's head.
const FOCUS_MARK: [&str; 4] = ["ooooooo", "oyyyyyo", ".oyyyo.", "..ooo.."];

/// The inspected agent's floor ring: a warm light band around the contact shadow.
fn draw_spotlight(cv: &mut Canvas, center: (f32, f32)) {
    let r = (5.6, 2.2);
    cv.ellipse(center, r, |p, x, y| {
        let k = ((x - center.0) / r.0).powi(2) + ((y - center.1) / r.1).powi(2);
        // Brightest on the band at k ≈ 0.75, fading inwards and outwards.
        let t = (1.0 - (k - 0.75).abs() * 4.0).clamp(0.0, 1.0);
        *p = mix(*p, SPOTLIGHT, 0.65 * t);
    });
}

// ---------------------------------------------------------------------------
// Room (floor + walls)
// ---------------------------------------------------------------------------

fn draw_room(theme: Theme, detail: u32) -> RgbaImage {
    let env = theme.env();
    let mut cv = Canvas::new(detail, env.backdrop);
    let d = cv.d;
    let (w, h) = (cv.img.width() as i32, cv.img.height() as i32);
    let left_x = project(0.0, ROOM_TILES, 0.0).0;
    let right_x = project(ROOM_TILES, 0.0, 0.0).0;

    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = ((x as f32 + 0.5) / d, (y as f32 + 0.5) / d);
            let (i, j) = unproject(fx, fy);
            let px = 1.0 / d;

            let c = if (0.0..ROOM_TILES).contains(&i) && (0.0..ROOM_TILES).contains(&j) {
                Some(floor_px(&env, theme, i, j, px, x, y))
            } else {
                // Floor slab below the two front edges, so the room reads as a little box.
                let ey_front_l = project(fx_to_i_on_j_edge(fx), ROOM_TILES, 0.0).1;
                let ey_front_r = project(ROOM_TILES, fx_to_j_on_i_edge(fx), 0.0).1;
                if fx <= ORIGIN_X && fx >= left_x && fy > ey_front_l && fy <= ey_front_l + SLAB_H {
                    let lip = fy - ey_front_l < px * 1.5 && cv.hd();
                    Some(if lip {
                        shade(env.slab_side, 1.25)
                    } else {
                        env.slab_side
                    })
                } else if fx > ORIGIN_X
                    && fx <= right_x
                    && fy > ey_front_r
                    && fy <= ey_front_r + SLAB_H
                {
                    let lip = fy - ey_front_r < px * 1.5 && cv.hd();
                    Some(if lip { shade(env.slab, 1.25) } else { env.slab })
                } else if fx <= ORIGIN_X && fx >= left_x {
                    let t = (ORIGIN_X - fx) / TILE_HALF_W; // position along the left wall (= j)
                    let hh = project(0.0, t, 0.0).1 - fy;
                    (0.0..WALL_H)
                        .contains(&hh)
                        .then(|| wall_px(&env, true, t, hh, theme, px, x, y))
                } else if fx > ORIGIN_X && fx <= right_x {
                    let t = (fx - ORIGIN_X) / TILE_HALF_W; // position along the right wall (= i)
                    let hh = project(t, 0.0, 0.0).1 - fy;
                    (0.0..WALL_H)
                        .contains(&hh)
                        .then(|| wall_px(&env, false, t, hh, theme, px, x, y))
                } else {
                    None
                }
            };
            if let Some(c) = c {
                cv.img.put_pixel(x as u32, y as u32, c);
            }
        }
    }

    // Moon in the right-hand window at night.
    if theme == Theme::Night {
        let (mx, my) = project(3.75, 0.0, 11.8);
        let moon = rgb(0xfff4c2);
        let sky = rgb(0x29366f);
        cv.ellipse((mx, my), (1.6, 1.6), |p, _, _| *p = moon);
        cv.ellipse((mx + 0.8, my - 0.6), (1.2, 1.2), |p, _, _| *p = sky);
    }

    outline_room(&mut cv.img, env.backdrop);
    cv.img
}

fn fx_to_i_on_j_edge(fx: f32) -> f32 {
    // On the front-left edge (j = ROOM_TILES): x = OX + (i - 7) * 6
    (fx - ORIGIN_X) / TILE_HALF_W + ROOM_TILES
}

fn fx_to_j_on_i_edge(fx: f32) -> f32 {
    // On the front-right edge (i = ROOM_TILES): x = OX + (7 - j) * 6
    ROOM_TILES - (fx - ORIGIN_X) / TILE_HALF_W
}

const WINDOWS: [(f32, f32); 2] = [(1.0, 2.4), (2.9, 4.3)];

/// `px` is the size of one output pixel in base units (1 at native, 0.5 at HD).
fn floor_px(env: &Env, theme: Theme, i: f32, j: f32, px: f32, x: i32, y: i32) -> Px {
    let hd = px < 1.0;
    // Rug under the lounge.
    let (ri0, rj0, ri1, rj1) = (0.55, 4.3, 2.95, 6.75);
    let mut c = if i > ri0 && i < ri1 && j > rj0 && j < rj1 {
        let edge = (i - ri0).min(ri1 - i).min(j - rj0).min(rj1 - j);
        if edge < 0.16 {
            env.rug_border
        } else if edge < 0.3 {
            shade(env.rug, 0.85)
        } else if hd && edge < 0.36 {
            env.rug_border
        } else if ((i * 3.0).floor() + (j * 3.0).floor()) as i32 % 2 == 0 {
            env.rug
        } else {
            shade(env.rug, 1.07)
        }
    } else {
        // Planks run along i; each plank is half a tile wide in j, with staggered end joints.
        let row = (j * 2.0).floor() as i32;
        let fj = (j * 2.0).fract();
        let stagger = if row % 2 == 0 { 0.0 } else { 1.25 };
        let board = ((i + stagger) / 2.5).floor() as u32;
        let joint = ((i + stagger) / 2.5).fract();
        let base = env.floor[(hash(row as u32 * 7 + board) % 3) as usize];
        let seam = if hd {
            fj < 0.1 || joint < 0.018
        } else {
            fj < 0.14 || joint < 0.035
        };
        if seam {
            env.seam
        } else if hd {
            // Wood grain: faint streaks along each board, plus the odd knot.
            let g = hash(row as u32 * 131 + ((i * 9.0) as u32) * 17 + ((fj * 6.0) as u32));
            if g.is_multiple_of(9) {
                shade(base, 0.93)
            } else if g.is_multiple_of(53) {
                shade(base, 0.82)
            } else if fj > 0.86 {
                shade(base, 1.05)
            } else {
                base
            }
        } else {
            base
        }
    };

    // Light falling through the windows onto the floor.
    let beam = WINDOWS.iter().any(|&(w0, w1)| {
        let s = i - 0.45 * j;
        j > 0.15 && j < 2.6 && s > w0 - 0.15 && s < w1 - 0.35
    });
    if beam {
        c = match theme {
            Theme::Day => mix(c, rgb(0xfff3c4), 0.22),
            Theme::Night => mix(c, rgb(0x8fa6ff), 0.1),
        };
        // Window mullion shadows inside the beam.
        if hd && (x + 2 * y) % 13 == 0 {
            c = shade(c, 0.97);
        }
    }

    // Ambient occlusion along the back walls.
    let ao = (i.min(j) / 0.9).min(1.0);
    shade(c, 0.78 + 0.22 * ao)
}

#[allow(clippy::too_many_arguments)]
fn wall_px(env: &Env, left: bool, t: f32, h: f32, theme: Theme, px: f32, x: i32, y: i32) -> Px {
    let hd = px < 1.0;
    let (paint, wainscot) = if left {
        (env.wall_l, env.wainscot_l)
    } else {
        (env.wall_r, env.wainscot_r)
    };

    if h >= WALL_H - 1.0 {
        return if hd && h < WALL_H - 0.5 {
            shade(env.trim, 0.9)
        } else {
            env.trim
        };
    }
    if h < 1.5 {
        return if hd && h > 1.0 {
            shade(env.baseboard, 1.3)
        } else {
            env.baseboard
        };
    }

    // Windows on the right wall, with a sill underneath.
    if !left {
        for (w0, w1) in WINDOWS {
            if t >= w0 - 0.1 && t <= w1 + 0.1 && (5.2..6.0).contains(&h) {
                return if h > 5.6 {
                    env.trim
                } else {
                    shade(env.trim, 0.8)
                };
            }
            if t >= w0 && t <= w1 && (6.0..14.0).contains(&h) {
                let frame = px.max(0.17);
                let on_frame = t - w0 < frame
                    || w1 - t < frame
                    || !(6.0 + px.max(1.0) * 0.9..14.0 - px.max(1.0) * 0.9).contains(&h);
                let mullion = (t - (w0 + w1) / 2.0).abs() < if hd { 0.06 } else { 0.09 }
                    || (h - 10.0).abs() < if hd { 0.3 } else { 0.5 };
                if on_frame || mullion {
                    return shade(env.trim, if theme == Theme::Day { 0.92 } else { 1.0 });
                }
                let k = ((h - 7.0) / 6.0).clamp(0.0, 1.0);
                let mut c = mix(env.sky_bottom, env.sky_top, k);
                match theme {
                    Theme::Night => {
                        if hash((x as u32) * 131 + (y as u32) * 977).is_multiple_of(if hd {
                            41
                        } else {
                            23
                        }) {
                            c = rgb(0xffeaa8);
                        }
                    }
                    Theme::Day => {
                        let cloud = ((t - (w0 + 0.55)).powi(2) * 6.0 + (h - 11.2).powi(2) * 0.6)
                            < 1.0
                            || (hd
                                && ((t - (w0 + 0.85)).powi(2) * 9.0 + (h - 11.9).powi(2) * 0.9)
                                    < 1.0);
                        if cloud {
                            c = if hd && h < 11.0 {
                                rgb(0xe4f4ff)
                            } else {
                                rgb(0xffffff)
                            };
                        } else if ((x + y) % if hd { 11 } else { 7 }) == 0 {
                            c = mix(c, rgb(0xffffff), 0.45);
                        }
                    }
                }
                return c;
            }
        }
    }

    if left {
        // Wall clock between the whiteboard and the print.
        let (dx, dy) = ((t - 3.95) * TILE_HALF_W, h - 11.6);
        let r = (dx * dx + dy * dy).sqrt();
        if r < 2.2 {
            if r >= 1.6 {
                return rgb(0x5d3a2a);
            }
            let hand = (dx.abs() < px * 0.6 && dy > -0.2 && dy < 1.2)
                || (dy.abs() < px * 0.6 && dx > -0.2 && dx < 0.9);
            return if hand {
                OUTLINE
            } else if r < px * 0.8 {
                rgb(0xb13e53)
            } else {
                rgb(0xf4f4f4)
            };
        }

        // A framed mountain print.
        if (4.4..6.1).contains(&t) && (8.6..14.4).contains(&h) {
            let fw = px.max(0.17);
            let edge = (t - 4.4).min(6.1 - t) < fw
                || !(8.6 + px.max(0.6)..14.4 - px.max(0.6)).contains(&h);
            if edge {
                return rgb(0x5d3a2a);
            }
            let mid = 5.25;
            let peak = 13.0 - (t - mid).abs() * 3.4;
            return if h < peak && h > peak - 1.6 && (t - mid).abs() < 0.45 {
                rgb(0xf4f4f4)
            } else if h < peak {
                if hd && h < peak - 2.6 && (t - mid) > 0.0 {
                    rgb(0x29366f)
                } else {
                    rgb(0x3b5dc9)
                }
            } else if (h - 13.1).abs() < 0.5 && (t - 5.85).abs() < 0.12 {
                rgb(0xb13e53)
            } else if hd && h < 10.4 {
                rgb(0x38b764)
            } else {
                rgb(0xffcd75)
            };
        }
    }

    if h < 6.0 {
        // Wainscot panelling with vertical grooves and a cap rail.
        let groove = (t * 2.0).fract() < if hd { 0.05 } else { 0.1 };
        if h > 5.0 {
            return if hd && h > 5.5 {
                shade(wainscot, 1.4)
            } else {
                shade(wainscot, 1.25)
            };
        }
        return if groove {
            shade(wainscot, 0.8)
        } else {
            wainscot
        };
    }

    // Subtle wallpaper stripes at HD; window light warms the right wall.
    let stripe = if hd && (t * 3.0).fract() < 0.5 {
        0.98
    } else {
        1.0
    };
    let k = if left {
        1.0
    } else {
        0.97 + 0.03 * (h / WALL_H)
    };
    shade(paint, k * stripe)
}

/// Dark outline around the whole diorama (where room pixels meet the backdrop).
fn outline_room(img: &mut RgbaImage, backdrop: Px) {
    let src = img.clone();
    let (w, h) = (img.width() as i32, img.height() as i32);
    for y in 0..h {
        for x in 0..w {
            if src.get_pixel(x as u32, y as u32) != &backdrop {
                continue;
            }
            let touches = [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dy)| {
                let (nx, ny) = (x + dx, y + dy);
                nx >= 0
                    && ny >= 0
                    && nx < w
                    && ny < h
                    && src.get_pixel(nx as u32, ny as u32) != &backdrop
            });
            if touches {
                img.put_pixel(x as u32, y as u32, OUTLINE);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Furniture: isometric boxes with outlines
// ---------------------------------------------------------------------------

struct BoxSpec {
    i0: f32,
    j0: f32,
    di: f32,
    dj: f32,
    z0: f32,
    h: f32,
    top: Px,
    left: Px,
    right: Px,
}

/// Shorthand for a box: footprint `(i0, j0, di, dj)`, base height `z0`, height `h`, and
/// `(top, left side, right side)` colours.
#[allow(clippy::too_many_arguments)]
fn bx(i0: f32, j0: f32, di: f32, dj: f32, z0: f32, h: f32, c: (Px, Px, Px)) -> BoxSpec {
    BoxSpec {
        i0,
        j0,
        di,
        dj,
        z0,
        h,
        top: c.0,
        left: c.1,
        right: c.2,
    }
}

fn flat(c: Px) -> (Px, Px, Px) {
    (c, c, c)
}

fn in_quad(p: (f32, f32), q: &[(f32, f32); 4]) -> bool {
    let mut sign = 0.0f32;
    for k in 0..4 {
        let (a, b) = (q[k], q[(k + 1) % 4]);
        let cross = (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
        if cross.abs() < 1e-6 {
            continue;
        }
        if sign == 0.0 {
            sign = cross.signum();
        } else if cross.signum() != sign {
            return false;
        }
    }
    true
}

fn draw_box(cv: &mut Canvas, b: &BoxSpec) {
    let (i1, j1, z1) = (b.i0 + b.di, b.j0 + b.dj, b.z0 + b.h);
    let p = |i, j, z| project(i, j, z);
    // Left-facing side (plane j = j1).
    cv.fill_quad(
        [
            p(b.i0, j1, b.z0),
            p(i1, j1, b.z0),
            p(i1, j1, z1),
            p(b.i0, j1, z1),
        ],
        b.left,
    );
    // Right-facing side (plane i = i1).
    cv.fill_quad(
        [
            p(i1, b.j0, b.z0),
            p(i1, j1, b.z0),
            p(i1, j1, z1),
            p(i1, b.j0, z1),
        ],
        b.right,
    );
    // Top.
    cv.fill_quad(
        [
            p(b.i0, b.j0, z1),
            p(i1, b.j0, z1),
            p(i1, j1, z1),
            p(b.i0, j1, z1),
        ],
        b.top,
    );
    // At HD, a highlight along the top's front edges gives boxes a bevel.
    if cv.hd() && b.di > 0.12 && b.dj > 0.12 {
        let hi = mix(b.top, rgb(0xffffff), 0.25);
        cv.line(p(b.i0, j1, z1), p(i1, j1, z1), hi);
        cv.line(p(i1, b.j0, z1), p(i1, j1, z1), hi);
    }
}

fn add_outline(img: &mut RgbaImage) {
    let src = img.clone();
    let (w, h) = (img.width() as i32, img.height() as i32);
    for y in 0..h {
        for x in 0..w {
            if src.get_pixel(x as u32, y as u32)[3] != 0 {
                continue;
            }
            let touches = [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dy)| {
                let (nx, ny) = (x + dx, y + dy);
                nx >= 0
                    && ny >= 0
                    && nx < w
                    && ny < h
                    && src.get_pixel(nx as u32, ny as u32)[3] != 0
            });
            if touches {
                img.put_pixel(x as u32, y as u32, OUTLINE);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Prop {
    Whiteboard,
    Desk,
    Racks,
    ToriiBack,
    ToriiFront,
    Sofa,
    Table,
    Plant,
    Lamp,
}

const PROPS: [Prop; 9] = [
    Prop::Whiteboard,
    Prop::Desk,
    Prop::Racks,
    Prop::ToriiBack,
    Prop::ToriiFront,
    Prop::Sofa,
    Prop::Table,
    Prop::Plant,
    Prop::Lamp,
];

struct Furniture {
    prop: Prop,
    layer: RgbaImage,
    depth: f32,
}

fn wood() -> (Px, Px, Px) {
    (rgb(0xb07a4e), rgb(0x8a5a3a), rgb(0x9c6844))
}

/// Dashed run of output pixels across a box face, for seams and handles.
fn seam(cv: &mut Canvas, from: (f32, f32, f32), to: (f32, f32, f32), c: Px) {
    let a = project(from.0, from.1, from.2);
    let b = project(to.0, to.1, to.2);
    cv.line(a, b, c);
}

fn build_prop(prop: Prop, detail: u32) -> (RgbaImage, f32) {
    let mut cv = Canvas::new(detail, TRANSPARENT);
    let hd = cv.hd();
    let depth;
    match prop {
        Prop::Whiteboard => {
            let frame = rgb(0x94b0c2);
            draw_box(
                &mut cv,
                &bx(0.05, 1.3, 0.2, 2.2, 5.0, 9.0, (frame, frame, rgb(0xf4f4f4))),
            );
            draw_box(
                &mut cv,
                &bx(0.25, 1.5, 0.15, 1.8, 5.0, 0.8, flat(rgb(0x566c86))),
            );
            for j in [1.45, 3.25] {
                draw_box(
                    &mut cv,
                    &bx(0.12, j, 0.12, 0.12, 0.0, 5.0, (frame, rgb(0x566c86), frame)),
                );
            }
            add_outline(&mut cv.img);
            // Writing on the board face (plane i = 0.25).
            let ink = [rgb(0x3b5dc9), rgb(0xb13e53), rgb(0x38b764)];
            for (k, (j, z, len)) in [
                (1.6, 12.4, 0.9),
                (1.6, 10.6, 1.3),
                (1.7, 8.8, 0.7),
                (2.75, 8.8, 0.55),
            ]
            .iter()
            .enumerate()
            {
                seam(&mut cv, (0.25, *j, *z), (0.25, j + len, *z), ink[k % 3]);
            }
            if hd {
                // A tiny bar chart and a sticky note.
                for (k, hgt) in [1.2, 2.0, 2.8].iter().enumerate() {
                    let j = 2.75 + k as f32 * 0.18;
                    seam(
                        &mut cv,
                        (0.25, j, 10.0),
                        (0.25, j, 10.0 + hgt),
                        rgb(0xef7d57),
                    );
                }
                draw_box(
                    &mut cv,
                    &bx(0.25, 1.4, 0.02, 0.25, 12.4, 1.4, flat(rgb(0xffcd75))),
                );
            }
            depth = 1.0;
        }
        Prop::Desk => {
            let (top, left, right) = wood();
            let screen = (rgb(0x333c57), rgb(0x1a1c2c), rgb(0x252a40));
            draw_box(
                &mut cv,
                &bx(1.2, 0.15, 2.4, 0.95, 0.0, 6.0, (top, left, right)),
            );
            for i0 in [1.45, 2.45] {
                draw_box(
                    &mut cv,
                    &bx(i0 + 0.28, 0.35, 0.1, 0.1, 6.0, 2.0, flat(screen.0)),
                );
                draw_box(&mut cv, &bx(i0, 0.3, 0.65, 0.15, 8.0, 5.0, screen));
            }
            draw_box(
                &mut cv,
                &bx(
                    1.75,
                    0.7,
                    0.7,
                    0.25,
                    6.0,
                    0.6,
                    (rgb(0xd8dee9), rgb(0x94b0c2), rgb(0x94b0c2)),
                ),
            );
            draw_box(
                &mut cv,
                &bx(
                    3.2,
                    0.55,
                    0.2,
                    0.2,
                    6.0,
                    2.0,
                    (rgb(0xb13e53), rgb(0xef7d57), rgb(0xd0604a)),
                ),
            );
            if hd {
                // A little succulent and a notebook.
                draw_box(
                    &mut cv,
                    &bx(
                        1.25,
                        0.25,
                        0.18,
                        0.18,
                        6.0,
                        1.2,
                        (rgb(0xb06a45), rgb(0xb06a45), rgb(0x8a5034)),
                    ),
                );
                draw_box(
                    &mut cv,
                    &bx(1.27, 0.27, 0.14, 0.14, 7.2, 1.0, flat(rgb(0x38b764))),
                );
                draw_box(
                    &mut cv,
                    &bx(
                        2.75,
                        0.6,
                        0.35,
                        0.3,
                        6.0,
                        0.4,
                        (rgb(0x41a6f6), rgb(0x3b5dc9), rgb(0x3b5dc9)),
                    ),
                );
            }
            add_outline(&mut cv.img);
            if hd {
                // Key rows on the keyboard.
                for (k, jj) in [0.77, 0.85].iter().enumerate() {
                    let mut i = 1.8 + k as f32 * 0.04;
                    while i < 2.4 {
                        let (x, y) = project(i, *jj, 6.6);
                        cv.dot(x, y, rgb(0x94b0c2));
                        i += 0.09;
                    }
                }
            }
            // Drawers on the front face (plane j = 1.1) with handles.
            for z in [2.0, 4.0] {
                seam(&mut cv, (2.6, 1.1, z), (3.55, 1.1, z), shade(left, 0.7));
            }
            for z in [1.0, 3.0, 5.0] {
                let (x, y) = project(3.05, 1.1, z);
                cv.dot(x, y, rgb(0xffcd75));
            }
            depth = 2.4 + 0.6;
        }
        Prop::Racks => {
            for i0 in [4.7, 5.7] {
                draw_box(
                    &mut cv,
                    &bx(
                        i0,
                        0.05,
                        0.9,
                        0.85,
                        0.0,
                        15.0,
                        (rgb(0x566c86), rgb(0x29304a), rgb(0x3a4466)),
                    ),
                );
            }
            add_outline(&mut cv.img);
            // Drive bays and vents on the front faces.
            let bay = rgb(0x1f2338);
            for i0 in [4.7, 5.7] {
                for z in [3.0, 5.5, 8.0, 10.5] {
                    seam(&mut cv, (i0 + 0.12, 0.9, z), (i0 + 0.78, 0.9, z), bay);
                }
                if hd {
                    seam(
                        &mut cv,
                        (i0 + 0.45, 0.9, 0.8),
                        (i0 + 0.45, 0.9, 14.2),
                        shade(rgb(0x29304a), 1.25),
                    );
                }
            }
            depth = 5.65 + 0.45;
        }
        Prop::ToriiBack | Prop::ToriiFront => {
            let red = (rgb(0xe05050), rgb(0xc0404c), rgb(0x92303f));
            let stone = (rgb(0xb4b4bc), rgb(0x74747e), rgb(0x92929c));
            let post_j = if prop == Prop::ToriiBack { 3.9 } else { 5.7 };
            draw_box(&mut cv, &bx(5.9, post_j, 0.3, 0.3, 0.0, 16.0, red));
            draw_box(&mut cv, &bx(5.85, post_j - 0.05, 0.4, 0.4, 0.0, 1.5, stone));
            if prop == Prop::ToriiBack {
                // Tie beam (nuki), top beam (kasagi) with its dark cap, and the name plaque.
                // They live in the back layer so the front post and anyone under the gate
                // overlap them.
                draw_box(&mut cv, &bx(5.92, 3.6, 0.26, 2.9, 12.0, 1.5, red));
                draw_box(&mut cv, &bx(5.85, 3.3, 0.4, 3.5, 16.0, 1.5, red));
                draw_box(
                    &mut cv,
                    &bx(
                        5.82,
                        3.15,
                        0.46,
                        3.8,
                        17.5,
                        1.0,
                        (rgb(0x333c57), rgb(0x1a1c2c), rgb(0x252a40)),
                    ),
                );
                draw_box(
                    &mut cv,
                    &bx(
                        5.97,
                        4.85,
                        0.16,
                        0.4,
                        13.5,
                        2.5,
                        (rgb(0x333c57), rgb(0x1a1c2c), rgb(0x252a40)),
                    ),
                );
                depth = 6.05 + 4.05;
            } else {
                depth = 6.05 + 5.85;
            }
            add_outline(&mut cv.img);
            if prop == Prop::ToriiBack {
                let (x, y) = project(6.13, 5.05, 14.6);
                cv.dot(x, y, rgb(0xffcd75));
                if hd {
                    cv.dot(x, y + 0.5, rgb(0xffcd75));
                }
            }
        }
        Prop::Sofa => {
            let (top, left, right) = (rgb(0x5b7fd6), rgb(0x3b5dc9), rgb(0x2f4aa3));
            draw_box(
                &mut cv,
                &bx(0.1, 4.2, 0.35, 2.4, 0.0, 8.0, (top, left, right)),
            );
            draw_box(
                &mut cv,
                &bx(0.45, 4.2, 0.75, 2.4, 0.0, 3.5, (top, left, right)),
            );
            for j0 in [3.95, 6.6] {
                draw_box(
                    &mut cv,
                    &bx(0.1, j0, 1.1, 0.25, 0.0, 5.0, (top, left, right)),
                );
            }
            // A throw pillow.
            draw_box(
                &mut cv,
                &bx(
                    0.45,
                    6.05,
                    0.3,
                    0.45,
                    3.5,
                    2.5,
                    (rgb(0xffcd75), rgb(0xef7d57), rgb(0xd0604a)),
                ),
            );
            add_outline(&mut cv.img);
            // Seat cushion seams.
            seam(&mut cv, (0.45, 5.4, 3.5), (1.2, 5.4, 3.5), shade(left, 0.8));
            if hd {
                seam(&mut cv, (0.1, 5.4, 7.5), (0.45, 5.4, 7.5), shade(left, 0.8));
            }
            depth = 0.5 + 4.2;
        }
        Prop::Table => {
            draw_box(&mut cv, &bx(1.7, 5.0, 0.6, 1.0, 0.0, 3.0, wood()));
            draw_box(
                &mut cv,
                &bx(
                    1.85,
                    5.2,
                    0.2,
                    0.2,
                    3.0,
                    1.5,
                    (rgb(0xf4f4f4), rgb(0xc2c2d1), rgb(0xdadae6)),
                ),
            );
            if hd {
                draw_box(
                    &mut cv,
                    &bx(
                        1.85,
                        5.55,
                        0.3,
                        0.35,
                        3.0,
                        0.5,
                        (rgb(0xb13e53), rgb(0x8f2f43), rgb(0x8f2f43)),
                    ),
                );
            }
            add_outline(&mut cv.img);
            depth = 2.0 + 5.5;
        }
        Prop::Plant => {
            draw_box(
                &mut cv,
                &bx(
                    0.25,
                    0.25,
                    0.5,
                    0.5,
                    0.0,
                    4.0,
                    (rgb(0x5d3a2a), rgb(0xb06a45), rgb(0x8a5034)),
                ),
            );
            // Leafy crown: a few overlapping ellipses shaded from light (top) to dark.
            let (cx, cy) = project(0.5, 0.5, 4.0);
            let leaves = [rgb(0x257179), rgb(0x38b764), rgb(0xa7f070)];
            for (k, (ox, oy, rx, ry)) in [
                (0.0, -4.5, 3.2, 3.2),
                (-1.6, -6.2, 2.2, 2.0),
                (1.5, -6.6, 2.0, 2.1),
                (0.0, -8.2, 1.8, 1.6),
            ]
            .iter()
            .enumerate()
            {
                cv.ellipse((cx + ox, cy + oy), (*rx, *ry), |p, bx_, by_| {
                    let n = hash((bx_ * 7.0) as u32 * 31 + (by_ * 7.0) as u32 * 7 + k as u32);
                    let tone = if by_ < cy + oy - ry * 0.3 && !n.is_multiple_of(3) {
                        2
                    } else if n.is_multiple_of(4) {
                        0
                    } else {
                        1
                    };
                    *p = leaves[tone];
                });
            }
            add_outline(&mut cv.img);
            depth = 1.0;
        }
        Prop::Lamp => {
            draw_box(
                &mut cv,
                &bx(0.3, 6.85, 0.08, 0.08, 0.0, 13.0, flat(rgb(0x333c57))),
            );
            draw_box(
                &mut cv,
                &bx(0.22, 6.77, 0.24, 0.24, 0.0, 0.6, flat(rgb(0x333c57))),
            );
            draw_box(
                &mut cv,
                &bx(
                    0.1,
                    6.65,
                    0.45,
                    0.45,
                    12.0,
                    3.0,
                    (rgb(0xfff1c2), rgb(0xffcd75), rgb(0xf0b860)),
                ),
            );
            add_outline(&mut cv.img);
            depth = 0.3 + 6.85;
        }
    }
    (cv.img, depth)
}

/// Things that glow and animate on top of a prop, drawn untinted.
fn draw_prop_fx(cv: &mut Canvas, prop: Prop, tick: usize, theme: Theme, alert: bool) {
    let hd = cv.hd();
    match prop {
        Prop::Desk => {
            // Scrolling code on both monitors (screen plane j = 0.45).
            let colors = [rgb(0x73eff7), rgb(0xa7f070), rgb(0xffcd75), rgb(0xf4f4f4)];
            let (rows, step, dz) = if hd { (6, 0.085, 0.7) } else { (3, 0.17, 1.4) };
            for (m, i0) in [1.45, 2.45].iter().enumerate() {
                for row in 0..rows {
                    let seed = hash((tick / 8) as u32 + row as u32 * 17 + m as u32 * 101);
                    let indent = if hd { (seed >> 4) % 3 } else { 0 } as f32;
                    let len = if hd {
                        2 + (seed % 5) as usize
                    } else {
                        1 + (seed % 3) as usize
                    };
                    for k in 0..len {
                        let (x, y) = project(
                            i0 + 0.1 + (indent + k as f32) * step,
                            0.46,
                            12.2 - row as f32 * dz,
                        );
                        cv.dot(x, y, colors[(seed as usize + k) % 4]);
                    }
                }
                if hd && (tick / 15).is_multiple_of(2) {
                    // Blinking cursor.
                    let (x, y) = project(i0 + 0.1, 0.46, 12.2 - rows as f32 * dz);
                    cv.dot(x, y, rgb(0xf4f4f4));
                }
            }
        }
        Prop::Racks => {
            let (rows, cols) = if hd { (10, 3) } else { (6, 2) };
            for (r, i0) in [4.7, 5.7].iter().enumerate() {
                for row in 0..rows {
                    for col in 0..cols {
                        let seed = hash((tick / 6) as u32 * 31 + (r * 64 + row * 8 + col) as u32);
                        let c = match seed % 7 {
                            0 => rgb(0xffcd75),
                            1 | 2 => rgb(0x1f6b3a),
                            _ => rgb(0x38d96a),
                        };
                        let (ci, z) = if hd {
                            (i0 + 0.16 + col as f32 * 0.1, 13.6 - row as f32 * 1.3)
                        } else {
                            (i0 + 0.2 + col as f32 * 0.35, 13.0 - row as f32 * 2.2)
                        };
                        let (x, y) = project(ci, 0.9, z);
                        cv.dot(x, y, c);
                    }
                }
            }
        }
        Prop::ToriiFront if alert => {
            // Paper lantern hanging from the tie beam, pulsing while someone waits.
            let (x, y) = project(6.05, 4.95, 11.5);
            let on = tick % 20 < 12;
            let c = if on { rgb(0xffcd75) } else { rgb(0xef7d57) };
            cv.ellipse((x, y + 1.6), (1.5, 1.6), |p, _, _| *p = c);
            cv.block(x, y - 0.5, OUTLINE);
            cv.block(x - 0.5, y + 3.0, OUTLINE);
            if hd {
                cv.line((x - 1.2, y + 1.6), (x + 1.2, y + 1.6), shade(c, 0.8));
            }
        }
        Prop::Table => {
            // Coffee steam.
            let (x, y) = project(1.95, 5.3, 5.5);
            let phase = (tick / 6) % 3;
            let c = if theme == Theme::Day {
                rgb(0xffffff)
            } else {
                rgb(0x94b0c2)
            };
            for k in 0..3usize {
                let dx = if (phase + k).is_multiple_of(2) {
                    0.0
                } else {
                    0.5
                };
                let dy = k as f32 * 1.2 + (phase % 2) as f32 * 0.5;
                if hd {
                    cv.dot(x + dx, y - dy, c);
                } else if k < 2 {
                    cv.block(x + dx.round(), y - (dy * 1.6).round(), c);
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Characters
// ---------------------------------------------------------------------------

const HEAD_FRONT: [&str; 7] = [
    "..oooooo..",
    ".ohhhhHho.",
    "ohhhhhhHho",
    "ohdsssssho",
    "ohssesseso",
    ".osssssso.",
    "..oSSSSo..",
];
const HEAD_FRONT_BLINK_ROW: &str = "ohssSsssSo";
const HEAD_BACK: [&str; 7] = [
    "..oooooo..",
    ".ohhhhHho.",
    "ohhhhhhHho",
    "ohhhhhhhho",
    "ohhhhhhhdo",
    ".odhhhhdo.",
    "..oSSSSo..",
];
const BODY_SIDE: [&str; 4] = [".occcccco.", "occcccCcco", "occcccCcco", "osccccccso"];
const BODY_TYPE_A: [&str; 4] = [".occcccco.", "oscccccCco", "occcccCcco", ".occcccco."];
const BODY_TYPE_B: [&str; 4] = [".occcccco.", "occcccCcso", "occcccCcco", ".occcccco."];
const LEGS_STAND: [&str; 3] = [".oppppppo.", ".opo..opo.", ".ooo..ooo."];
const LEGS_STEP_A: [&str; 3] = [".oppppppo.", ".opo..oo..", ".ooo......"];
const LEGS_STEP_B: [&str; 3] = [".oppppppo.", "..oo..opo.", "......ooo."];
const LEGS_SIT: [&str; 3] = [".oppppppo.", ".oooooooo.", ".........."];

// HD (20x28) hand-drawn character parts: head rows 0-13, body 14-21, legs 22-27.
const HD_HEAD_FRONT: [&str; 14] = [
    ".....oooooooooo.....",
    "...oohhhhhhhhhhoo...",
    "..ohhhhhhhhhhhHHho..",
    ".ohhhhhhhhhhhhhHHho.",
    ".ohhhhhhhhhhhhhhhho.",
    "ohhhhhhhhhhhhhhhhhho",
    "ohhdhhhhdhhhhhdhhhho",
    "ohdsdsshsdssssdsshdo",
    "ohssssssssssssssssdo",
    "ohssssswessssswessho",
    "odssssseessssseessdo",
    ".odbbsseessssseebbo.",
    "..oSsssssssmsssSoo..",
    "...ooSSSSSSSSSSoo...",
];
const HD_HEAD_BACK: [&str; 14] = [
    ".....oooooooooo.....",
    "...oohhhhhhhhhhoo...",
    "..ohhhhhhhhhhhHHho..",
    ".ohhhhhhhHHhhhhHHho.",
    ".ohhhhhhHHhhhhhhhho.",
    "ohhhhhhhhhhhhhhhhhho",
    "ohhhhhhhhhhhhhhhhhho",
    "ohhhhhhhhhhhhhhhhhdo",
    "ohdhhhhhhhhhhhhhhhdo",
    "ohdhhhhhhhhhhhhhhddo",
    "oddhhhhhhhhhhhhhhddo",
    ".odddhhhhhhhhhhddo..",
    "..ooddddddddddddo...",
    "....ooSSSSSSSSoo....",
];
const HD_BODY_SIDE: [&str; 8] = [
    "....oooccccccooo....",
    "...occcLLcccccCCo...",
    "..occcLccccccccCCo..",
    ".occoccccccccccoCCo.",
    ".occoccccccccccoCCo.",
    ".ocCoccccccccccoCco.",
    ".ossoCcccccccCCosso.",
    "..oo.oCCCCCCCCo.oo..",
];
const HD_BODY_TYPE_A: [&str; 8] = [
    "....oooccccccooo....",
    "...occcLLcccccCCo...",
    "..occcLccccccccCCo..",
    "..ocsscccccccccCCo..",
    "..oosscccccccccCo...",
    "...occccccccccCCo...",
    "...oCcccccccccCCo...",
    "....oCCCCCCCCCCo....",
];
const HD_BODY_TYPE_B: [&str; 8] = [
    "....oooccccccooo....",
    "...occcLLcccccCCo...",
    "..occcLccccccccCCo..",
    "..occcccccccccsso...",
    "...occccccccccssoo..",
    "...occccccccccCCo...",
    "...oCcccccccccCCo...",
    "....oCCCCCCCCCCo....",
];
const HD_LEGS_STAND: [&str; 6] = [
    ".....oppppppppo.....",
    ".....oppPoopPpo.....",
    ".....oppo..oppo.....",
    ".....oppo..oppo.....",
    "....offFo..offFo....",
    "....ooooo..ooooo....",
];
const HD_LEGS_STEP_A: [&str; 6] = [
    ".....oppppppppo.....",
    ".....oppPoopPpo.....",
    ".....oppo..oppo.....",
    ".....oppo..offFo....",
    "....offFo..ooooo....",
    "....ooooo...........",
];
const HD_LEGS_STEP_B: [&str; 6] = [
    ".....oppppppppo.....",
    ".....oppPoopPpo.....",
    ".....oppo..oppo.....",
    "....offFo..oppo.....",
    "....ooooo..offFo....",
    "...........ooooo....",
];
const HD_LEGS_SIT: [&str; 6] = [
    ".....oppppppppo.....",
    "....oppppppppppo....",
    "....ooffFoooffFo....",
    ".....ooooo.ooooo....",
    "....................",
    "....................",
];
const HD_BLINK_ROWS: [(usize, &str); 2] =
    [(9, "ohssssssssssssssssho"), (10, "odssssssssssssssssdo")];

const ALERT_BUBBLE: [&str; 7] = [
    "ooooo", "owrwo", "owrwo", "owwwo", "owrwo", "ooooo", ".oo..",
];

#[derive(Clone, Copy)]
pub struct AgentLook {
    pub hair: Px,
    pub shirt: Px,
    pub skin: Px,
    /// Long hair over the shoulders (HD only).
    pub long_hair: bool,
}

impl AgentLook {
    /// A configured agent's look: its hair and outfit colours, with the skin tone picked
    /// from its id so it stays the same between runs.
    pub fn from_colors(id: &str, hair: [u8; 3], shirt: [u8; 3], long_hair: bool) -> Self {
        let base = Self::for_id(id);
        let px = |[r, g, b]: [u8; 3]| Rgba([r, g, b, 255]);
        Self {
            hair: px(hair),
            shirt: px(shirt),
            skin: base.skin,
            long_hair,
        }
    }

    /// Stable colours per agent id; unknown ids get a deterministic look from a hash.
    pub fn for_id(id: &str) -> Self {
        let skin_tones = [rgb(0xf6cba7), rgb(0xe0a87e), rgb(0xb97a56), rgb(0x8d5a3b)];
        match id {
            "sora" => Self {
                hair: rgb(0x29366f),
                shirt: rgb(0x41a6f6),
                skin: skin_tones[0],
                long_hair: false,
            },
            "mina" => Self {
                hair: rgb(0x5d275d),
                shirt: rgb(0xef7d57),
                skin: skin_tones[1],
                long_hair: true,
            },
            "ren" => Self {
                hair: rgb(0x333c57),
                shirt: rgb(0x38b764),
                skin: skin_tones[0],
                long_hair: false,
            },
            _ => {
                let h = hash_str(id);
                let hairs = [
                    rgb(0x1a1c2c),
                    rgb(0x5d275d),
                    rgb(0x8a5a3a),
                    rgb(0xffcd75),
                    rgb(0xb13e53),
                    rgb(0x566c86),
                ];
                let shirts = [
                    rgb(0x41a6f6),
                    rgb(0xef7d57),
                    rgb(0x38b764),
                    rgb(0xb13e53),
                    rgb(0xffcd75),
                    rgb(0x73eff7),
                    rgb(0xa7f070),
                    rgb(0x3b5dc9),
                ];
                Self {
                    hair: hairs[(h % 6) as usize],
                    shirt: shirts[((h >> 8) % 8) as usize],
                    skin: skin_tones[((h >> 16) % 4) as usize],
                    long_hair: (h >> 24).is_multiple_of(3),
                }
            }
        }
    }

    fn color(&self, ch: char) -> Option<Px> {
        Some(match ch {
            'o' => OUTLINE,
            'h' => self.hair,
            'H' => mix(self.hair, rgb(0xffffff), 0.35),
            'd' => shade(self.hair, 0.7),
            's' => self.skin,
            'S' => shade(self.skin, 0.82),
            'e' => OUTLINE,
            'c' => self.shirt,
            'C' => shade(self.shirt, 0.78),
            'p' => rgb(0x333c57),
            'w' => rgb(0xf4f4f4),
            'r' => rgb(0xb13e53),
            'L' => mix(self.shirt, rgb(0xffffff), 0.35),
            'P' => rgb(0x242a40),
            'f' => rgb(0x5a3c32),
            'F' => rgb(0x96705a),
            'b' => mix(self.skin, rgb(0xff7b9c), 0.45),
            'm' => rgb(0xaa4650),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pose {
    Idle,
    Walk,
    Work,
    Sit,
}

fn paint_map(img: &mut RgbaImage, rows: &[&str], x0: i32, y0: i32, look: &AgentLook) {
    for (dy, row) in rows.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            if let Some(c) = look.color(ch) {
                put(img, x0 + dx as i32, y0 + dy as i32, c);
            }
        }
    }
}

/// Scale2x (EPX): doubles a pixel-art image, rounding diagonal edges instead of making
/// blocky stairs.
fn scale2x(src: &RgbaImage) -> RgbaImage {
    let (w, h) = (src.width() as i32, src.height() as i32);
    // Out-of-range neighbours repeat the edge pixel, so borders are left untouched.
    let at = |x: i32, y: i32| *src.get_pixel(x.clamp(0, w - 1) as u32, y.clamp(0, h - 1) as u32);
    let mut out = RgbaImage::from_pixel(src.width() * 2, src.height() * 2, TRANSPARENT);
    for y in 0..h {
        for x in 0..w {
            let p = at(x, y);
            let (a, b, c, d) = (at(x, y - 1), at(x + 1, y), at(x - 1, y), at(x, y + 1));
            let e0 = if c == a && c != d && a != b { a } else { p };
            let e1 = if a == b && a != c && b != d { b } else { p };
            let e2 = if d == c && d != b && c != a { c } else { p };
            let e3 = if b == d && b != a && d != c { d } else { p };
            let (ox, oy) = (x as u32 * 2, y as u32 * 2);
            out.put_pixel(ox, oy, e0);
            out.put_pixel(ox + 1, oy, e1);
            out.put_pixel(ox, oy + 1, e2);
            out.put_pixel(ox + 1, oy + 1, e3);
        }
    }
    out
}

/// Renders one character frame: 10x14 at `hd = false`, 20x28 with a detailed face at HD.
/// `front` selects the face-visible view.
pub fn character_frame(
    look: &AgentLook,
    pose: Pose,
    front: bool,
    flip: bool,
    tick: usize,
    hd: bool,
) -> RgbaImage {
    let blink = front && (tick % 90) < 4;
    let head: Vec<&str> = if front {
        let mut h = HEAD_FRONT.to_vec();
        if blink {
            h[4] = HEAD_FRONT_BLINK_ROW;
        }
        h
    } else {
        HEAD_BACK.to_vec()
    };
    let step = (tick / 4) % 4;
    let body: [&str; 4] = match pose {
        Pose::Work if (tick / 5).is_multiple_of(2) => BODY_TYPE_A,
        Pose::Work => BODY_TYPE_B,
        _ => BODY_SIDE,
    };
    let legs = match pose {
        Pose::Walk => match step {
            1 => LEGS_STEP_A,
            3 => LEGS_STEP_B,
            _ => LEGS_STAND,
        },
        Pose::Sit => LEGS_SIT,
        _ => LEGS_STAND,
    };
    // Bob: lift the upper body on passing frames while walking, breathe slowly when idle.
    let bob = match pose {
        Pose::Walk if step % 2 == 1 => 1,
        Pose::Idle | Pose::Sit if (tick / 20) % 2 == 1 => 1,
        _ => 0,
    };

    let mut img = RgbaImage::from_pixel(SPRITE_W, SPRITE_H, TRANSPARENT);
    paint_map(&mut img, &legs, 0, 11, look);
    paint_map(&mut img, &body, 0, 7 + bob, look);
    paint_map(&mut img, &head, 0, bob, look);

    if hd {
        img = character_frame_hd(look, pose, front, blink, step, bob, tick);
    }

    if flip {
        imageops::flip_horizontal(&img)
    } else {
        img
    }
}

fn character_frame_hd(
    look: &AgentLook,
    pose: Pose,
    front: bool,
    blink: bool,
    step: usize,
    bob: i32,
    tick: usize,
) -> RgbaImage {
    let head: Vec<&str> = if front {
        let mut h = HD_HEAD_FRONT.to_vec();
        if blink {
            for (row, text) in HD_BLINK_ROWS {
                h[row] = text;
            }
        }
        h
    } else {
        HD_HEAD_BACK.to_vec()
    };
    let body: [&str; 8] = match pose {
        Pose::Work if (tick / 5).is_multiple_of(2) => HD_BODY_TYPE_A,
        Pose::Work => HD_BODY_TYPE_B,
        _ => HD_BODY_SIDE,
    };
    let legs = match pose {
        Pose::Walk => match step {
            1 => HD_LEGS_STEP_A,
            3 => HD_LEGS_STEP_B,
            _ => HD_LEGS_STAND,
        },
        Pose::Sit => HD_LEGS_SIT,
        _ => HD_LEGS_STAND,
    };
    let mut img = RgbaImage::from_pixel(SPRITE_W * 2, SPRITE_H * 2, TRANSPARENT);
    paint_map(&mut img, &legs, 0, 22, look);
    paint_map(&mut img, &body, 0, 14 + bob, look);
    if look.long_hair && !front {
        // Hair falling down the back, drawn over the shirt and under nothing.
        for y in 10..18 {
            // Tapers towards the ends so the shoulders still show.
            let inset = if y >= 16 { 6 } else { 4 };
            for x in inset..(20 - inset) {
                let edge = x == inset || x == 19 - inset;
                let c = if edge {
                    OUTLINE
                } else if x == inset + 1 || x == 18 - inset {
                    shade(look.hair, 0.75)
                } else {
                    look.hair
                };
                put(&mut img, x, y + bob, c);
            }
        }
        for x in 7..13 {
            put(&mut img, x, 18 + bob, OUTLINE);
        }
    }
    paint_map(&mut img, &head, 0, bob, look);
    if look.long_hair && front {
        // Locks framing the face and falling over the shoulders.
        for y in 10..19 {
            for (x, c) in [
                (0, OUTLINE),
                (1, look.hair),
                (2, shade(look.hair, 0.75)),
                (17, shade(look.hair, 0.75)),
                (18, look.hair),
                (19, OUTLINE),
            ] {
                put(&mut img, x, y + bob, c);
            }
        }
        for x in [0, 1, 2, 17, 18, 19] {
            put(&mut img, x, 19 + bob, OUTLINE);
        }
    }
    img
}

/// What the scene needs to know about one agent.
pub struct AgentSprite {
    pub look: AgentLook,
    pub pos: (f32, f32),
    pub pose: Pose,
    pub front: bool,
    pub flip: bool,
    pub alert: bool,
    /// Being inspected: a light ring is drawn on the floor around the feet.
    pub focused: bool,
}

// ---------------------------------------------------------------------------
// Scene
// ---------------------------------------------------------------------------

/// Detail levels: 1 = native 96x64 (half-block terminals), 2 = HD 192x128 (graphics terminals).
pub const MAX_DETAIL: u32 = 2;

pub struct Scene {
    theme: Theme,
    detail: u32,
    room: RgbaImage,
    furniture: Vec<Furniture>,
    custom_bg: Option<RgbaImage>,
}

impl Scene {
    pub fn new(theme: Theme, custom_bg: Option<RgbaImage>) -> Self {
        let mut s = Self {
            theme,
            detail: 1,
            room: RgbaImage::new(1, 1),
            furniture: vec![],
            custom_bg,
        };
        s.rebuild();
        s
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    pub fn set_theme(&mut self, theme: Theme) {
        if theme != self.theme {
            self.theme = theme;
            self.rebuild();
        }
    }

    pub fn set_detail(&mut self, detail: u32) {
        let detail = detail.clamp(1, MAX_DETAIL);
        if detail != self.detail {
            self.detail = detail;
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        let d = self.detail;
        if let Some(bg) = &self.custom_bg {
            self.room = imageops::resize(bg, BASE_W * d, BASE_H * d, imageops::FilterType::Nearest);
            self.furniture.clear();
            return;
        }
        self.room = draw_room(self.theme, d);
        let tint = self.theme.tint();
        self.furniture = PROPS
            .into_iter()
            .map(|prop| {
                let (mut layer, depth) = build_prop(prop, d);
                if prop != Prop::Lamp {
                    tint_image(&mut layer, tint);
                }
                Furniture { prop, layer, depth }
            })
            .collect();
    }

    /// Composes the full frame at `BASE_W * detail` x `BASE_H * detail`.
    pub fn compose(&self, agents: &[AgentSprite], tick: usize) -> RgbaImage {
        let mut cv = Canvas {
            img: self.room.clone(),
            d: self.detail as f32,
        };
        let hd = cv.hd();
        let any_alert = agents.iter().any(|a| a.alert);

        enum Item<'a> {
            Prop(&'a Furniture),
            Agent(&'a AgentSprite),
        }
        let mut items: Vec<(f32, Item)> = self
            .furniture
            .iter()
            .map(|f| (f.depth, Item::Prop(f)))
            .collect();
        for a in agents {
            items.push((a.pos.0 + a.pos.1, Item::Agent(a)));
        }
        items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        let tint = self.theme.tint();
        let dd = self.detail as i64;
        for (_, item) in items {
            match item {
                Item::Prop(f) => {
                    imageops::overlay(&mut cv.img, &f.layer, 0, 0);
                    draw_prop_fx(&mut cv, f.prop, tick, self.theme, any_alert);
                }
                Item::Agent(a) => {
                    let (fx, fy) = project(a.pos.0, a.pos.1, 0.0);
                    let (fx, fy) = (fx.round(), fy.round());
                    if a.focused {
                        draw_spotlight(&mut cv, (fx, fy - 0.3));
                    }
                    // Soft contact shadow.
                    cv.ellipse((fx, fy - 0.3), (3.6, 1.3), |p, _, _| *p = shade(*p, 0.65));
                    let mut frame = character_frame(&a.look, a.pose, a.front, a.flip, tick, hd);
                    tint_image(
                        &mut frame,
                        [tint[0].max(0.8), tint[1].max(0.8), tint[2].max(0.9)],
                    );
                    let sit = if a.pose == Pose::Sit { 2 } else { 0 };
                    let left = (fx as i64 - SPRITE_W as i64 / 2) * dd;
                    let top = (fy as i64 - SPRITE_H as i64 + 1 - sit) * dd;
                    imageops::overlay(&mut cv.img, &frame, left, top);
                    if a.alert && tick % 16 < 11 {
                        let mut bubble = RgbaImage::from_pixel(5, 7, TRANSPARENT);
                        paint_map(&mut bubble, &ALERT_BUBBLE, 0, 0, &a.look);
                        if hd {
                            bubble = scale2x(&bubble);
                        }
                        imageops::overlay(&mut cv.img, &bubble, left + 7 * dd, top - 7 * dd);
                    }
                }
            }
        }

        // The inspected agent's marker goes on last, so furniture in front (the desk, the
        // gate) can hide its floor ring but never this.
        for a in agents.iter().filter(|a| a.focused) {
            let (fx, fy) = project(a.pos.0, a.pos.1, 0.0);
            let sit = if a.pose == Pose::Sit { 2 } else { 0 };
            let head = fy.round() as i64 - SPRITE_H as i64 + 1 - sit;
            let mut mark = RgbaImage::from_pixel(7, 4, TRANSPARENT);
            for (y, row) in FOCUS_MARK.iter().enumerate() {
                for (x, ch) in row.chars().enumerate() {
                    let c = match ch {
                        'o' => OUTLINE,
                        'y' => SPOTLIGHT,
                        _ => continue,
                    };
                    mark.put_pixel(x as u32, y as u32, c);
                }
            }
            if hd {
                mark = scale2x(&mark);
            }
            imageops::overlay(
                &mut cv.img,
                &mark,
                (fx.round() as i64 - 3) * dd,
                (head - 5) * dd,
            );
        }

        if self.theme == Theme::Night && self.custom_bg.is_none() {
            let (lx, ly) = project(0.33, 6.88, 13.0);
            glow(&mut cv, (lx, ly), 18.0, [255.0, 190.0, 110.0], 0.35);
            let (mx, my) = project(2.4, 0.6, 10.0);
            glow(&mut cv, (mx, my), 12.0, [115.0, 239.0, 247.0], 0.22);
            if any_alert {
                let (gx, gy) = project(6.05, 4.95, 10.0);
                let pulse = if tick % 20 < 12 { 0.35 } else { 0.2 };
                glow(&mut cv, (gx, gy), 10.0, [255.0, 140.0, 90.0], pulse);
            }
        }
        cv.img
    }
}

/// Additive radial light, quantised into bands so it stays pixel-art-like.
fn glow(cv: &mut Canvas, at: (f32, f32), radius: f32, color: [f32; 3], strength: f32) {
    let bands = if cv.hd() { 6.0 } else { 4.0 };
    cv.ellipse(at, (radius, radius), |p, x, y| {
        let d = ((x - at.0).powi(2) + (y - at.1).powi(2)).sqrt() / radius;
        let k = (((1.0 - d) * bands).ceil() / bands) * strength;
        for c in 0..3 {
            p[c] = (p[c] as f32 + color[c] * k * (p[c] as f32 / 255.0 + 0.25)).min(255.0) as u8;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIONS: [Station; 5] = [
        Station::Whiteboard,
        Station::DevDesk,
        Station::ServerRack,
        Station::ApprovalGate,
        Station::Lounge,
    ];

    #[test]
    fn every_station_has_room_for_five_apart() {
        for st in STATIONS {
            let spots: Vec<(f32, f32)> =
                (0..STATION_SLOTS).map(|k| station_spot(st, k).0).collect();
            for (a, p) in spots.iter().enumerate() {
                for (b, q) in spots.iter().enumerate().skip(a + 1) {
                    let d = ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt();
                    assert!(
                        d >= MIN_SLOT_GAP,
                        "{st:?} slots {a} and {b} are {d:.2} apart"
                    );
                }
            }
        }
    }

    #[test]
    fn station_spots_are_inside_the_room_and_walkable() {
        for st in STATIONS {
            for slot in 0..STATION_SLOTS {
                let ((i, j), _) = station_spot(st, slot);
                assert!(
                    (0.0..ROOM_TILES).contains(&i) && (0.0..ROOM_TILES).contains(&j),
                    "{st:?} {slot}"
                );
                assert!(
                    !blocked(i, j),
                    "{st:?} slot {slot} at ({i},{j}) is inside furniture"
                );
            }
        }
    }

    #[test]
    fn paths_avoid_furniture() {
        for a in STATIONS {
            for b in STATIONS {
                for (from_slot, to_slot) in (0..STATION_SLOTS).map(|k| (k, STATION_SLOTS - 1 - k)) {
                    let from = station_spot(a, from_slot).0;
                    let path = find_path(from, station_spot(b, to_slot).0);
                    let mut prev = from;
                    for p in &path {
                        assert!(
                            line_clear(prev, *p),
                            "{a:?} {from_slot} -> {b:?} {to_slot} crosses furniture at {prev:?}->{p:?}"
                        );
                        prev = *p;
                    }
                    assert_eq!(path.last(), Some(&station_spot(b, to_slot).0));
                }
            }
        }
    }

    #[test]
    fn character_frames_have_expected_size_and_are_not_empty() {
        let look = AgentLook::for_id("someone-new");
        for hd in [false, true] {
            let k = if hd { 2 } else { 1 };
            for pose in [Pose::Idle, Pose::Walk, Pose::Work, Pose::Sit] {
                for tick in 0..8 {
                    let f = character_frame(&look, pose, tick % 2 == 0, tick % 3 == 0, tick, hd);
                    assert_eq!((f.width(), f.height()), (SPRITE_W * k, SPRITE_H * k));
                    assert!(f.pixels().filter(|p| p[3] != 0).count() > 60 * (k * k) as usize);
                }
            }
        }
    }

    #[test]
    fn scale2x_keeps_flat_areas_and_doubles_size() {
        let src = RgbaImage::from_pixel(3, 2, rgb(0x123456));
        let out = scale2x(&src);
        assert_eq!((out.width(), out.height()), (6, 4));
        assert!(out.pixels().all(|p| *p == rgb(0x123456)));
    }

    #[test]
    fn unknown_agents_get_a_stable_look() {
        let a = AgentLook::for_id("claude-review");
        let b = AgentLook::for_id("claude-review");
        assert_eq!((a.hair, a.shirt, a.skin), (b.hair, b.shirt, b.skin));
    }

    #[test]
    fn an_inspected_agent_stands_in_a_lighter_ring() {
        // No furniture in front, so the ring shows.
        const OPEN_FLOOR: (f32, f32) = (4.5, 4.5);
        let scene = Scene::new(Theme::Night, None);
        let sprite = |focused| AgentSprite {
            look: AgentLook::for_id("sora"),
            pos: OPEN_FLOOR,
            pose: Pose::Idle,
            front: true,
            flip: false,
            alert: false,
            focused,
        };
        let plain = scene.compose(&[sprite(false)], 0);
        let lit = scene.compose(&[sprite(true)], 0);
        let luma = |img: &RgbaImage| -> u64 {
            img.pixels()
                .map(|p| p[0] as u64 + p[1] as u64 + p[2] as u64)
                .sum()
        };
        assert!(luma(&lit) > luma(&plain), "the ring brightens the floor");
    }

    #[test]
    fn compose_size_follows_detail_in_both_themes() {
        for theme in [Theme::Day, Theme::Night] {
            for detail in 1..=MAX_DETAIL {
                let mut scene = Scene::new(theme, None);
                scene.set_detail(detail);
                let agents = [AgentSprite {
                    look: AgentLook::for_id("sora"),
                    pos: (3.6, 3.1),
                    pose: Pose::Work,
                    front: false,
                    flip: true,
                    alert: true,
                    focused: false,
                }];
                let img = scene.compose(&agents, 7);
                assert_eq!(
                    (img.width(), img.height()),
                    (BASE_W * detail, BASE_H * detail)
                );
            }
        }
    }
}
