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
use crate::studio_renderer::Facing;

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

/// `c` shaded by `f`, but only `when` asked to.
fn shade_if(c: Px, f: f32, when: bool) -> Px {
    if when { shade(c, f) } else { c }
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

struct Wall {
    paint: Px,
    wainscot: Px,
}

struct Env {
    backdrop: Px,
    floor: [Px; 3],
    seam: Px,
    slab: Px,
    slab_side: Px,
    left: Wall,
    right: Wall,
    trim: Px,
    baseboard: Px,
    sky_top: Px,
    sky_bottom: Px,
    rug: Px,
    rug_border: Px,
    /// Light falling in through the windows, and how strong it is.
    beam: (Px, f32),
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
                left: Wall {
                    paint: rgb(0xe8dcc6),
                    wainscot: rgb(0x7b8fa6),
                },
                right: Wall {
                    paint: rgb(0xf6eedf),
                    wainscot: rgb(0x94a9bf),
                },
                trim: rgb(0xffffff),
                baseboard: rgb(0x4a5674),
                sky_top: rgb(0x41a6f6),
                sky_bottom: rgb(0x9fe6f7),
                rug: rgb(0x5f8f6e),
                rug_border: rgb(0xe8c170),
                beam: (rgb(0xfff3c4), 0.22),
            },
            Theme::Night => Env {
                backdrop: rgb(0x10111c),
                floor: [rgb(0x6a4f45), rgb(0x60473f), rgb(0x73564a)],
                seam: rgb(0x4a3530),
                slab: rgb(0x4a3530),
                slab_side: rgb(0x382624),
                left: Wall {
                    paint: rgb(0x3d4569),
                    wainscot: rgb(0x2c3352),
                },
                right: Wall {
                    paint: rgb(0x4a537c),
                    wainscot: rgb(0x343c5e),
                },
                trim: rgb(0x6c78a6),
                baseboard: rgb(0x1f2338),
                sky_top: rgb(0x14183a),
                sky_bottom: rgb(0x29366f),
                rug: rgb(0x3b5a4f),
                rug_border: rgb(0x9c8256),
                beam: (rgb(0x8fa6ff), 0.1),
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
/// The rows are in the order of [`Station`].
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
pub fn station_spot(station: Station, slot: usize) -> ((f32, f32), Facing) {
    let facing = match station {
        Station::Whiteboard => Facing::UpLeft,
        Station::DevDesk | Station::ServerRack => Facing::UpRight,
        Station::ApprovalGate | Station::Lounge => Facing::DownRight,
    };
    (SPOTS[station as usize][slot % STATION_SLOTS], facing)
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
    match Search::run(from, to) {
        Some(points) => pull_straight(from, &points),
        None => vec![to],
    }
}

/// A cell of the navigation grid.
type Cell = (i32, i32);

/// Cells along each side of the room.
const NAV_CELLS: i32 = (ROOM_TILES * NAV_RES) as i32;

/// The steps from a cell to its neighbours, and how long each is.
const STEPS: [(i32, i32, f32); 8] = [
    (1, 0, 1.0),
    (-1, 0, 1.0),
    (0, 1, 1.0),
    (0, -1, 1.0),
    (1, 1, 1.414),
    (1, -1, 1.414),
    (-1, 1, 1.414),
    (-1, -1, 1.414),
];

fn cell_at(p: (f32, f32)) -> Cell {
    let cell = |v: f32| ((v * NAV_RES) as i32).clamp(0, NAV_CELLS - 1);
    (cell(p.0), cell(p.1))
}

fn center(c: Cell) -> (f32, f32) {
    let mid = |v: i32| (v as f32 + 0.5) / NAV_RES;
    (mid(c.0), mid(c.1))
}

fn index(c: Cell) -> usize {
    (c.0 * NAV_CELLS + c.1) as usize
}

fn in_grid(c: Cell) -> bool {
    let cells = 0..NAV_CELLS;
    cells.contains(&c.0) && cells.contains(&c.1)
}

/// An A* search over the grid.
struct Search {
    /// Where the path ends, inside the `goal` cell.
    to: (f32, f32),
    goal: Cell,
    /// By cell: how far it is from the start, and the cell before it on the way there.
    dist: Vec<f32>,
    prev: Vec<Option<Cell>>,
    open: Vec<Cell>,
}

impl Search {
    /// The points to walk through, if there is a way.
    fn run(from: (f32, f32), to: (f32, f32)) -> Option<Vec<(f32, f32)>> {
        let (start, goal) = (cell_at(from), cell_at(to));
        let cells = (NAV_CELLS * NAV_CELLS) as usize;
        let mut search = Self {
            to,
            goal,
            dist: vec![f32::INFINITY; cells],
            prev: vec![None; cells],
            open: vec![start],
        };
        search.dist[index(start)] = 0.0;
        while let Some(cell) = search.take_best().filter(|c| *c != goal) {
            for step in STEPS {
                search.try_step(cell, step);
            }
        }
        search.points(start)
    }

    /// Takes the open cell that promises the shortest path.
    fn take_best(&mut self) -> Option<Cell> {
        let promise = |c: &Cell| {
            let left = (c.0 - self.goal.0).pow(2) + (c.1 - self.goal.1).pow(2);
            self.dist[index(*c)] + (left as f32).sqrt()
        };
        let open = self.open.iter().enumerate();
        let (best, _) = open.min_by(|a, b| promise(a.1).total_cmp(&promise(b.1)))?;
        Some(self.open.swap_remove(best))
    }

    fn try_step(&mut self, from: Cell, (di, dj, len): (i32, i32, f32)) {
        let next = (from.0 + di, from.1 + dj);
        if !in_grid(next) || !self.can_walk(from, next) {
            return;
        }
        let dist = self.dist[index(from)] + len;
        if dist >= self.dist[index(next)] {
            return;
        }
        self.dist[index(next)] = dist;
        self.prev[index(next)] = Some(from);
        if !self.open.contains(&next) {
            self.open.push(next);
        }
    }

    /// Refuses steps (including diagonal corner cuts) that clip furniture.
    fn can_walk(&self, from: Cell, next: Cell) -> bool {
        let target = if next == self.goal {
            self.to
        } else {
            center(next)
        };
        line_clear(center(from), target)
    }

    /// Follows the search back from the goal.
    fn points(&self, start: Cell) -> Option<Vec<(f32, f32)>> {
        let before = self.prev[index(self.goal)]?;
        let way = std::iter::successors(Some(before), |c| self.prev[index(*c)]);
        let mut points = vec![self.to];
        points.extend(way.take_while(|c| *c != start).map(center));
        points.reverse();
        Some(points)
    }
}

/// Keeps only the points needed for line of sight.
fn pull_straight(from: (f32, f32), points: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let mut out = vec![];
    let mut anchor = from;
    let mut k = 0;
    while k < points.len() {
        let mut far = k;
        while far + 1 < points.len() && line_clear(anchor, points[far + 1]) {
            far += 1;
        }
        anchor = points[far];
        out.push(anchor);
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

/// Where the pictures over an agent's head go, from the corner of its frame.
const FOCUS_AT: (i64, i64) = (2, -5);
const ALERT_AT: (i64, i64) = (7, -7);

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
    let backdrop = env.backdrop;
    let mut cv = Canvas::new(detail, backdrop);
    let d = cv.d;
    let room = Room {
        env,
        theme,
        px: 1.0 / d,
    };
    for (x, y, p) in cv.img.enumerate_pixels_mut() {
        let at = ((x as f32 + 0.5) / d, (y as f32 + 0.5) / d);
        *p = room.pixel(at, (x as i32, y as i32)).unwrap_or(backdrop);
    }
    if theme == Theme::Night {
        draw_moon(&mut cv);
    }
    outline_room(&mut cv.img, backdrop);
    cv.img
}

/// The moon in the right-hand window.
fn draw_moon(cv: &mut Canvas) {
    let (mx, my) = project(3.75, 0.0, 11.8);
    let moon = rgb(0xfff4c2);
    let sky = rgb(0x29366f);
    cv.ellipse((mx, my), (1.6, 1.6), |p, _, _| *p = moon);
    cv.ellipse((mx + 0.8, my - 0.6), (1.2, 1.2), |p, _, _| *p = sky);
}

/// The windows on the right wall: where each starts and ends along it.
const WINDOWS: [(f32, f32); 2] = [(1.0, 2.4), (2.9, 4.3)];

/// The wood of the clock and the print's frame.
const FRAME: Px = rgb(0x5d3a2a);

/// Colours the empty room. Every part of it answers for a point: its colour there, or
/// `None` where it isn't.
struct Room {
    env: Env,
    theme: Theme,
    /// The size of one output pixel in base units (1 at native, 0.5 at HD).
    px: f32,
}

/// A point on one of the back walls.
struct WallPoint<'a> {
    wall: &'a Wall,
    left: bool,
    /// How far along the wall from the corner, in tiles.
    t: f32,
    /// Height above the floor.
    h: f32,
    /// The output pixel, for patterns that shouldn't scale with the detail.
    out: (i32, i32),
}

impl WallPoint<'_> {
    /// The window at this point, or within `margin` tiles of it.
    fn window(&self, margin: f32) -> Option<(f32, f32)> {
        let near = |&(w0, w1): &(f32, f32)| (w0 - margin..=w1 + margin).contains(&self.t);
        WINDOWS.into_iter().find(near).filter(|_| !self.left)
    }
}

type WallPart = fn(&Room, &WallPoint) -> Option<Px>;

/// What a wall shows, from front to back. Where there is none of these, it is wallpaper.
const WALL_PARTS: [WallPart; 7] = [
    Room::trim,
    Room::baseboard,
    Room::sill,
    Room::window,
    Room::clock,
    Room::print,
    Room::wainscot,
];

impl Room {
    fn hd(&self) -> bool {
        self.px < 1.0
    }

    /// The one that suits the detail level.
    fn by_detail<T>(&self, native: T, hd: T) -> T {
        if self.hd() { hd } else { native }
    }

    /// The colour at a point of the base canvas, which is output pixel `out`.
    fn pixel(&self, at: (f32, f32), out: (i32, i32)) -> Option<Px> {
        let (i, j) = unproject(at.0, at.1);
        let tiles = 0.0..ROOM_TILES;
        if tiles.contains(&i) && tiles.contains(&j) {
            return Some(self.floor(i, j, out));
        }
        let half = ROOM_TILES * TILE_HALF_W;
        if (at.0 - ORIGIN_X).abs() > half {
            return None;
        }
        self.slab(at).or_else(|| self.wall(at, out))
    }

    /// Floor slab below the two front edges, so the room reads as a little box.
    fn slab(&self, (x, y): (f32, f32)) -> Option<Px> {
        let along = (x - ORIGIN_X) / TILE_HALF_W;
        let (edge, color) = if x <= ORIGIN_X {
            (
                project(along + ROOM_TILES, ROOM_TILES, 0.0),
                self.env.slab_side,
            )
        } else {
            (project(ROOM_TILES, ROOM_TILES - along, 0.0), self.env.slab)
        };
        if y <= edge.1 || y > edge.1 + SLAB_H {
            return None;
        }
        let lip = self.hd() && y - edge.1 < self.px * 1.5;
        Some(shade_if(color, 1.25, lip))
    }

    fn floor(&self, i: f32, j: f32, out: (i32, i32)) -> Px {
        let c = self.rug(i, j).unwrap_or_else(|| self.planks(i, j));
        let c = if in_beam(i, j) {
            self.sunlit(c, out)
        } else {
            c
        };
        // Ambient occlusion along the back walls.
        let ao = (i.min(j) / 0.9).min(1.0);
        shade(c, 0.78 + 0.22 * ao)
    }

    /// The rug under the lounge.
    fn rug(&self, i: f32, j: f32) -> Option<Px> {
        let edge = (i - 0.55).min(2.95 - i).min(j - 4.3).min(6.75 - j);
        (edge > 0.0).then(|| self.rug_at(edge, i, j))
    }

    /// The rug's colour `edge` tiles in from its edge.
    fn rug_at(&self, edge: f32, i: f32, j: f32) -> Px {
        let inner_border = self.hd() && (0.3..0.36).contains(&edge);
        if edge < 0.16 || inner_border {
            self.env.rug_border
        } else if edge < 0.3 {
            shade(self.env.rug, 0.85)
        } else {
            let check = ((i * 3.0).floor() + (j * 3.0).floor()) as i32 % 2;
            shade_if(self.env.rug, 1.07, check != 0)
        }
    }

    /// Planks run along i; each is half a tile wide in j, with staggered end joints.
    fn planks(&self, i: f32, j: f32) -> Px {
        let row = (j * 2.0).floor() as u32;
        let across = (j * 2.0).fract();
        let along = (i + [0.0, 1.25][row as usize % 2]) / 2.5;
        let base = self.env.floor[(hash(row * 7 + along.floor() as u32) % 3) as usize];
        let (side, end) = self.by_detail((0.14, 0.035), (0.1, 0.018));
        if across < side || along.fract() < end {
            self.env.seam
        } else if self.hd() {
            grain(base, row, i, across)
        } else {
            base
        }
    }

    /// Light falling through the windows onto the floor.
    fn sunlit(&self, c: Px, (x, y): (i32, i32)) -> Px {
        let (light, strength) = self.env.beam;
        let mullion = self.hd() && (x + 2 * y) % 13 == 0;
        shade_if(mix(c, light, strength), 0.97, mullion)
    }

    fn wall(&self, (x, y): (f32, f32), out: (i32, i32)) -> Option<Px> {
        let left = x <= ORIGIN_X;
        let t = (x - ORIGIN_X).abs() / TILE_HALF_W;
        let point = WallPoint {
            wall: if left {
                &self.env.left
            } else {
                &self.env.right
            },
            left,
            t,
            h: project(t, 0.0, 0.0).1 - y,
            out,
        };
        if !(0.0..WALL_H).contains(&point.h) {
            return None;
        }
        let part = WALL_PARTS.iter().find_map(|part| part(self, &point));
        Some(part.unwrap_or_else(|| self.wallpaper(&point)))
    }

    fn trim(&self, p: &WallPoint) -> Option<Px> {
        let lower = self.hd() && p.h < WALL_H - 0.5;
        (p.h >= WALL_H - 1.0).then(|| shade_if(self.env.trim, 0.9, lower))
    }

    fn baseboard(&self, p: &WallPoint) -> Option<Px> {
        let upper = self.hd() && p.h > 1.0;
        (p.h < 1.5).then(|| shade_if(self.env.baseboard, 1.3, upper))
    }

    fn sill(&self, p: &WallPoint) -> Option<Px> {
        p.window(0.1).filter(|_| (5.2..6.0).contains(&p.h))?;
        Some(shade_if(self.env.trim, 0.8, p.h <= 5.6))
    }

    fn window(&self, p: &WallPoint) -> Option<Px> {
        let window = p.window(0.0).filter(|_| (6.0..14.0).contains(&p.h))?;
        if self.on_frame(p, window) || self.on_mullion(p, window) {
            return Some(shade_if(self.env.trim, 0.92, self.theme == Theme::Day));
        }
        Some(self.sky(p, window.0))
    }

    /// The sky through the window that starts at `w0`.
    fn sky(&self, p: &WallPoint, w0: f32) -> Px {
        let k = ((p.h - 7.0) / 6.0).clamp(0.0, 1.0);
        let sky = mix(self.env.sky_bottom, self.env.sky_top, k);
        match self.theme {
            Theme::Night => self.night_sky(p, sky),
            Theme::Day => self.day_sky(p, w0, sky),
        }
    }

    fn on_frame(&self, p: &WallPoint, (w0, w1): (f32, f32)) -> bool {
        let rail = self.px.max(1.0) * 0.9;
        (p.t - w0).min(w1 - p.t) < self.px.max(0.17) || !(6.0 + rail..14.0 - rail).contains(&p.h)
    }

    fn on_mullion(&self, p: &WallPoint, (w0, w1): (f32, f32)) -> bool {
        let (upright, cross) = self.by_detail((0.09, 0.5), (0.06, 0.3));
        (p.t - (w0 + w1) / 2.0).abs() < upright || (p.h - 10.0).abs() < cross
    }

    /// Stars here and there.
    fn night_sky(&self, p: &WallPoint, sky: Px) -> Px {
        let (x, y) = p.out;
        if hash(x as u32 * 131 + y as u32 * 977).is_multiple_of(self.by_detail(23, 41)) {
            rgb(0xffeaa8)
        } else {
            sky
        }
    }

    /// A cloud in each window, and a glint on the glass.
    fn day_sky(&self, p: &WallPoint, w0: f32, sky: Px) -> Px {
        let white = rgb(0xffffff);
        if self.in_cloud(p, w0) {
            let underside = self.hd() && p.h < 11.0;
            return if underside { rgb(0xe4f4ff) } else { white };
        }
        if (p.out.0 + p.out.1) % self.by_detail(7, 11) == 0 {
            mix(sky, white, 0.45)
        } else {
            sky
        }
    }

    fn in_cloud(&self, p: &WallPoint, w0: f32) -> bool {
        let puff = |t: f32, h: f32, (kt, kh): (f32, f32)| {
            (p.t - (w0 + t)).powi(2) * kt + (p.h - h).powi(2) * kh < 1.0
        };
        puff(0.55, 11.2, (6.0, 0.6)) || (self.hd() && puff(0.85, 11.9, (9.0, 0.9)))
    }

    /// Wall clock between the whiteboard and the print.
    fn clock(&self, p: &WallPoint) -> Option<Px> {
        let (dx, dy) = ((p.t - 3.95) * TILE_HALF_W, p.h - 11.6);
        let r = (dx * dx + dy * dy).sqrt();
        if !p.left || r >= 2.2 {
            return None;
        }
        Some(if r >= 1.6 {
            FRAME
        } else {
            self.clock_face(dx, dy, r)
        })
    }

    fn clock_face(&self, dx: f32, dy: f32, r: f32) -> Px {
        let on_hand = |across: f32, along: f32, len: f32| {
            across.abs() < self.px * 0.6 && (-0.2..len).contains(&along)
        };
        if on_hand(dx, dy, 1.2) || on_hand(dy, dx, 0.9) {
            OUTLINE
        } else if r < self.px * 0.8 {
            rgb(0xb13e53)
        } else {
            rgb(0xf4f4f4)
        }
    }

    /// A framed mountain print.
    fn print(&self, p: &WallPoint) -> Option<Px> {
        let edge = (p.t - 4.4).min(6.1 - p.t);
        if !p.left || edge < 0.0 || !(8.6..14.4).contains(&p.h) {
            return None;
        }
        let rail = self.px.max(0.6);
        let inside = (8.6 + rail..14.4 - rail).contains(&p.h);
        let picture = inside.then(|| self.mountain(p));
        Some(
            picture
                .filter(|_| edge >= self.px.max(0.17))
                .unwrap_or(FRAME),
        )
    }

    fn mountain(&self, p: &WallPoint) -> Px {
        let off = p.t - 5.25;
        let below_peak = 13.0 - off.abs() * 3.4 - p.h;
        if below_peak <= 0.0 {
            self.dusk(p)
        } else if below_peak < 1.6 && off.abs() < 0.45 {
            rgb(0xf4f4f4)
        } else {
            self.slope(off, below_peak)
        }
    }

    /// Its right side is in shadow at HD.
    fn slope(&self, off: f32, below_peak: f32) -> Px {
        if self.hd() && below_peak > 2.6 && off > 0.0 {
            rgb(0x29366f)
        } else {
            rgb(0x3b5dc9)
        }
    }

    /// Behind the mountain: the sun, the evening sky, and a meadow at HD.
    fn dusk(&self, p: &WallPoint) -> Px {
        if (p.h - 13.1).abs() < 0.5 && (p.t - 5.85).abs() < 0.12 {
            rgb(0xb13e53)
        } else if self.hd() && p.h < 10.4 {
            rgb(0x38b764)
        } else {
            rgb(0xffcd75)
        }
    }

    /// Wainscot panelling with vertical grooves and a cap rail.
    fn wainscot(&self, p: &WallPoint) -> Option<Px> {
        if p.h >= 6.0 {
            return None;
        }
        let light = if p.h > 5.0 {
            self.by_detail(1.25, if p.h > 5.5 { 1.4 } else { 1.25 })
        } else if (p.t * 2.0).fract() < self.by_detail(0.1, 0.05) {
            0.8
        } else {
            1.0
        };
        Some(shade(p.wall.wainscot, light))
    }

    /// Subtle stripes at HD; window light warms the right wall.
    fn wallpaper(&self, p: &WallPoint) -> Px {
        let striped = self.hd() && (p.t * 3.0).fract() < 0.5;
        let stripe = if striped { 0.98 } else { 1.0 };
        let light = if p.left {
            1.0
        } else {
            0.97 + 0.03 * (p.h / WALL_H)
        };
        shade(p.wall.paint, light * stripe)
    }
}

/// Whether light from a window falls on the floor here.
fn in_beam(i: f32, j: f32) -> bool {
    let s = i - 0.45 * j;
    let lit = |&(w0, w1): &(f32, f32)| (w0 - 0.15..w1 - 0.35).contains(&s);
    (0.15..2.6).contains(&j) && WINDOWS.iter().any(lit)
}

/// Wood grain: faint streaks along each board, plus the odd knot.
fn grain(base: Px, row: u32, i: f32, across: f32) -> Px {
    let g = hash(row * 131 + (i * 9.0) as u32 * 17 + (across * 6.0) as u32);
    if g.is_multiple_of(9) {
        shade(base, 0.93)
    } else if g.is_multiple_of(53) {
        shade(base, 0.82)
    } else {
        shade_if(base, 1.05, across > 0.86)
    }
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

/// What happens in the office right now, for what glows and moves.
struct Moment {
    tick: usize,
    theme: Theme,
    /// Someone waits at the gate.
    alert: bool,
}

/// A piece of furniture: how to draw it, and what glows and moves on it, drawn untinted.
struct PropSpec {
    prop: Prop,
    /// Where it stands from back (0) to front, to know what covers what.
    depth: f32,
    build: fn(&mut Canvas),
    fx: fn(&mut Canvas, &Moment),
}

const fn still(prop: Prop, depth: f32, build: fn(&mut Canvas)) -> PropSpec {
    animated(prop, depth, build, |_, _| {})
}

const fn animated(
    prop: Prop,
    depth: f32,
    build: fn(&mut Canvas),
    fx: fn(&mut Canvas, &Moment),
) -> PropSpec {
    PropSpec {
        prop,
        depth,
        build,
        fx,
    }
}

const PROPS: [PropSpec; 9] = [
    still(Prop::Whiteboard, 1.0, build_whiteboard),
    animated(Prop::Desk, 2.4 + 0.6, build_desk, draw_code),
    animated(Prop::Racks, 5.65 + 0.45, build_racks, draw_leds),
    still(Prop::ToriiBack, 6.05 + 4.05, build_torii_back),
    animated(
        Prop::ToriiFront,
        6.05 + 5.85,
        build_torii_front,
        draw_lantern,
    ),
    still(Prop::Sofa, 0.5 + 4.2, build_sofa),
    animated(Prop::Table, 2.0 + 5.5, build_table, draw_steam),
    still(Prop::Plant, 1.0, build_plant),
    still(Prop::Lamp, 0.3 + 6.85, build_lamp),
];

struct Furniture {
    spec: &'static PropSpec,
    layer: RgbaImage,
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

fn build_whiteboard(cv: &mut Canvas) {
    let frame = rgb(0x94b0c2);
    draw_box(
        cv,
        &bx(0.05, 1.3, 0.2, 2.2, 5.0, 9.0, (frame, frame, rgb(0xf4f4f4))),
    );
    draw_box(cv, &bx(0.25, 1.5, 0.15, 1.8, 5.0, 0.8, flat(rgb(0x566c86))));
    for j in [1.45, 3.25] {
        draw_box(
            cv,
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
        seam(cv, (0.25, *j, *z), (0.25, j + len, *z), ink[k % 3]);
    }
    if cv.hd() {
        // A tiny bar chart and a sticky note.
        for (k, hgt) in [1.2, 2.0, 2.8].iter().enumerate() {
            let j = 2.75 + k as f32 * 0.18;
            seam(cv, (0.25, j, 10.0), (0.25, j, 10.0 + hgt), rgb(0xef7d57));
        }
        draw_box(
            cv,
            &bx(0.25, 1.4, 0.02, 0.25, 12.4, 1.4, flat(rgb(0xffcd75))),
        );
    }
}

fn build_desk(cv: &mut Canvas) {
    let screen = (rgb(0x333c57), rgb(0x1a1c2c), rgb(0x252a40));
    draw_box(cv, &bx(1.2, 0.15, 2.4, 0.95, 0.0, 6.0, wood()));
    for i0 in [1.45, 2.45] {
        draw_box(cv, &bx(i0 + 0.28, 0.35, 0.1, 0.1, 6.0, 2.0, flat(screen.0)));
        draw_box(cv, &bx(i0, 0.3, 0.65, 0.15, 8.0, 5.0, screen));
    }
    draw_box(
        cv,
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
        cv,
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
    if cv.hd() {
        build_desk_extras(cv);
    }
    add_outline(&mut cv.img);
    if cv.hd() {
        draw_keys(cv);
    }
    draw_drawers(cv);
}

/// A little succulent and a notebook.
fn build_desk_extras(cv: &mut Canvas) {
    draw_box(
        cv,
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
        cv,
        &bx(1.27, 0.27, 0.14, 0.14, 7.2, 1.0, flat(rgb(0x38b764))),
    );
    draw_box(
        cv,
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

/// Key rows on the keyboard.
fn draw_keys(cv: &mut Canvas) {
    for (k, jj) in [0.77, 0.85].iter().enumerate() {
        let mut i = 1.8 + k as f32 * 0.04;
        while i < 2.4 {
            let (x, y) = project(i, *jj, 6.6);
            cv.dot(x, y, rgb(0x94b0c2));
            i += 0.09;
        }
    }
}

/// Drawers on the front face (plane j = 1.1) with handles.
fn draw_drawers(cv: &mut Canvas) {
    let (_, left, _) = wood();
    for z in [2.0, 4.0] {
        seam(cv, (2.6, 1.1, z), (3.55, 1.1, z), shade(left, 0.7));
    }
    for z in [1.0, 3.0, 5.0] {
        let (x, y) = project(3.05, 1.1, z);
        cv.dot(x, y, rgb(0xffcd75));
    }
}

fn build_racks(cv: &mut Canvas) {
    for i0 in [4.7, 5.7] {
        draw_box(
            cv,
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
            seam(cv, (i0 + 0.12, 0.9, z), (i0 + 0.78, 0.9, z), bay);
        }
        if cv.hd() {
            seam(
                cv,
                (i0 + 0.45, 0.9, 0.8),
                (i0 + 0.45, 0.9, 14.2),
                shade(rgb(0x29304a), 1.25),
            );
        }
    }
}

/// A post of the gate, with its stone foot.
fn build_torii_post(cv: &mut Canvas, j: f32) {
    let stone = (rgb(0xb4b4bc), rgb(0x74747e), rgb(0x92929c));
    draw_box(cv, &bx(5.9, j, 0.3, 0.3, 0.0, 16.0, TORII_RED));
    draw_box(cv, &bx(5.85, j - 0.05, 0.4, 0.4, 0.0, 1.5, stone));
}

const TORII_RED: (Px, Px, Px) = (rgb(0xe05050), rgb(0xc0404c), rgb(0x92303f));

fn build_torii_back(cv: &mut Canvas) {
    build_torii_post(cv, 3.9);
    // Tie beam (nuki), top beam (kasagi) with its dark cap, and the name plaque.
    // They live in the back layer so the front post and anyone under the gate
    // overlap them.
    draw_box(cv, &bx(5.92, 3.6, 0.26, 2.9, 12.0, 1.5, TORII_RED));
    draw_box(cv, &bx(5.85, 3.3, 0.4, 3.5, 16.0, 1.5, TORII_RED));
    draw_box(
        cv,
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
        cv,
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
    add_outline(&mut cv.img);
    let (x, y) = project(6.13, 5.05, 14.6);
    cv.dot(x, y, rgb(0xffcd75));
    if cv.hd() {
        cv.dot(x, y + 0.5, rgb(0xffcd75));
    }
}

fn build_torii_front(cv: &mut Canvas) {
    build_torii_post(cv, 5.7);
    add_outline(&mut cv.img);
}

fn build_sofa(cv: &mut Canvas) {
    let (top, left, right) = (rgb(0x5b7fd6), rgb(0x3b5dc9), rgb(0x2f4aa3));
    draw_box(cv, &bx(0.1, 4.2, 0.35, 2.4, 0.0, 8.0, (top, left, right)));
    draw_box(cv, &bx(0.45, 4.2, 0.75, 2.4, 0.0, 3.5, (top, left, right)));
    for j0 in [3.95, 6.6] {
        draw_box(cv, &bx(0.1, j0, 1.1, 0.25, 0.0, 5.0, (top, left, right)));
    }
    // A throw pillow.
    draw_box(
        cv,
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
    seam(cv, (0.45, 5.4, 3.5), (1.2, 5.4, 3.5), shade(left, 0.8));
    if cv.hd() {
        seam(cv, (0.1, 5.4, 7.5), (0.45, 5.4, 7.5), shade(left, 0.8));
    }
}

fn build_table(cv: &mut Canvas) {
    draw_box(cv, &bx(1.7, 5.0, 0.6, 1.0, 0.0, 3.0, wood()));
    draw_box(
        cv,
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
    if cv.hd() {
        draw_box(
            cv,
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
}

fn build_plant(cv: &mut Canvas) {
    draw_box(
        cv,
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
}

fn build_lamp(cv: &mut Canvas) {
    draw_box(
        cv,
        &bx(0.3, 6.85, 0.08, 0.08, 0.0, 13.0, flat(rgb(0x333c57))),
    );
    draw_box(
        cv,
        &bx(0.22, 6.77, 0.24, 0.24, 0.0, 0.6, flat(rgb(0x333c57))),
    );
    draw_box(
        cv,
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
}

/// Scrolling code on both monitors (screen plane j = 0.45).
fn draw_code(cv: &mut Canvas, now: &Moment) {
    for (monitor, i0) in [1.45, 2.45].into_iter().enumerate() {
        draw_screen(cv, i0, monitor as u32 * 101, now.tick);
    }
}

/// The screen of the monitor at `i0`; `seed` sets its code apart from the other's.
fn draw_screen(cv: &mut Canvas, i0: f32, seed: u32, tick: usize) {
    // Rows of code, and the step from one letter and one row to the next.
    let (rows, step, dz) = if cv.hd() {
        (6, 0.085, 0.7)
    } else {
        (3, 0.17, 1.4)
    };
    let at = |col: f32, row: u32| project(i0 + 0.1 + col * step, 0.46, 12.2 - row as f32 * dz);
    for row in 0..rows {
        let line = hash((tick / 8) as u32 + row * 17 + seed);
        draw_code_line(cv, line, |col| at(col, row));
    }
    let cursor = cv.hd() && (tick / 15).is_multiple_of(2);
    if cursor {
        let (x, y) = at(0.0, rows);
        cv.dot(x, y, rgb(0xf4f4f4));
    }
}

/// A line of code made up from `seed`, with its columns `at` these points.
fn draw_code_line(cv: &mut Canvas, seed: u32, at: impl Fn(f32) -> (f32, f32)) {
    let colors = [rgb(0x73eff7), rgb(0xa7f070), rgb(0xffcd75), rgb(0xf4f4f4)];
    let (indent, len) = if cv.hd() {
        ((seed >> 4) % 3, 2 + seed % 5)
    } else {
        (0, 1 + seed % 3)
    };
    for k in 0..len {
        let (x, y) = at(indent as f32 + k as f32);
        cv.dot(x, y, colors[(seed as usize + k as usize) % 4]);
    }
}

/// Blinking lights on the servers.
fn draw_leds(cv: &mut Canvas, now: &Moment) {
    // Rows and columns, where the first light is, and the step to the next.
    let (rows, cols, (i, di), (z, dz)) = if cv.hd() {
        (10, 3, (0.16, 0.1), (13.6, 1.3))
    } else {
        (6, 2, (0.2, 0.35), (13.0, 2.2))
    };
    for (rack, i0) in [4.7, 5.7].iter().enumerate() {
        for light in 0..rows * cols {
            let (row, col) = (light / cols, light % cols);
            let seed = hash((now.tick / 6) as u32 * 31 + (rack * 64 + row * 8 + col) as u32);
            let (x, y) = project(i0 + i + col as f32 * di, 0.9, z - row as f32 * dz);
            cv.dot(x, y, led_color(seed));
        }
    }
}

fn led_color(seed: u32) -> Px {
    match seed % 7 {
        0 => rgb(0xffcd75),
        1 | 2 => rgb(0x1f6b3a),
        _ => rgb(0x38d96a),
    }
}

/// Paper lantern hanging from the tie beam, pulsing while someone waits.
fn draw_lantern(cv: &mut Canvas, now: &Moment) {
    if !now.alert {
        return;
    }
    let (x, y) = project(6.05, 4.95, 11.5);
    let c = if lantern_is_bright(now.tick) {
        rgb(0xffcd75)
    } else {
        rgb(0xef7d57)
    };
    cv.ellipse((x, y + 1.6), (1.5, 1.6), |p, _, _| *p = c);
    cv.block(x, y - 0.5, OUTLINE);
    cv.block(x - 0.5, y + 3.0, OUTLINE);
    if cv.hd() {
        cv.line((x - 1.2, y + 1.6), (x + 1.2, y + 1.6), shade(c, 0.8));
    }
}

fn lantern_is_bright(tick: usize) -> bool {
    tick % 20 < 12
}

/// Coffee steam.
fn draw_steam(cv: &mut Canvas, now: &Moment) {
    let (x, y) = project(1.95, 5.3, 5.5);
    let c = if now.theme == Theme::Day {
        rgb(0xffffff)
    } else {
        rgb(0x94b0c2)
    };
    let phase = (now.tick / 6) % 3;
    for k in 0..3 {
        let dx = [0.0, 0.5][(phase + k) % 2];
        let dy = k as f32 * 1.2 + (phase % 2) as f32 * 0.5;
        if cv.hd() {
            cv.dot(x + dx, y - dy, c);
        } else if k < 2 {
            cv.block(x + dx.round(), y - (dy * 1.6).round(), c);
        }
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
/// Long hair falling down the back, over the shirt. Tapers towards the ends so the shoulders
/// still show.
const HD_HAIR_BACK: [&str; 9] = [
    "....oDhhhhhhhhDo....",
    "....oDhhhhhhhhDo....",
    "....oDhhhhhhhhDo....",
    "....oDhhhhhhhhDo....",
    "....oDhhhhhhhhDo....",
    "....oDhhhhhhhhDo....",
    "......oDhhhhDo......",
    "......oDhhhhDo......",
    ".......oooooo.......",
];
/// Locks of long hair framing the face and falling over the shoulders.
const HD_HAIR_FRONT: [&str; 10] = [
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ohD..............Dho",
    "ooo..............ooo",
];

/// Rows of pixels, and the row of the frame they start at.
type Part = (i32, &'static [&'static str]);

/// The parts a character is put together from, at one detail level.
struct Art {
    size: (u32, u32),
    head_front: Part,
    /// Eyes closed, over `head_front`.
    blink: Part,
    head_back: Part,
    /// Long hair, over the head or under its back. Too fine for the native size.
    hair_front: Part,
    hair_back: Part,
    body: Part,
    typing: [Part; 2],
    stand: Part,
    /// The four phases of a stride.
    stride: [Part; 4],
    sit: Part,
}

const NATIVE_ART: Art = Art {
    size: (SPRITE_W, SPRITE_H),
    head_front: (0, &HEAD_FRONT),
    blink: (4, &["ohssSsssSo"]),
    head_back: (0, &HEAD_BACK),
    hair_front: (0, &[]),
    hair_back: (0, &[]),
    body: (7, &BODY_SIDE),
    typing: [(7, &BODY_TYPE_A), (7, &BODY_TYPE_B)],
    stand: (11, &LEGS_STAND),
    stride: [
        (11, &LEGS_STAND),
        (11, &LEGS_STEP_A),
        (11, &LEGS_STAND),
        (11, &LEGS_STEP_B),
    ],
    sit: (11, &LEGS_SIT),
};

const HD_ART: Art = Art {
    size: (SPRITE_W * 2, SPRITE_H * 2),
    head_front: (0, &HD_HEAD_FRONT),
    blink: (9, &["ohssssssssssssssssho", "odssssssssssssssssdo"]),
    head_back: (0, &HD_HEAD_BACK),
    hair_front: (10, &HD_HAIR_FRONT),
    hair_back: (10, &HD_HAIR_BACK),
    body: (14, &HD_BODY_SIDE),
    typing: [(14, &HD_BODY_TYPE_A), (14, &HD_BODY_TYPE_B)],
    stand: (22, &HD_LEGS_STAND),
    stride: [
        (22, &HD_LEGS_STAND),
        (22, &HD_LEGS_STEP_A),
        (22, &HD_LEGS_STAND),
        (22, &HD_LEGS_STEP_B),
    ],
    sit: (22, &HD_LEGS_SIT),
};

impl Art {
    fn body(&self, pose: Pose, tick: usize) -> Part {
        match pose {
            Pose::Work => self.typing[(tick / 5) % 2],
            Pose::Idle | Pose::Walk | Pose::Sit => self.body,
        }
    }

    fn legs(&self, pose: Pose, tick: usize) -> Part {
        match pose {
            Pose::Walk => self.stride[stride_phase(tick)],
            Pose::Sit => self.sit,
            Pose::Idle | Pose::Work => self.stand,
        }
    }

    /// The head and long hair, from the back layer to the front one.
    fn head(&self, look: &AgentLook, front: bool, tick: usize) -> Vec<Part> {
        let blink = (tick % 90 < 4).then_some(self.blink);
        let hair = |part: Part| look.long_hair.then_some(part);
        let parts = if front {
            [Some(self.head_front), blink, hair(self.hair_front)]
        } else {
            [hair(self.hair_back), Some(self.head_back), None]
        };
        parts.into_iter().flatten().collect()
    }
}

fn stride_phase(tick: usize) -> usize {
    (tick / 4) % 4
}

/// How far the upper body is lowered: on passing frames while walking, and slowly with each
/// breath when idle.
fn bob(pose: Pose, tick: usize) -> i32 {
    let down = match pose {
        Pose::Walk => stride_phase(tick) % 2,
        Pose::Idle | Pose::Sit => (tick / 20) % 2,
        Pose::Work => 0,
    };
    down as i32
}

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
        let (_, color) = PALETTE.iter().find(|(c, _)| *c == ch)?;
        Some(color(self))
    }
}

/// A colour that depends on who is drawn.
type LookColor = fn(&AgentLook) -> Px;

/// What each letter of the pixel maps stands for. Other characters are left clear.
const PALETTE: [(char, LookColor); 20] = [
    ('o', |_| OUTLINE),
    ('h', |look| look.hair),
    ('H', |look| mix(look.hair, rgb(0xffffff), 0.35)),
    ('d', |look| shade(look.hair, 0.7)),
    ('D', |look| shade(look.hair, 0.75)),
    ('s', |look| look.skin),
    ('S', |look| shade(look.skin, 0.82)),
    ('e', |_| OUTLINE),
    ('c', |look| look.shirt),
    ('C', |look| shade(look.shirt, 0.78)),
    ('L', |look| mix(look.shirt, rgb(0xffffff), 0.35)),
    ('p', |_| rgb(0x333c57)),
    ('P', |_| rgb(0x242a40)),
    ('f', |_| rgb(0x5a3c32)),
    ('F', |_| rgb(0x96705a)),
    ('b', |look| mix(look.skin, rgb(0xff7b9c), 0.45)),
    ('m', |_| rgb(0xaa4650)),
    ('w', |_| rgb(0xf4f4f4)),
    ('r', |_| rgb(0xb13e53)),
    ('y', |_| SPOTLIGHT),
];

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
            let e0 = corner(p, [a, c], [b, d]);
            let e1 = corner(p, [a, b], [c, d]);
            let e2 = corner(p, [d, c], [a, b]);
            let e3 = corner(p, [d, b], [a, c]);
            let (ox, oy) = (x as u32 * 2, y as u32 * 2);
            out.put_pixel(ox, oy, e0);
            out.put_pixel(ox + 1, oy, e1);
            out.put_pixel(ox, oy + 1, e2);
            out.put_pixel(ox + 1, oy + 1, e3);
        }
    }
    out
}

/// One of the four pixels `p` becomes: the colour of the two neighbours that `touch` that
/// corner when they agree, and the `others` differ.
fn corner(p: Px, touch: [Px; 2], others: [Px; 2]) -> Px {
    if touch[0] == touch[1] && !others.contains(&touch[0]) {
        touch[0]
    } else {
        p
    }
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
    let art = if hd { &HD_ART } else { &NATIVE_ART };
    let mut img = RgbaImage::from_pixel(art.size.0, art.size.1, TRANSPARENT);
    let (y, legs) = art.legs(pose, tick);
    paint_map(&mut img, legs, 0, y, look);
    let mut upper = vec![art.body(pose, tick)];
    upper.extend(art.head(look, front, tick));
    for (y, rows) in upper {
        paint_map(&mut img, rows, 0, y + bob(pose, tick), look);
    }
    if flip {
        imageops::flip_horizontal_in_place(&mut img);
    }
    img
}

/// A small picture from its pixel map, at the scene's detail level.
fn icon(rows: &[&str], look: &AgentLook, hd: bool) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(rows[0].len() as u32, rows.len() as u32, TRANSPARENT);
    paint_map(&mut img, rows, 0, 0, look);
    if hd { scale2x(&img) } else { img }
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

impl AgentSprite {
    /// The base pixel in the middle above everything that hovers over its head.
    pub fn above(&self) -> (f32, f32) {
        let (x, y) = self.corner();
        let mark = if self.alert { ALERT_AT.1 } else { FOCUS_AT.1 };
        ((x + SPRITE_W as i64 / 2) as f32, (y + mark) as f32)
    }

    /// The base pixel its feet are on.
    fn feet(&self) -> (f32, f32) {
        let (x, y) = project(self.pos.0, self.pos.1, 0.0);
        (x.round(), y.round())
    }

    /// The top left base pixel of its frame.
    fn corner(&self) -> (i64, i64) {
        let (x, y) = self.feet();
        let raised = if self.pose == Pose::Sit { 2 } else { 0 };
        let top = y as i64 - SPRITE_H as i64 + 1 - raised;
        (x as i64 - SPRITE_W as i64 / 2, top)
    }
}

/// Something that stands in the room.
enum Item<'a> {
    Prop(&'a Furniture),
    Agent(&'a AgentSprite),
}

impl Item<'_> {
    /// Where it stands from back (0) to front.
    fn depth(&self) -> f32 {
        match self {
            Item::Prop(f) => f.spec.depth,
            Item::Agent(a) => a.pos.0 + a.pos.1,
        }
    }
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

    pub fn detail(&self) -> u32 {
        self.detail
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
        self.furniture = const { &PROPS }
            .iter()
            .map(|spec| {
                let mut cv = Canvas::new(d, TRANSPARENT);
                (spec.build)(&mut cv);
                let mut layer = cv.img;
                if spec.prop != Prop::Lamp {
                    tint_image(&mut layer, tint);
                }
                Furniture { spec, layer }
            })
            .collect();
    }

    /// Composes the full frame at `BASE_W * detail` x `BASE_H * detail`.
    pub fn compose(&self, agents: &[AgentSprite], tick: usize) -> RgbaImage {
        let mut cv = Canvas {
            img: self.room.clone(),
            d: self.detail as f32,
        };
        let now = Moment {
            tick,
            theme: self.theme,
            alert: agents.iter().any(|a| a.alert),
        };
        for item in self.back_to_front(agents) {
            self.draw_item(&mut cv, item, &now);
        }
        // The inspected agent's marker goes on last, so furniture in front (the desk, the
        // gate) can hide its floor ring but never this.
        for a in agents.iter().filter(|a| a.focused) {
            self.draw_icon(&mut cv, a, &FOCUS_MARK, FOCUS_AT);
        }
        if self.theme == Theme::Night && self.custom_bg.is_none() {
            draw_night_lights(&mut cv, &now);
        }
        cv.img
    }

    fn back_to_front<'a>(&'a self, agents: &'a [AgentSprite]) -> Vec<Item<'a>> {
        let furniture = self.furniture.iter().map(Item::Prop);
        let mut items: Vec<Item> = furniture.chain(agents.iter().map(Item::Agent)).collect();
        let order = |a: &Item, b: &Item| a.depth().partial_cmp(&b.depth());
        items.sort_by(|a, b| order(a, b).unwrap_or(std::cmp::Ordering::Equal));
        items
    }

    fn draw_item(&self, cv: &mut Canvas, item: Item, now: &Moment) {
        match item {
            Item::Prop(f) => {
                imageops::overlay(&mut cv.img, &f.layer, 0, 0);
                (f.spec.fx)(cv, now);
            }
            Item::Agent(a) => self.draw_agent(cv, a, now.tick),
        }
    }

    fn draw_agent(&self, cv: &mut Canvas, a: &AgentSprite, tick: usize) {
        let (x, y) = a.feet();
        if a.focused {
            draw_spotlight(cv, (x, y - 0.3));
        }
        // Soft contact shadow.
        cv.ellipse((x, y - 0.3), (3.6, 1.3), |p, _, _| *p = shade(*p, 0.65));
        let mut frame = character_frame(&a.look, a.pose, a.front, a.flip, tick, cv.hd());
        // Lighter than the furniture, so agents stand out at night.
        let [r, g, b] = self.theme.tint();
        tint_image(&mut frame, [r.max(0.8), g.max(0.8), b.max(0.9)]);
        self.overlay(cv, &frame, a.corner());
        if a.alert && tick % 16 < 11 {
            self.draw_icon(cv, a, &ALERT_BUBBLE, ALERT_AT);
        }
    }

    /// Draws a small picture `offset` base pixels from the corner of an agent's frame.
    fn draw_icon(&self, cv: &mut Canvas, a: &AgentSprite, rows: &[&str], offset: (i64, i64)) {
        let picture = icon(rows, &a.look, cv.hd());
        let (x, y) = a.corner();
        self.overlay(cv, &picture, (x + offset.0, y + offset.1));
    }

    /// Lays `layer` over the canvas with its corner at a base pixel.
    fn overlay(&self, cv: &mut Canvas, layer: &RgbaImage, at: (i64, i64)) {
        let d = self.detail as i64;
        imageops::overlay(&mut cv.img, layer, at.0 * d, at.1 * d);
    }
}

/// The lamp, the monitors, and the lantern while someone waits.
fn draw_night_lights(cv: &mut Canvas, now: &Moment) {
    let lamp = project(0.33, 6.88, 13.0);
    glow(cv, lamp, 18.0, [255.0, 190.0, 110.0], 0.35);
    let monitors = project(2.4, 0.6, 10.0);
    glow(cv, monitors, 12.0, [115.0, 239.0, 247.0], 0.22);
    if now.alert {
        let lantern = project(6.05, 4.95, 10.0);
        let strength = if lantern_is_bright(now.tick) {
            0.35
        } else {
            0.2
        };
        glow(cv, lantern, 10.0, [255.0, 140.0, 90.0], strength);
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
    fn scale2x_rounds_a_diagonal() {
        let (o, x) = (TRANSPARENT, OUTLINE);
        let src = RgbaImage::from_fn(2, 2, |i, j| if i == j { x } else { o });
        let out = scale2x(&src);
        let row = |y| (0..4).map(|i| out[(i, y)] == x).collect::<Vec<bool>>();
        assert_eq!(row(0), [true, true, false, false]);
        assert_eq!(row(1), [true, false, true, false]);
        assert_eq!(row(2), [false, true, false, true]);
        assert_eq!(row(3), [false, false, true, true]);
    }

    #[test]
    fn pixel_maps_are_even_and_every_letter_has_a_colour() {
        for art in [&NATIVE_ART, &HD_ART] {
            let mut parts = vec![art.head_front, art.blink, art.head_back, art.body];
            parts.extend([art.hair_front, art.hair_back, art.stand, art.sit]);
            parts.extend(art.typing.into_iter().chain(art.stride));
            for (y, rows) in parts {
                assert!(y as usize + rows.len() <= art.size.1 as usize);
                for row in rows {
                    assert_eq!(row.len(), art.size.0 as usize, "{row}");
                }
                let letters = rows.iter().flat_map(|row| row.chars());
                for ch in letters.filter(|ch| *ch != '.') {
                    let known = PALETTE.iter().filter(|(c, _)| *c == ch).count();
                    assert_eq!(known, 1, "{ch}");
                }
            }
        }
    }

    #[test]
    fn long_hair_shows_from_both_sides_at_hd() {
        let look = |long| AgentLook::from_colors("a", [200, 10, 10], [10, 10, 200], long);
        for front in [true, false] {
            let frame = |long| character_frame(&look(long), Pose::Idle, front, false, 0, true);
            assert!(frame(true) != frame(false), "front: {front}");
        }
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
