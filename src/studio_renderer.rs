use std::{cmp::Ordering, collections::VecDeque, path::Path};

use image::{imageops, DynamicImage, Rgba, RgbaImage};
use ratatui::{layout::Rect, Frame};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Facing {
    DownRight,
    DownLeft,
    UpRight,
    UpLeft,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AnimState {
    Idle,
    Walk,
    Work,
}

pub struct IsometricAgent {
    pub id: String,
    pub name: String,
    pub role: String,
    pub station: String,
    pub x: f32,
    pub y: f32,
    pub waypoints: VecDeque<(f32, f32)>,
    pub facing: Facing,
    pub anim: AnimState,
    pub is_alert: bool,
}

impl IsometricAgent {
    pub fn new(id: &str, name: &str, role: &str, station: &str, idx: usize) -> Self {
        let (x, y) = IsometricStudioRenderer::station_coords(station, idx);
        Self {
            id: id.to_string(),
            name: name.to_string(),
            role: role.to_string(),
            station: station.to_string(),
            x,
            y,
            waypoints: VecDeque::new(),
            facing: Facing::DownRight,
            anim: AnimState::Work,
            is_alert: false,
        }
    }

    /// Routes through a central hallway waypoint so agents walk around desks cleanly.
    pub fn walk_to_station(&mut self, station: &str, idx: usize) {
        self.station = station.to_string();
        let dest = IsometricStudioRenderer::station_coords(station, idx);
        let hallway = (435.0, 305.0);
        self.waypoints.clear();

        if (self.x - dest.0).abs() > 90.0 || (self.y - dest.1).abs() > 70.0 {
            self.waypoints.push_back(hallway);
        }
        self.waypoints.push_back(dest);
    }

    pub fn tick_walk(&mut self, speed: f32) {
        let Some(&(tx, ty)) = self.waypoints.front() else {
            self.anim = if self.is_alert {
                AnimState::Idle
            } else {
                AnimState::Work
            };
            return;
        };

        let dx = tx - self.x;
        let dy = ty - self.y;
        let dist = (dx * dx + dy * dy).sqrt();

        if dist <= speed {
            self.x = tx;
            self.y = ty;
            self.waypoints.pop_front();
            if self.waypoints.is_empty() {
                self.anim = AnimState::Work;
                self.facing = if self.x < 420.0 {
                    Facing::UpLeft
                } else {
                    Facing::UpRight
                };
            }
            return;
        }

        self.anim = AnimState::Walk;
        self.x += (dx / dist) * speed;
        self.y += (dy / dist) * speed;

        self.facing = match (dx >= 0.0, dy >= 0.0) {
            (true, true) => Facing::DownRight,
            (false, true) => Facing::DownLeft,
            (true, false) => Facing::UpRight,
            (false, false) => Facing::UpLeft,
        };
    }
}

pub struct IsometricStudioRenderer {
    picker: Picker,
    image_state: Option<StatefulProtocol>,
    bg_layer: RgbaImage,
    sheets: Vec<(String, RgbaImage)>,
    frame_w: u32,
    frame_h: u32,
}

impl IsometricStudioRenderer {
    pub fn new() -> Self {
        let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));

        let load_rgba = |p: &str| -> Option<RgbaImage> {
            if Path::new(p).is_file() {
                image::open(p).ok().map(|img| img.to_rgba8())
            } else {
                None
            }
        };

        let bg_layer = load_rgba("assets/office_bg.png").unwrap_or_else(Self::procedural_office_bg);

        let palette = [
            ("sora", Rgba([112, 198, 255, 255])),
            ("mina", Rgba([255, 134, 180, 255])),
            ("ren", Rgba([138, 232, 168, 255])),
        ];

        let mut sheets = Vec::new();
        for (id, color) in palette {
            let sheet = load_rgba(&format!("assets/chars/{id}.png"))
                .unwrap_or_else(|| Self::procedural_sprite_sheet(color));
            sheets.push((id.to_string(), sheet));
        }

        Self {
            picker,
            image_state: None,
            bg_layer,
            sheets,
            frame_w: 64,
            frame_h: 96,
        }
    }

    pub fn station_coords(station: &str, idx: usize) -> (f32, f32) {
        match station {
            "Whiteboard" => (255.0, 225.0),
            "DevDesk" => (375.0, 255.0),
            "ServerRack" => (555.0, 195.0),
            "ApprovalGate" => (505.0, 345.0),
            _ => (185.0 + (idx as f32) * 52.0, 340.0),
        }
    }

    fn extract_frame(&self, sheet: &RgbaImage, agent: &IsometricAgent, tick: usize) -> RgbaImage {
        let row = match (agent.anim, agent.facing) {
            (AnimState::Idle, _) => 0,
            (AnimState::Walk, Facing::DownRight | Facing::DownLeft) => 1,
            (AnimState::Walk, Facing::UpRight | Facing::UpLeft) => 2,
            (AnimState::Work, _) => 3,
        };
        let col = ((tick / 3) % 4) as u32;
        let sx = (col * self.frame_w).min(sheet.width().saturating_sub(self.frame_w));
        let sy = (row * self.frame_h).min(sheet.height().saturating_sub(self.frame_h));

        let cropped = imageops::crop_imm(sheet, sx, sy, self.frame_w, self.frame_h).to_image();
        if matches!(agent.facing, Facing::DownLeft | Facing::UpLeft) {
            imageops::flip_horizontal(&cropped)
        } else {
            cropped
        }
    }

    pub fn render(&mut self, f: &mut Frame, area: Rect, agents: &[IsometricAgent], tick: usize) {
        let mut canvas = self.bg_layer.clone();

        let mut order: Vec<usize> = (0..agents.len()).collect();
        order.sort_by(|&a, &b| agents[a].y.partial_cmp(&agents[b].y).unwrap_or(Ordering::Equal));

        for idx in order {
            let agent = &agents[idx];
            let px = agent.x.round() as i64;
            let py = agent.y.round() as i64;

            // Soft contact shadow
            let shadow = RgbaImage::from_pixel(34, 8, Rgba([12, 12, 20, 115]));
            imageops::overlay(&mut canvas, &shadow, px + 15, py + (self.frame_h as i64) - 8);

            if let Some((_, sheet)) = self.sheets.iter().find(|(id, _)| id == &agent.id) {
                let frame = self.extract_frame(sheet, agent, tick);
                imageops::overlay(&mut canvas, &frame, px, py);
            }

            if agent.is_alert && tick % 10 < 5 {
                let beacon = RgbaImage::from_pixel(12, 12, Rgba([255, 92, 112, 240]));
                imageops::overlay(&mut canvas, &beacon, px + 26, py - 14);
            }
        }

        let dyn_img = DynamicImage::ImageRgba8(canvas);
        let protocol = self.picker.new_resize_protocol(dyn_img);
        self.image_state = Some(protocol);

        if let Some(ref mut proto) = self.image_state {
            f.render_stateful_widget(StatefulImage::default(), area, proto);
        }
    }

    /// Built-in 960x540 isometric floor & workstation fallback when assets/office_bg.png is absent.
    fn procedural_office_bg() -> RgbaImage {
        let mut img = RgbaImage::from_pixel(960, 540, Rgba([20, 24, 36, 255]));
        let cx = 480i32;
        let cy = 290i32;

        // Isometric diamond floor
        for y in 120..500 {
            for x in 100..860 {
                let dx = (x - cx) as f32 / 360.0;
                let dy = (y - cy) as f32 / 180.0;
                if dx.abs() + dy.abs() <= 1.0 {
                    let tile = (((x / 32) + (y / 16)) % 2) as u8;
                    let c = if tile == 0 {
                        Rgba([46, 52, 72, 255])
                    } else {
                        Rgba([40, 46, 65, 255])
                    };
                    img.put_pixel(x as u32, y as u32, c);
                }
            }
        }

        // Station markers (Whiteboard, DevDesk, ServerRack, ApprovalGate, Lounge)
        let stations = [
            (255, 225, Rgba([100, 180, 255, 255])),
            (375, 255, Rgba([180, 120, 255, 255])),
            (555, 195, Rgba([95, 220, 150, 255])),
            (505, 345, Rgba([255, 110, 120, 255])),
            (215, 340, Rgba([245, 190, 105, 255])),
        ];
        for (sx, sy, col) in stations {
            let block = RgbaImage::from_pixel(56, 28, col);
            imageops::overlay(&mut img, &block, sx, sy + 64);
        }
        img
    }

    /// Built-in 4x4 (256x384) chibi sprite sheet fallback when assets/chars/<id>.png is absent.
    fn procedural_sprite_sheet(accent: Rgba<u8>) -> RgbaImage {
        let mut sheet = RgbaImage::from_pixel(256, 384, Rgba([0, 0, 0, 0]));
        for row in 0..4u32 {
            for col in 0..4u32 {
                let ox = col * 64;
                let oy = row * 96;
                let bob = if row == 1 || row == 2 {
                    if col % 2 == 0 { 0 } else { 3 }
                } else if col == 2 {
                    1
                } else {
                    0
                };

                // Head
                let head = RgbaImage::from_pixel(28, 26, Rgba([250, 224, 204, 255]));
                imageops::overlay(&mut sheet, &head, (ox + 18) as i64, (oy + 18 - bob) as i64);

                // Hair / visor
                let hair = RgbaImage::from_pixel(30, 12, accent);
                imageops::overlay(&mut sheet, &hair, (ox + 17) as i64, (oy + 14 - bob) as i64);

                // Torso
                let body = RgbaImage::from_pixel(26, 28, accent);
                imageops::overlay(&mut sheet, &body, (ox + 19) as i64, (oy + 44 - bob) as i64);

                // Feet stride
                let stride = if row == 1 || row == 2 {
                    (col as i64 - 1) * 3
                } else {
                    0
                };
                let foot = RgbaImage::from_pixel(10, 12, Rgba([34, 38, 52, 255]));
                imageops::overlay(&mut sheet, &foot, (ox + 19) as i64 + stride, (oy + 72) as i64);
                imageops::overlay(&mut sheet, &foot, (ox + 35) as i64 - stride, (oy + 72) as i64);
            }
        }
        sheet
    }
}
