use std::{cmp::Ordering, collections::VecDeque, path::Path};

use image::{imageops, DynamicImage, Rgba, RgbaImage};
use ratatui::{layout::Rect, Frame};
use ratatui_image::{
    picker::{Picker, ProtocolType},
    protocol::StatefulProtocol,
    StatefulImage,
};

use crate::config::{AgentConfig, AgentStyle, HexColor, Station, StudioConfig, WorkProp};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Facing {
    DownRight,
    DownLeft,
    UpRight,
    UpLeft,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnimState {
    Idle,
    Walk,
    Work,
}

pub struct IsometricAgent {
    pub id: String,
    pub name: String,
    pub role: String,
    pub station: Station,
    pub home_station: Station,
    pub command: Option<String>,
    pub hotkey: Option<char>,
    pub hotkey_station: Station,
    pub outfit: HexColor,
    pub hair: HexColor,
    pub open_cardigan: bool,
    pub style: AgentStyle,
    pub prop: WorkProp,
    pub x: f32,
    pub y: f32,
    pub waypoints: VecDeque<(f32, f32)>,
    pub facing: Facing,
    pub anim: AnimState,
    pub is_alert: bool,
}

impl IsometricAgent {
    pub fn from_config(cfg: &AgentConfig, idx: usize) -> Self {
        let (x, y) = IsometricStudioRenderer::station_coords(cfg.station, idx);
        Self {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            role: cfg.role.clone(),
            station: cfg.station,
            home_station: cfg.station,
            command: cfg.command.clone(),
            hotkey: cfg.hotkey,
            hotkey_station: cfg.hotkey_station,
            outfit: cfg.outfit,
            hair: cfg.hair,
            open_cardigan: cfg.open_cardigan,
            style: cfg.style,
            prop: cfg.prop,
            x,
            y,
            waypoints: VecDeque::new(),
            facing: Facing::DownRight,
            anim: if cfg.alert {
                AnimState::Idle
            } else {
                AnimState::Work
            },
            is_alert: cfg.alert,
        }
    }

    #[cfg(test)]
    pub fn new(id: &str, name: &str, role: &str, station: &str, idx: usize) -> Self {
        let st = Station::parse(station).unwrap_or(Station::DevDesk);
        let default_cfg = StudioConfig::default();
        let template = default_cfg
            .agents
            .iter()
            .find(|a| a.id == id)
            .cloned()
            .unwrap_or_else(|| AgentConfig {
                id: id.to_string(),
                name: name.to_string(),
                role: role.to_string(),
                station: st,
                command: None,
                hotkey: None,
                hotkey_station: st,
                outfit: HexColor::from_rgb(112, 198, 255),
                hair: HexColor::from_rgb(42, 46, 62),
                open_cardigan: false,
                style: AgentStyle::Plain,
                prop: WorkProp::None,
                sprite: None,
                alert: false,
            });
        let mut agent = Self::from_config(&template, idx);
        agent.name = name.to_string();
        agent.role = role.to_string();
        agent.station = st;
        let (x, y) = IsometricStudioRenderer::station_coords(st, idx);
        agent.x = x;
        agent.y = y;
        agent
    }

    /// Routes through a central hallway waypoint so agents walk around desks cleanly.
    pub fn walk_to_station(&mut self, station: Station, idx: usize) {
        self.station = station;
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenderMode {
    NativePixel,
    HdHalfblocks,
    HdKitty,
    HdSixel,
    HdIterm2,
}

impl RenderMode {
    pub fn next(self) -> Self {
        match self {
            Self::NativePixel => Self::HdHalfblocks,
            Self::HdHalfblocks => Self::HdKitty,
            Self::HdKitty => Self::HdSixel,
            Self::HdSixel => Self::HdIterm2,
            Self::HdIterm2 => Self::NativePixel,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NativePixel => "Native Pixel",
            Self::HdHalfblocks => "HD Halfblocks",
            Self::HdKitty => "HD Kitty",
            Self::HdSixel => "HD Sixel",
            Self::HdIterm2 => "HD iTerm2",
        }
    }
}

pub struct IsometricStudioRenderer {
    mode: RenderMode,
    picker: Picker,
    picker_queried: bool,
    image_state: Option<StatefulProtocol>,
    last_hd_key: Option<u64>,
    bg_layer: RgbaImage,
    sheets: Vec<(String, RgbaImage)>,
    frame_w: u32,
    frame_h: u32,
}

impl IsometricStudioRenderer {
    pub fn from_config(cfg: &StudioConfig) -> Self {
        // Start in pure NativePixel mode without querying terminal graphics protocols,
        // avoiding any terminal-initiated display prompts at startup.
        let mut picker = Picker::from_fontsize((8, 16));
        picker.set_protocol_type(ProtocolType::Halfblocks);

        let load_rgba = |p: &Path| -> Option<RgbaImage> {
            if p.is_file() {
                image::open(p).ok().map(|img| img.to_rgba8())
            } else {
                None
            }
        };

        let bg_layer = load_rgba(&cfg.office_bg).unwrap_or_else(Self::procedural_office_bg);

        let mut sheets = Vec::with_capacity(cfg.agents.len());
        for agent in &cfg.agents {
            let fallback_path = Path::new("assets/chars").join(format!("{}.png", agent.id));
            let sprite_path = agent.sprite.as_deref().unwrap_or(&fallback_path);
            let [r, g, b] = agent.outfit.0;
            let sheet = load_rgba(sprite_path)
                .unwrap_or_else(|| Self::procedural_sprite_sheet(Rgba([r, g, b, 255])));
            sheets.push((agent.id.clone(), sheet));
        }

        Self {
            mode: RenderMode::NativePixel,
            picker,
            picker_queried: false,
            image_state: None,
            last_hd_key: None,
            bg_layer,
            sheets,
            frame_w: 64,
            frame_h: 96,
        }
    }

    pub fn protocol_name(&self) -> &'static str {
        self.mode.label()
    }

    pub fn cycle_protocol(&mut self) {
        self.mode = self.mode.next();
        self.image_state = None;
        self.last_hd_key = None;

        if let Some(proto) = match self.mode {
            RenderMode::NativePixel => None,
            RenderMode::HdHalfblocks => Some(ProtocolType::Halfblocks),
            RenderMode::HdKitty => Some(ProtocolType::Kitty),
            RenderMode::HdSixel => Some(ProtocolType::Sixel),
            RenderMode::HdIterm2 => Some(ProtocolType::Iterm2),
        } {
            if !self.picker_queried && proto != ProtocolType::Halfblocks {
                if let Ok(queried) = Picker::from_query_stdio() {
                    self.picker = queried;
                }
                self.picker_queried = true;
            }
            self.picker.set_protocol_type(proto);
        }
    }

    pub fn station_coords(station: Station, idx: usize) -> (f32, f32) {
        let jitter = ((idx / 3) as f32) * 26.0;
        match station {
            Station::Whiteboard => (265.0 + jitter, 200.0),
            Station::DevDesk => (455.0 - jitter, 185.0),
            Station::ServerRack => (565.0 + jitter, 205.0),
            Station::ApprovalGate => (585.0 - jitter, 305.0),
            Station::Lounge => (310.0 + ((idx % 4) as f32) * 44.0, 315.0 + ((idx % 3) as f32) * 14.0),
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

    pub fn render(
        &mut self,
        f: &mut Frame,
        area: Rect,
        agents: &[IsometricAgent],
        tick: usize,
        midnight_mode: bool,
        has_approval: bool,
    ) {
        if self.mode == RenderMode::NativePixel {
            crate::micro_studio::render_micro_studio(
                f.buffer_mut(),
                area,
                agents,
                tick,
                midnight_mode,
                has_approval,
            );
            return;
        }

        // Compute a lightweight state key so HD image protocols only re-composite & re-encode
        // when an animation frame, alert blink, or agent pixel position actually changes.
        let mut hd_key = (tick / 3) as u64 ^ (((tick % 10 < 5) as u64) << 62);
        for agent in agents {
            hd_key = hd_key.wrapping_mul(1099511628211);
            hd_key ^= (agent.x.round() as i64 as u64).wrapping_shl(16)
                ^ (agent.y.round() as i64 as u64)
                ^ ((agent.is_alert as u64) << 48);
        }

        if self.image_state.is_none() || self.last_hd_key != Some(hd_key) {
            let mut canvas = self.bg_layer.clone();

            let mut order: Vec<usize> = (0..agents.len()).collect();
            order.sort_by(|&a, &b| agents[a].y.partial_cmp(&agents[b].y).unwrap_or(Ordering::Equal));

            for idx in order {
                let agent = &agents[idx];
                let px = agent.x.round() as i64;
                let py = agent.y.round() as i64;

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
            self.image_state = Some(self.picker.new_resize_protocol(dyn_img));
            self.last_hd_key = Some(hd_key);
        }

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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn test_renderer(mode: RenderMode) -> IsometricStudioRenderer {
        let mut picker = Picker::from_fontsize((8, 16));
        picker.set_protocol_type(ProtocolType::Halfblocks);
        IsometricStudioRenderer {
            mode,
            picker,
            picker_queried: true,
            image_state: None,
            last_hd_key: None,
            bg_layer: IsometricStudioRenderer::procedural_office_bg(),
            sheets: vec![
                (
                    "sora".to_string(),
                    IsometricStudioRenderer::procedural_sprite_sheet(Rgba([112, 198, 255, 255])),
                ),
                (
                    "mina".to_string(),
                    IsometricStudioRenderer::procedural_sprite_sheet(Rgba([255, 134, 180, 255])),
                ),
                (
                    "ren".to_string(),
                    IsometricStudioRenderer::procedural_sprite_sheet(Rgba([138, 232, 168, 255])),
                ),
            ],
            frame_w: 64,
            frame_h: 96,
        }
    }

    #[test]
    fn native_pixel_renders_room_and_floating_badges_across_sizes() {
        let mut renderer = test_renderer(RenderMode::NativePixel);
        let agents = vec![
            IsometricAgent::new("sora", "Sora", "/to-spec", "Whiteboard", 0),
            IsometricAgent::new("mina", "Mina", "/tdd", "DevDesk", 1),
            IsometricAgent::new("ren", "Ren", "/qa", "ServerRack", 2),
        ];

        // Edge & standard sizes must never panic
        for &(w, h) in &[(0, 0), (3, 3), (24, 8), (84, 24), (140, 44)] {
            let bw = w.max(1);
            let bh = h.max(1);
            let backend = TestBackend::new(bw, bh);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| renderer.render(f, Rect::new(0, 0, w, h), &agents, 7, false, true))
                .unwrap();

            if w >= 80 && h >= 22 {
                let buf = terminal.backend().buffer();
                let dump: String = (0..h)
                    .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(dump.contains("▀"), "expected halfblock pixel art");
                assert!(dump.contains("Sora"), "expected Sora floating badge");
                assert!(dump.contains("Mina"), "expected Mina floating badge");
                assert!(dump.contains("Ren"), "expected Ren floating badge");
            }
        }
    }

    #[test]
    fn hd_halfblocks_renders_visible_cells() {
        let mut renderer = test_renderer(RenderMode::HdHalfblocks);
        let agents = vec![IsometricAgent::new("sora", "Sora", "/to-spec", "Whiteboard", 0)];

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| renderer.render(f, Rect::new(0, 0, 60, 20), &agents, 0, false, false))
            .unwrap();

        let buf = terminal.backend().buffer();
        let non_blank = (0..20)
            .flat_map(|y| (0..60).map(move |x| buf[(x, y)].symbol()))
            .filter(|s| !s.trim().is_empty())
            .count();
        assert!(non_blank > 100, "expected rendered halfblock cells, got {non_blank}");
    }

    #[test]
    fn render_mode_cycle_forms_closed_loop() {
        let mut m = RenderMode::NativePixel;
        for _ in 0..5 {
            m = m.next();
        }
        assert_eq!(m, RenderMode::NativePixel);
    }
}
