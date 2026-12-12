//! Procedural pixel-art diorama of the office.
//!
//! The whole scene is drawn at a fixed native resolution (`BASE_W` x `BASE_H`) and later
//! upscaled by an integer factor, so pixels stay crisp at any terminal size.
//!
//! Room coordinates are isometric tile coordinates `(i, j)` in `[0, ROOM_TILES]`:
//! `i` runs from the top corner towards the right corner, `j` from the top corner towards
//! the left corner. The two back walls stand on the `i = 0` (left) and `j = 0` (right) edges.

use image::{imageops, Rgba, RgbaImage};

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

/// Where an agent stands at a station, in tile coordinates, and which way it faces there.
pub fn station_spot(station: &str, slot: usize) -> ((f32, f32), crate::studio_renderer::Facing) {
    use crate::studio_renderer::Facing::*;
    match station {
        "Whiteboard" => (
            (
                0.85 + 0.2 * (slot % 2) as f32,
                2.6 + 0.8 * (slot % 2) as f32,
            ),
            UpLeft,
        ),
        "DevDesk" => ((2.75 - 1.0 * (slot % 2) as f32, 1.75), UpRight),
        "ServerRack" => ((5.15 + 0.95 * (slot % 2) as f32, 1.55), UpRight),
        "ApprovalGate" => (
            if slot.is_multiple_of(2) {
                (6.05, 4.95)
            } else {
                (6.55, 5.7)
            },
            DownRight,
        ),
        _ => {
            let k = slot % 3;
            ((1.05, 4.75 + 0.7 * k as f32), DownRight)
        }
    }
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
// Room (floor + walls)
// ---------------------------------------------------------------------------

fn draw_room(theme: Theme) -> RgbaImage {
    let env = theme.env();
    let mut img = RgbaImage::from_pixel(BASE_W, BASE_H, env.backdrop);

    for y in 0..BASE_H as i32 {
        for x in 0..BASE_W as i32 {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (i, j) = unproject(fx, fy);

            if (0.0..ROOM_TILES).contains(&i) && (0.0..ROOM_TILES).contains(&j) {
                img.put_pixel(x as u32, y as u32, floor_px(&env, i, j));
                continue;
            }

            // Floor slab below the two front edges, so the room reads as a little box.
            let (_, ey_front_l) = project(fx_to_i_on_j_edge(fx), ROOM_TILES, 0.0);
            let (_, ey_front_r) = project(ROOM_TILES, fx_to_j_on_i_edge(fx), 0.0);
            if fx <= ORIGIN_X
                && fx >= project(0.0, ROOM_TILES, 0.0).0
                && fy > ey_front_l
                && fy <= ey_front_l + SLAB_H
            {
                img.put_pixel(x as u32, y as u32, env.slab_side);
                continue;
            }
            if fx > ORIGIN_X
                && fx <= project(ROOM_TILES, 0.0, 0.0).0
                && fy > ey_front_r
                && fy <= ey_front_r + SLAB_H
            {
                img.put_pixel(x as u32, y as u32, env.slab);
                continue;
            }

            // Back walls.
            if fx <= ORIGIN_X && fx >= project(0.0, ROOM_TILES, 0.0).0 {
                let t = (ORIGIN_X - fx) / TILE_HALF_W; // position along wall (= j)
                let ey = project(0.0, t, 0.0).1;
                let h = ey - fy;
                if (0.0..WALL_H).contains(&h) {
                    img.put_pixel(x as u32, y as u32, wall_px(&env, true, t, h, theme, x, y));
                }
            } else if fx > ORIGIN_X && fx <= project(ROOM_TILES, 0.0, 0.0).0 {
                let t = (fx - ORIGIN_X) / TILE_HALF_W; // position along wall (= i)
                let ey = project(t, 0.0, 0.0).1;
                let h = ey - fy;
                if (0.0..WALL_H).contains(&h) {
                    img.put_pixel(x as u32, y as u32, wall_px(&env, false, t, h, theme, x, y));
                }
            }
        }
    }

    // Moon in the right-hand window at night, sun glare by day.
    if theme == Theme::Night {
        let (mx, my) = project(3.75, 0.0, 12.0);
        for (dx, dy) in [
            (0, 0),
            (1, 0),
            (0, 1),
            (1, 1),
            (-1, 0),
            (0, -1),
            (1, -1),
            (-1, 1),
        ] {
            put(&mut img, mx as i32 + dx, my as i32 + dy, rgb(0xfff4c2));
        }
        put(&mut img, mx as i32 + 1, my as i32 - 1, rgb(0x29366f));
    }

    outline_room(&mut img, env.backdrop);
    img
}

fn fx_to_i_on_j_edge(fx: f32) -> f32 {
    // On the front-left edge (j = ROOM_TILES): x = OX + (i - 7) * 6
    (fx - ORIGIN_X) / TILE_HALF_W + ROOM_TILES
}

fn fx_to_j_on_i_edge(fx: f32) -> f32 {
    // On the front-right edge (i = ROOM_TILES): x = OX + (7 - j) * 6
    ROOM_TILES - (fx - ORIGIN_X) / TILE_HALF_W
}

fn floor_px(env: &Env, i: f32, j: f32) -> Px {
    // Rug under the lounge.
    let (ri0, rj0, ri1, rj1) = (0.55, 4.3, 2.95, 6.75);
    if i > ri0 && i < ri1 && j > rj0 && j < rj1 {
        let edge = (i - ri0).min(ri1 - i).min(j - rj0).min(rj1 - j);
        return if edge < 0.16 {
            env.rug_border
        } else if edge < 0.3 {
            shade(env.rug, 0.85)
        } else if ((i * 3.0).floor() + (j * 3.0).floor()) as i32 % 2 == 0 {
            env.rug
        } else {
            shade(env.rug, 1.07)
        };
    }

    // Planks run along i; each plank is half a tile wide in j, with staggered end joints.
    let row = (j * 2.0).floor() as i32;
    let fj = (j * 2.0).fract();
    let stagger = if row % 2 == 0 { 0.0 } else { 1.25 };
    let joint = ((i + stagger) / 2.5).fract();
    let base = env.floor[(hash(row as u32 * 7 + ((i + stagger) / 2.5) as u32) % 3) as usize];

    let mut c = if fj < 0.14 || joint < 0.035 {
        env.seam
    } else {
        base
    };
    // Ambient occlusion along the back walls.
    let ao = (i.min(j) / 0.9).min(1.0);
    c = shade(c, 0.78 + 0.22 * ao);
    c
}

fn wall_px(env: &Env, left: bool, t: f32, h: f32, theme: Theme, x: i32, y: i32) -> Px {
    let (paint, wainscot) = if left {
        (env.wall_l, env.wainscot_l)
    } else {
        (env.wall_r, env.wainscot_r)
    };

    if h >= WALL_H - 1.0 {
        return env.trim;
    }
    if h < 1.5 {
        return env.baseboard;
    }

    // Windows on the right wall.
    if !left {
        for (w0, w1) in [(1.0, 2.4), (2.9, 4.3)] {
            if t >= w0 && t <= w1 && (6.0..14.0).contains(&h) {
                let on_frame = t - w0 < 0.17 || w1 - t < 0.17 || !(7.0..13.0).contains(&h);
                let mullion = ((t - (w0 + w1) / 2.0).abs() < 0.09) || (h - 10.0).abs() < 0.5;
                if on_frame || mullion {
                    return shade(env.trim, if theme == Theme::Day { 0.92 } else { 1.0 });
                }
                let k = ((h - 7.0) / 6.0).clamp(0.0, 1.0);
                let mut c = mix(env.sky_bottom, env.sky_top, k);
                match theme {
                    Theme::Night => {
                        if hash((x as u32) * 131 + (y as u32) * 977).is_multiple_of(23) {
                            c = rgb(0xffeaa8);
                        }
                    }
                    Theme::Day => {
                        // A soft cloud and a diagonal glare stripe.
                        let cloud =
                            ((t - (w0 + 0.55)).powi(2) * 6.0 + (h - 11.2).powi(2) * 0.6) < 1.0;
                        if cloud {
                            c = rgb(0xffffff);
                        } else if ((x + y) % 7) == 0 {
                            c = mix(c, rgb(0xffffff), 0.45);
                        }
                    }
                }
                return c;
            }
        }
    }

    // A framed mountain print on the left wall.
    if left && (4.4..6.1).contains(&t) && (8.6..14.4).contains(&h) {
        let edge = (t - 4.4).min(6.1 - t) < 0.17 || !(9.2..13.8).contains(&h);
        if edge {
            return rgb(0x5d3a2a);
        }
        let mid = 5.25;
        let peak = 13.0 - (t - mid).abs() * 3.4;
        return if h < peak && h > peak - 1.6 && (t - mid).abs() < 0.45 {
            rgb(0xf4f4f4)
        } else if h < peak {
            rgb(0x3b5dc9)
        } else if (h - 13.1).abs() < 0.5 && (t - 5.85).abs() < 0.12 {
            rgb(0xb13e53)
        } else {
            rgb(0xffcd75)
        };
    }

    if h < 6.0 {
        // Wainscot panelling with vertical grooves.
        let groove = (t * 2.0).fract() < 0.1;
        if h > 5.0 {
            return shade(wainscot, 1.25);
        }
        return if groove {
            shade(wainscot, 0.8)
        } else {
            wainscot
        };
    }

    // Light falls from the windows: right wall slightly brighter near the top.
    let k = if left {
        1.0
    } else {
        0.97 + 0.03 * (h / WALL_H)
    };
    shade(paint, k)
}

/// Dark outline around the whole diorama (where room pixels meet the backdrop).
fn outline_room(img: &mut RgbaImage, backdrop: Px) {
    let src = img.clone();
    for y in 0..BASE_H as i32 {
        for x in 0..BASE_W as i32 {
            if src.get_pixel(x as u32, y as u32) != &backdrop {
                continue;
            }
            let touches = [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dy)| {
                let (nx, ny) = (x + dx, y + dy);
                nx >= 0
                    && ny >= 0
                    && (nx as u32) < BASE_W
                    && (ny as u32) < BASE_H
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

fn fill_quad(img: &mut RgbaImage, q: [(f32, f32); 4], c: Px) {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in q {
        x0 = x0.min(p.0);
        y0 = y0.min(p.1);
        x1 = x1.max(p.0);
        y1 = y1.max(p.1);
    }
    for y in (y0.floor() as i32)..=(y1.ceil() as i32) {
        for x in (x0.floor() as i32)..=(x1.ceil() as i32) {
            if in_quad((x as f32 + 0.5, y as f32 + 0.5), &q) {
                put(img, x, y, c);
            }
        }
    }
}

fn draw_box(img: &mut RgbaImage, b: &BoxSpec) {
    let (i1, j1, z1) = (b.i0 + b.di, b.j0 + b.dj, b.z0 + b.h);
    let p = |i, j, z| project(i, j, z);
    // Left-facing side (plane j = j1).
    fill_quad(
        img,
        [
            p(b.i0, j1, b.z0),
            p(i1, j1, b.z0),
            p(i1, j1, z1),
            p(b.i0, j1, z1),
        ],
        b.left,
    );
    // Right-facing side (plane i = i1).
    fill_quad(
        img,
        [
            p(i1, b.j0, b.z0),
            p(i1, j1, b.z0),
            p(i1, j1, z1),
            p(i1, b.j0, z1),
        ],
        b.right,
    );
    // Top.
    fill_quad(
        img,
        [
            p(b.i0, b.j0, z1),
            p(i1, b.j0, z1),
            p(i1, j1, z1),
            p(b.i0, j1, z1),
        ],
        b.top,
    );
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

struct Furniture {
    prop: Prop,
    layer: RgbaImage,
    depth: f32,
}

fn wood() -> (Px, Px, Px) {
    (rgb(0xb07a4e), rgb(0x8a5a3a), rgb(0x9c6844))
}

fn build_prop(prop: Prop) -> (RgbaImage, f32) {
    let mut l = RgbaImage::from_pixel(BASE_W, BASE_H, TRANSPARENT);
    let depth;
    match prop {
        Prop::Whiteboard => {
            let frame = rgb(0x94b0c2);
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.05,
                    j0: 1.3,
                    di: 0.2,
                    dj: 2.2,
                    z0: 5.0,
                    h: 9.0,
                    top: frame,
                    left: frame,
                    right: rgb(0xf4f4f4),
                },
            );
            // Marker tray.
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.25,
                    j0: 1.5,
                    di: 0.15,
                    dj: 1.8,
                    z0: 5.0,
                    h: 0.8,
                    top: rgb(0x566c86),
                    left: rgb(0x566c86),
                    right: rgb(0x566c86),
                },
            );
            // Easel legs.
            for j in [1.45, 3.25] {
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: 0.12,
                        j0: j,
                        di: 0.12,
                        dj: 0.12,
                        z0: 0.0,
                        h: 5.0,
                        top: frame,
                        left: rgb(0x566c86),
                        right: frame,
                    },
                );
            }
            add_outline(&mut l);
            // Scribbles on the board face (plane i = 0.25).
            let ink = [rgb(0x3b5dc9), rgb(0xb13e53), rgb(0x38b764)];
            for (k, (j, z, len)) in [
                (1.6, 12.0, 0.9),
                (1.6, 10.0, 1.3),
                (1.7, 8.0, 0.7),
                (2.7, 8.0, 0.6),
            ]
            .iter()
            .enumerate()
            {
                let mut s = 0.0;
                while s < *len {
                    let (x, y) = project(0.25, j + s, *z);
                    put(&mut l, x as i32, y as i32, ink[k % 3]);
                    s += 0.17;
                }
            }
            depth = 1.0;
        }
        Prop::Desk => {
            let (top, left, right) = wood();
            let screen = (rgb(0x333c57), rgb(0x1a1c2c), rgb(0x252a40));
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 1.2,
                    j0: 0.15,
                    di: 2.4,
                    dj: 0.95,
                    z0: 0.0,
                    h: 6.0,
                    top,
                    left,
                    right,
                },
            );
            // Two monitors on stands; the screen is the face pointing into the room (+j).
            for i0 in [1.45, 2.45] {
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: i0 + 0.28,
                        j0: 0.35,
                        di: 0.1,
                        dj: 0.1,
                        z0: 6.0,
                        h: 2.0,
                        top: screen.0,
                        left: screen.0,
                        right: screen.0,
                    },
                );
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0,
                        j0: 0.3,
                        di: 0.65,
                        dj: 0.15,
                        z0: 8.0,
                        h: 5.0,
                        top: screen.0,
                        left: screen.1,
                        right: screen.2,
                    },
                );
            }
            // Keyboard and mug.
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 1.75,
                    j0: 0.7,
                    di: 0.7,
                    dj: 0.25,
                    z0: 6.0,
                    h: 0.6,
                    top: rgb(0xd8dee9),
                    left: rgb(0x94b0c2),
                    right: rgb(0x94b0c2),
                },
            );
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 3.2,
                    j0: 0.55,
                    di: 0.2,
                    dj: 0.2,
                    z0: 6.0,
                    h: 2.0,
                    top: rgb(0xb13e53),
                    left: rgb(0xef7d57),
                    right: rgb(0xd0604a),
                },
            );
            add_outline(&mut l);
            // Drawer seams on the front face (plane j = 1.1).
            for z in [2.0, 4.0] {
                let mut i = 2.6;
                while i < 3.5 {
                    let (x, y) = project(i, 1.1, z);
                    put(&mut l, x as i32, y as i32, shade(left, 0.75));
                    i += 0.17;
                }
            }
            depth = 2.4 + 0.6;
        }
        Prop::Racks => {
            for i0 in [4.7, 5.7] {
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0,
                        j0: 0.05,
                        di: 0.9,
                        dj: 0.85,
                        z0: 0.0,
                        h: 15.0,
                        top: rgb(0x566c86),
                        left: rgb(0x29304a),
                        right: rgb(0x3a4466),
                    },
                );
            }
            add_outline(&mut l);
            depth = 5.65 + 0.45;
        }
        Prop::ToriiBack | Prop::ToriiFront => {
            let red = (rgb(0xe05050), rgb(0xc0404c), rgb(0x92303f));
            let stone = (rgb(0xb4b4bc), rgb(0x74747e), rgb(0x92929c));
            let post_j = if prop == Prop::ToriiBack { 3.9 } else { 5.7 };
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 5.9,
                    j0: post_j,
                    di: 0.3,
                    dj: 0.3,
                    z0: 0.0,
                    h: 16.0,
                    top: red.0,
                    left: red.1,
                    right: red.2,
                },
            );
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 5.85,
                    j0: post_j - 0.05,
                    di: 0.4,
                    dj: 0.4,
                    z0: 0.0,
                    h: 1.5,
                    top: stone.0,
                    left: stone.1,
                    right: stone.2,
                },
            );
            if prop == Prop::ToriiBack {
                // Tie beam (nuki) and the top beam (kasagi) with its dark cap. They live in the
                // back layer so the front post and anyone standing under the gate overlap them.
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: 5.92,
                        j0: 3.6,
                        di: 0.26,
                        dj: 2.9,
                        z0: 12.0,
                        h: 1.5,
                        top: red.0,
                        left: red.1,
                        right: red.2,
                    },
                );
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: 5.85,
                        j0: 3.3,
                        di: 0.4,
                        dj: 3.5,
                        z0: 16.0,
                        h: 1.5,
                        top: red.0,
                        left: red.1,
                        right: red.2,
                    },
                );
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: 5.82,
                        j0: 3.15,
                        di: 0.46,
                        dj: 3.8,
                        z0: 17.5,
                        h: 1.0,
                        top: rgb(0x333c57),
                        left: rgb(0x1a1c2c),
                        right: rgb(0x252a40),
                    },
                );
                depth = 6.05 + 4.05;
            } else {
                depth = 6.05 + 5.85;
            }
            add_outline(&mut l);
        }
        Prop::Sofa => {
            let (top, left, right) = (rgb(0x5b7fd6), rgb(0x3b5dc9), rgb(0x2f4aa3));
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.1,
                    j0: 4.2,
                    di: 0.35,
                    dj: 2.4,
                    z0: 0.0,
                    h: 8.0,
                    top,
                    left,
                    right,
                },
            );
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.45,
                    j0: 4.2,
                    di: 0.75,
                    dj: 2.4,
                    z0: 0.0,
                    h: 3.5,
                    top,
                    left,
                    right,
                },
            );
            // Armrests.
            for j0 in [3.95, 6.6] {
                draw_box(
                    &mut l,
                    &BoxSpec {
                        i0: 0.1,
                        j0,
                        di: 1.1,
                        dj: 0.25,
                        z0: 0.0,
                        h: 5.0,
                        top,
                        left,
                        right,
                    },
                );
            }
            add_outline(&mut l);
            depth = 0.5 + 4.2;
        }
        Prop::Table => {
            let (top, left, right) = wood();
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 1.7,
                    j0: 5.0,
                    di: 0.6,
                    dj: 1.0,
                    z0: 0.0,
                    h: 3.0,
                    top,
                    left,
                    right,
                },
            );
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 1.85,
                    j0: 5.2,
                    di: 0.2,
                    dj: 0.2,
                    z0: 3.0,
                    h: 1.5,
                    top: rgb(0xf4f4f4),
                    left: rgb(0xc2c2d1),
                    right: rgb(0xdadae6),
                },
            );
            add_outline(&mut l);
            depth = 2.0 + 5.5;
        }
        Prop::Plant => {
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.25,
                    j0: 0.25,
                    di: 0.5,
                    dj: 0.5,
                    z0: 0.0,
                    h: 4.0,
                    top: rgb(0x5d3a2a),
                    left: rgb(0xb06a45),
                    right: rgb(0x8a5034),
                },
            );
            let leaves = [rgb(0x38b764), rgb(0x257179), rgb(0xa7f070)];
            let (cx, cy) = project(0.5, 0.5, 4.0);
            for (dx, dy, k) in [
                (0, -1, 0),
                (-1, -2, 1),
                (1, -2, 0),
                (0, -3, 2),
                (-2, -3, 0),
                (2, -3, 1),
                (-1, -4, 0),
                (1, -4, 2),
                (0, -5, 0),
                (-2, -5, 1),
                (2, -5, 0),
                (-1, -6, 2),
                (1, -6, 0),
                (0, -7, 1),
                (-3, -4, 1),
                (3, -4, 0),
                (0, -2, 1),
                (-1, -3, 1),
                (1, -3, 0),
                (0, -4, 0),
                (0, -6, 0),
                (-1, -5, 0),
                (1, -5, 1),
            ] {
                put(&mut l, cx as i32 + dx, cy as i32 + dy, leaves[k]);
            }
            add_outline(&mut l);
            depth = 1.0;
        }
        Prop::Lamp => {
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.3,
                    j0: 6.85,
                    di: 0.08,
                    dj: 0.08,
                    z0: 0.0,
                    h: 13.0,
                    top: rgb(0x333c57),
                    left: rgb(0x333c57),
                    right: rgb(0x333c57),
                },
            );
            draw_box(
                &mut l,
                &BoxSpec {
                    i0: 0.1,
                    j0: 6.65,
                    di: 0.45,
                    dj: 0.45,
                    z0: 12.0,
                    h: 3.0,
                    top: rgb(0xfff1c2),
                    left: rgb(0xffcd75),
                    right: rgb(0xf0b860),
                },
            );
            add_outline(&mut l);
            depth = 0.3 + 6.85;
        }
    }
    (l, depth)
}

/// Things that glow and animate on top of a prop, drawn untinted.
fn draw_prop_fx(img: &mut RgbaImage, prop: Prop, tick: usize, theme: Theme, alert: bool) {
    match prop {
        Prop::Desk => {
            // Scrolling code on both monitors (screen plane j = 0.45).
            let colors = [rgb(0x73eff7), rgb(0xa7f070), rgb(0xffcd75), rgb(0xf4f4f4)];
            for (m, i0) in [1.45, 2.45].iter().enumerate() {
                for row in 0..3 {
                    let seed = hash((tick / 8) as u32 + row as u32 * 17 + m as u32 * 101);
                    let len = 1 + (seed % 3) as usize;
                    for k in 0..len {
                        let (x, y) =
                            project(i0 + 0.1 + k as f32 * 0.17, 0.46, 12.0 - row as f32 * 1.4);
                        put(img, x as i32, y as i32, colors[(seed as usize + k) % 4]);
                    }
                }
            }
        }
        Prop::Racks => {
            for (r, i0) in [4.7, 5.7].iter().enumerate() {
                for row in 0..6 {
                    for col in 0..2 {
                        let seed = hash((tick / 6) as u32 * 31 + (r * 64 + row * 8 + col) as u32);
                        let c = match seed % 7 {
                            0 => rgb(0xffcd75),
                            1 | 2 => rgb(0x1f6b3a),
                            _ => rgb(0x38d96a),
                        };
                        let (x, y) =
                            project(i0 + 0.2 + col as f32 * 0.35, 0.9, 13.0 - row as f32 * 2.2);
                        put(img, x as i32, y as i32, c);
                    }
                }
            }
        }
        Prop::ToriiFront if alert => {
            // Paper lantern hanging from the beam, pulsing while someone waits.
            let (x, y) = project(6.05, 4.95, 11.5);
            let on = tick % 20 < 12;
            let c = if on { rgb(0xffcd75) } else { rgb(0xef7d57) };
            for dy in 0..3 {
                for dx in -1..=1 {
                    put(img, x as i32 + dx, y as i32 + dy, c);
                }
            }
            put(img, x as i32, y as i32 - 1, OUTLINE);
            put(img, x as i32, y as i32 + 3, OUTLINE);
        }
        Prop::Table => {
            // Coffee steam.
            let (x, y) = project(1.95, 5.3, 6.0);
            let phase = (tick / 6) % 3;
            let c = if theme == Theme::Day {
                rgb(0xffffff)
            } else {
                rgb(0x94b0c2)
            };
            for k in 0..2usize {
                let dx = if (phase + k).is_multiple_of(2) { 0 } else { 1 };
                put(
                    img,
                    x as i32 + dx,
                    y as i32 - k as i32 * 2 - phase as i32 % 2,
                    c,
                );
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

const ALERT_BUBBLE: [&str; 7] = [
    "ooooo", "owrwo", "owrwo", "owwwo", "owrwo", "ooooo", ".oo..",
];

#[derive(Clone, Copy)]
pub struct AgentLook {
    pub hair: Px,
    pub shirt: Px,
    pub skin: Px,
}

impl AgentLook {
    /// Stable colours per agent id; unknown ids get a deterministic look from a hash.
    pub fn for_id(id: &str) -> Self {
        let skin_tones = [rgb(0xf6cba7), rgb(0xe0a87e), rgb(0xb97a56), rgb(0x8d5a3b)];
        match id {
            "sora" => Self {
                hair: rgb(0x29366f),
                shirt: rgb(0x41a6f6),
                skin: skin_tones[0],
            },
            "mina" => Self {
                hair: rgb(0x5d275d),
                shirt: rgb(0xef7d57),
                skin: skin_tones[1],
            },
            "ren" => Self {
                hair: rgb(0x333c57),
                shirt: rgb(0x38b764),
                skin: skin_tones[0],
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

/// Renders one 10x14 character frame. `front` selects the face-visible view.
pub fn character_frame(
    look: &AgentLook,
    pose: Pose,
    front: bool,
    flip: bool,
    tick: usize,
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
    let mut paint = |rows: &[&str], y0: i32| {
        for (dy, row) in rows.iter().enumerate() {
            for (dx, ch) in row.chars().enumerate() {
                if let Some(c) = look.color(ch) {
                    put(&mut img, dx as i32, y0 + dy as i32, c);
                }
            }
        }
    };
    paint(&legs, 11);
    paint(&body, 7 + bob);
    paint(&head, bob);
    if flip {
        imageops::flip_horizontal(&img)
    } else {
        img
    }
}

/// What the scene needs to know about one agent.
pub struct AgentSprite<'a> {
    pub id: &'a str,
    pub pos: (f32, f32),
    pub pose: Pose,
    pub front: bool,
    pub flip: bool,
    pub alert: bool,
}

// ---------------------------------------------------------------------------
// Scene
// ---------------------------------------------------------------------------

pub struct Scene {
    theme: Theme,
    room: RgbaImage,
    furniture: Vec<Furniture>,
    custom_bg: Option<RgbaImage>,
}

impl Scene {
    pub fn new(theme: Theme, custom_bg: Option<RgbaImage>) -> Self {
        let mut s = Self {
            theme,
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

    fn rebuild(&mut self) {
        if let Some(bg) = &self.custom_bg {
            self.room = imageops::resize(bg, BASE_W, BASE_H, imageops::FilterType::Nearest);
            self.furniture.clear();
            return;
        }
        self.room = draw_room(self.theme);
        let tint = self.theme.tint();
        self.furniture = [
            Prop::Whiteboard,
            Prop::Desk,
            Prop::Racks,
            Prop::ToriiBack,
            Prop::ToriiFront,
            Prop::Sofa,
            Prop::Table,
            Prop::Plant,
            Prop::Lamp,
        ]
        .into_iter()
        .map(|prop| {
            let (mut layer, depth) = build_prop(prop);
            if prop != Prop::Lamp {
                tint_image(&mut layer, tint);
            }
            Furniture { prop, layer, depth }
        })
        .collect();
    }

    /// Composes the full frame at base resolution.
    pub fn compose(&self, agents: &[AgentSprite], tick: usize) -> RgbaImage {
        let mut canvas = self.room.clone();
        let any_alert = agents.iter().any(|a| a.alert);

        enum Item<'a> {
            Prop(&'a Furniture),
            Agent(&'a AgentSprite<'a>),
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
        for (_, item) in items {
            match item {
                Item::Prop(f) => {
                    imageops::overlay(&mut canvas, &f.layer, 0, 0);
                    draw_prop_fx(&mut canvas, f.prop, tick, self.theme, any_alert);
                }
                Item::Agent(a) => {
                    let (fx, fy) = project(a.pos.0, a.pos.1, 0.0);
                    let (fx, fy) = (fx.round() as i64, fy.round() as i64);
                    // Contact shadow.
                    for dx in -3..=3i64 {
                        for dy in 0..=1i64 {
                            if dy == 1 && dx.abs() == 3 {
                                continue;
                            }
                            let (x, y) = (fx + dx, fy + dy - 1);
                            if x >= 0 && y >= 0 && (x as u32) < BASE_W && (y as u32) < BASE_H {
                                let p = canvas.get_pixel_mut(x as u32, y as u32);
                                *p = shade(*p, 0.65);
                            }
                        }
                    }
                    let look = AgentLook::for_id(a.id);
                    let mut frame = character_frame(&look, a.pose, a.front, a.flip, tick);
                    tint_image(
                        &mut frame,
                        [tint[0].max(0.8), tint[1].max(0.8), tint[2].max(0.9)],
                    );
                    let sit = if a.pose == Pose::Sit { 2 } else { 0 };
                    let top = fy - SPRITE_H as i64 + 1 - sit;
                    imageops::overlay(&mut canvas, &frame, fx - SPRITE_W as i64 / 2, top);
                    if a.alert && tick % 16 < 11 {
                        draw_map(&mut canvas, &ALERT_BUBBLE, fx + 2, top - 7, &look);
                    }
                }
            }
        }

        if self.theme == Theme::Night && self.custom_bg.is_none() {
            let (lx, ly) = project(0.33, 6.88, 13.0);
            glow(&mut canvas, (lx, ly), 18.0, [255.0, 190.0, 110.0], 0.35);
            let (mx, my) = project(2.4, 0.6, 10.0);
            glow(&mut canvas, (mx, my), 12.0, [115.0, 239.0, 247.0], 0.22);
            if any_alert {
                let (gx, gy) = project(6.05, 4.95, 10.0);
                let pulse = if tick % 20 < 12 { 0.35 } else { 0.2 };
                glow(&mut canvas, (gx, gy), 10.0, [255.0, 140.0, 90.0], pulse);
            }
        }
        canvas
    }
}

fn draw_map(img: &mut RgbaImage, rows: &[&str], x0: i64, y0: i64, look: &AgentLook) {
    for (dy, row) in rows.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            if let Some(c) = look.color(ch) {
                put(img, (x0 + dx as i64) as i32, (y0 + dy as i64) as i32, c);
            }
        }
    }
}

/// Additive radial light.
fn glow(img: &mut RgbaImage, at: (f32, f32), radius: f32, color: [f32; 3], strength: f32) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let r = radius as i32;
    for y in (at.1 as i32 - r).max(0)..(at.1 as i32 + r).min(h) {
        for x in (at.0 as i32 - r).max(0)..(at.0 as i32 + r).min(w) {
            let d = ((x as f32 - at.0).powi(2) + (y as f32 - at.1).powi(2)).sqrt() / radius;
            if d >= 1.0 {
                continue;
            }
            // Quantise the falloff into bands so it stays pixel-art-like.
            let k = (((1.0 - d) * 4.0).ceil() / 4.0) * strength;
            let p = img.get_pixel_mut(x as u32, y as u32);
            for c in 0..3 {
                p[c] = (p[c] as f32 + color[c] * k * (p[c] as f32 / 255.0 + 0.25)).min(255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_spots_are_inside_the_room_and_walkable() {
        for st in [
            "Whiteboard",
            "DevDesk",
            "ServerRack",
            "ApprovalGate",
            "Lounge",
        ] {
            for slot in 0..4 {
                let ((i, j), _) = station_spot(st, slot);
                assert!(
                    (0.0..ROOM_TILES).contains(&i) && (0.0..ROOM_TILES).contains(&j),
                    "{st} {slot}"
                );
                assert!(
                    !blocked(i, j),
                    "{st} slot {slot} at ({i},{j}) is inside furniture"
                );
            }
        }
    }

    #[test]
    fn paths_avoid_furniture() {
        let stations = [
            "Whiteboard",
            "DevDesk",
            "ServerRack",
            "ApprovalGate",
            "Lounge",
        ];
        for a in stations {
            for b in stations {
                let from = station_spot(a, 0).0;
                let path = find_path(from, station_spot(b, 1).0);
                let mut prev = from;
                for p in &path {
                    assert!(line_clear(prev, *p), "{a} -> {b} crosses furniture");
                    prev = *p;
                }
            }
        }
    }

    #[test]
    fn character_frames_have_expected_size_and_are_not_empty() {
        let look = AgentLook::for_id("someone-new");
        for pose in [Pose::Idle, Pose::Walk, Pose::Work, Pose::Sit] {
            for tick in 0..8 {
                let f = character_frame(&look, pose, tick % 2 == 0, tick % 3 == 0, tick);
                assert_eq!((f.width(), f.height()), (SPRITE_W, SPRITE_H));
                assert!(f.pixels().filter(|p| p[3] != 0).count() > 60);
            }
        }
    }

    #[test]
    fn unknown_agents_get_a_stable_look() {
        let a = AgentLook::for_id("claude-review");
        let b = AgentLook::for_id("claude-review");
        assert_eq!((a.hair, a.shirt, a.skin), (b.hair, b.shirt, b.skin));
    }

    #[test]
    fn compose_produces_base_sized_frames_in_both_themes() {
        for theme in [Theme::Day, Theme::Night] {
            let scene = Scene::new(theme, None);
            let agents = [AgentSprite {
                id: "sora",
                pos: (3.6, 3.1),
                pose: Pose::Work,
                front: false,
                flip: true,
                alert: true,
            }];
            let img = scene.compose(&agents, 7);
            assert_eq!((img.width(), img.height()), (BASE_W, BASE_H));
        }
    }
}
