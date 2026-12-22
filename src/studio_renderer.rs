use std::{cmp::Ordering, collections::VecDeque, path::Path};

use image::{imageops, DynamicImage, Rgba, RgbaImage};
use ratatui::{layout::Rect, Frame};
use ratatui_image::{
    picker::{Picker, ProtocolType},
    protocol::{Protocol, StatefulProtocol},
    Image, Resize, StatefulImage,
};

use crate::config::{AgentConfig, AgentStyle, Harness, HexColor, Station, StudioConfig, WorkProp};
use crate::scene::{self, AgentLook, AgentSprite, Pose, Scene, Theme, BASE_H, BASE_W, MAX_DETAIL};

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
    /// Which of the station's spots this agent holds (see [`free_slot`]).
    pub slot: usize,
    pub home_station: Station,
    pub command: Option<String>,
    pub hotkey: Option<char>,
    pub hotkey_station: Station,
    pub outfit: HexColor,
    pub hair: HexColor,
    pub open_cardigan: bool,
    pub style: AgentStyle,
    pub prop: WorkProp,
    /// Position in room tile coordinates (see [`scene`]). This drives movement.
    pub pos: (f32, f32),
    /// The same position on the 960x540 office background, for the native and HD modes.
    pub x: f32,
    pub y: f32,
    /// Remaining route, in tile coordinates.
    pub waypoints: VecDeque<(f32, f32)>,
    pub facing: Facing,
    /// Facing to adopt once the agent arrives at its station.
    pub arrive_facing: Facing,
    pub anim: AnimState,
    pub is_alert: bool,
    /// Set once the agent is sent somewhere; until then it rests at its home station
    /// rather than looking busy.
    pub active: bool,
    pub harness: Option<Harness>,
    /// Being inspected (`Tab`): drawn with a light ring under the feet.
    pub focused: bool,
}

/// Walking speed in tiles per tick.
pub const WALK_SPEED: f32 = 0.055;

/// Maps room tile coordinates onto the 960x540 office background that the native and HD
/// modes draw on (a least-squares fit through the five stations of both layouts).
pub fn tile_to_px((i, j): (f32, f32)) -> (f32, f32) {
    (274.4 + 60.4 * i - 9.6 * j, 119.0 + 2.55 * i + 36.8 * j)
}

/// The first spot at `station` that none of `others` holds or is walking to. When all are
/// taken, the one fewest share.
pub fn free_slot<'a>(
    others: impl IntoIterator<Item = &'a IsometricAgent>,
    station: Station,
) -> usize {
    let mut taken = [0usize; scene::STATION_SLOTS];
    for a in others.into_iter().filter(|a| a.station == station) {
        taken[a.slot % scene::STATION_SLOTS] += 1;
    }
    (0..scene::STATION_SLOTS)
        .min_by_key(|&k| taken[k])
        .unwrap_or(0)
}

impl IsometricAgent {
    /// An agent standing at its home station, in spot `slot`.
    pub fn from_config(cfg: &AgentConfig, slot: usize) -> Self {
        let (pos, facing) = scene::station_spot(cfg.station, slot);
        let (x, y) = tile_to_px(pos);
        Self {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            role: cfg.role.clone(),
            station: cfg.station,
            slot,
            home_station: cfg.station,
            command: cfg.command.clone(),
            hotkey: cfg.hotkey,
            hotkey_station: cfg.hotkey_station,
            outfit: cfg.outfit,
            hair: cfg.hair,
            open_cardigan: cfg.open_cardigan,
            style: cfg.style,
            prop: cfg.prop,
            pos,
            x,
            y,
            waypoints: VecDeque::new(),
            facing,
            arrive_facing: facing,
            anim: AnimState::Idle,
            is_alert: cfg.alert,
            active: false,
            harness: cfg.harness,
            focused: false,
        }
    }

    #[cfg(test)]
    pub fn new(id: &str, name: &str, role: &str, st: Station, idx: usize) -> Self {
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
                harness: None,
                model: None,
                effort: None,
                permission_mode: None,
                worktree: None,
                skills: Vec::new(),
            });
        let mut agent = Self::from_config(&template, idx);
        agent.name = name.to_string();
        agent.role = role.to_string();
        agent.station = st;
        agent.slot = idx;
        let (pos, facing) = scene::station_spot(st, idx);
        agent.set_pos(pos);
        agent.facing = facing;
        agent.arrive_facing = facing;
        agent
    }

    fn set_pos(&mut self, pos: (f32, f32)) {
        self.pos = pos;
        (self.x, self.y) = tile_to_px(pos);
    }

    /// Plans a route around the furniture to spot `slot` of `station`. Which spot is free
    /// is the caller's to know: [`crate::app::App::walk_agent`] picks it.
    pub fn walk_to_station(&mut self, station: Station, slot: usize) {
        self.station = station;
        self.slot = slot;
        self.active = true;
        let (dest, facing) = scene::station_spot(station, slot);
        self.arrive_facing = facing;
        self.waypoints = scene::find_path(self.pos, dest).into();
    }

    pub fn tick_walk(&mut self, speed: f32) {
        let Some(&(ti, tj)) = self.waypoints.front() else {
            self.anim = if self.active && !self.is_alert && self.station != Station::Lounge {
                AnimState::Work
            } else {
                AnimState::Idle
            };
            return;
        };

        let (di, dj) = (ti - self.pos.0, tj - self.pos.1);
        let dist = (di * di + dj * dj).sqrt();

        if dist <= speed {
            self.set_pos((ti, tj));
            self.waypoints.pop_front();
            if self.waypoints.is_empty() {
                self.facing = self.arrive_facing;
            }
            return;
        }

        self.anim = AnimState::Walk;
        self.set_pos((
            self.pos.0 + di / dist * speed,
            self.pos.1 + dj / dist * speed,
        ));

        // Screen-space direction: x grows with (i - j), y grows with (i + j).
        let (sx, sy) = (di - dj, di + dj);
        self.facing = match (sx >= 0.0, sy >= 0.0) {
            (true, true) => Facing::DownRight,
            (false, true) => Facing::DownLeft,
            (true, false) => Facing::UpRight,
            (false, false) => Facing::UpLeft,
        };
    }

    fn sprite(&self) -> AgentSprite {
        let pose = match self.anim {
            AnimState::Walk => Pose::Walk,
            AnimState::Idle if self.station == Station::Lounge => Pose::Sit,
            AnimState::Idle => Pose::Idle,
            AnimState::Work => Pose::Work,
        };
        let front = matches!(self.facing, Facing::DownRight | Facing::DownLeft);
        let flip = matches!(self.facing, Facing::DownLeft | Facing::UpLeft);
        AgentSprite {
            look: AgentLook::from_colors(
                &self.id,
                self.hair.0,
                self.outfit.0,
                self.style == AgentStyle::Ponytail,
            ),
            pos: self.pos,
            pose,
            front,
            flip,
            alert: self.is_alert,
            focused: self.focused,
        }
    }
}

/// Picks the image protocol to draw with.
///
/// `override_` is `HAKONIWA_GRAPHICS` (kitty, sixel, iterm2 or halfblocks); anything else
/// keeps the automatic choice. iTerm2 asks "Allow Terminal-Initiated Display?" for every
/// OSC 1337 inline image, which is every animation frame, so in iTerm2 the office is drawn
/// with Sixel, which iTerm2 shows without asking. WezTerm shows OSC 1337 images silently.
pub fn choose_protocol(
    detected: ProtocolType,
    term_program: &str,
    lc_terminal: &str,
    override_: &str,
) -> ProtocolType {
    match override_.trim().to_ascii_lowercase().as_str() {
        "kitty" => return ProtocolType::Kitty,
        "sixel" => return ProtocolType::Sixel,
        "iterm2" | "iterm" => return ProtocolType::Iterm2,
        "halfblocks" | "halfblock" | "blocks" => return ProtocolType::Halfblocks,
        _ => {}
    }
    let in_iterm = term_program.contains("iTerm") || lc_terminal.contains("iTerm");
    if in_iterm && detected == ProtocolType::Iterm2 {
        ProtocolType::Sixel
    } else {
        detected
    }
}

/// Below this scale the office is cropped rather than shrunk, when enough of it shows.
const CROP_BELOW: f32 = 0.75;

/// Whether a 1:1 crop of `base` into a `tw`×`th` canvas keeps at least half of each side.
fn crop_shows_enough(base: &RgbaImage, tw: u32, th: u32) -> bool {
    tw * 2 >= base.width() && th * 2 >= base.height()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenderMode {
    /// The detailed pixel-art room, drawn with the terminal's best image protocol.
    Diorama,
    NativePixel,
    HdHalfblocks,
    HdKitty,
    HdSixel,
    HdIterm2,
}

impl RenderMode {
    pub fn next(self) -> Self {
        match self {
            Self::Diorama => Self::NativePixel,
            Self::NativePixel => Self::HdHalfblocks,
            Self::HdHalfblocks => Self::HdKitty,
            Self::HdKitty => Self::HdSixel,
            Self::HdSixel => Self::HdIterm2,
            Self::HdIterm2 => Self::Diorama,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Diorama => "Diorama",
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
    /// Picker for the diorama: the queried protocol, with iTerm2 moved to Sixel.
    diorama_picker: Picker,
    scene: Scene,
    cache: Option<(Rect, RgbaImage, Protocol)>,
    /// Forced diorama detail from `HAKONIWA_DETAIL`: 1 = native, 2 = HD.
    detail: Option<u32>,
    picker: Picker,
    picker_queried: bool,
    image_state: Option<StatefulProtocol>,
    last_hd_key: Option<u64>,
    bg_layer: RgbaImage,
    sheets: Vec<(String, RgbaImage)>,
    frame_w: u32,
    frame_h: u32,
}

/// A picker with a fixed cell size in pixels, without asking the terminal anything.
///
/// ratatui-image deprecates this in favour of querying the terminal, but half-blocks need
/// exactly 1x2 pixels per cell (each cell shows two stacked pixels), whatever the real
/// font size, and the fallback and the tests need a picker that never touches stdio.
#[allow(deprecated)]
pub fn fixed_picker(width: u16, height: u16) -> Picker {
    Picker::from_fontsize(ratatui_image::FontSize::new(width, height))
}

impl IsometricStudioRenderer {
    /// Asks the terminal which image protocol and font size it has, then starts in the
    /// diorama. The query itself shows nothing; the protocol choice keeps iTerm2 off its
    /// per-image "Allow Terminal-Initiated Display?" prompt (see [`choose_protocol`]).
    pub fn from_config(cfg: &StudioConfig) -> Self {
        let queried = Picker::from_query_stdio().ok();
        let mut diorama_picker = queried.clone().unwrap_or_else(|| fixed_picker(8, 16));
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        diorama_picker.set_protocol_type(choose_protocol(
            diorama_picker.protocol_type(),
            &env("TERM_PROGRAM"),
            &env("LC_TERMINAL"),
            &env("HAKONIWA_GRAPHICS"),
        ));
        let mut renderer = Self::with_picker(cfg, diorama_picker);
        if let Some(q) = queried {
            renderer.picker = q;
            renderer.picker_queried = true;
        }
        renderer
    }

    /// Builds the renderer without asking the terminal anything (used by tests).
    pub fn with_picker(cfg: &StudioConfig, diorama_picker: Picker) -> Self {
        // The native and HD asset modes pick their protocol when `p` selects them.
        let mut picker = fixed_picker(8, 16);
        picker.set_protocol_type(ProtocolType::Halfblocks);
        // Half-blocks always map one cell to 1x2 pixels, whatever the real font size.
        let diorama_picker = if diorama_picker.protocol_type() == ProtocolType::Halfblocks {
            let mut p = fixed_picker(1, 2);
            p.set_protocol_type(ProtocolType::Halfblocks);
            p
        } else {
            diorama_picker
        };
        let theme = if cfg.midnight_mode {
            Theme::Night
        } else {
            Theme::Day
        };
        let detail = std::env::var("HAKONIWA_DETAIL").ok().and_then(|v| {
            match v.trim().to_ascii_lowercase().as_str() {
                "native" | "1" => Some(1),
                "hd" | "2" => Some(2),
                _ => None,
            }
        });

        let load_rgba = |p: &Path| crate::assets::load_rgba(Path::new("."), p);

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
            mode: RenderMode::Diorama,
            diorama_picker,
            scene: Scene::new(theme, None),
            cache: None,
            detail,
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

    /// Like [`Self::cycle_protocol`], without asking the terminal (for tests).
    #[cfg(test)]
    pub fn cycle_protocol_offline(&mut self) {
        self.picker_queried = true;
        self.cycle_protocol();
    }

    pub fn cycle_protocol(&mut self) {
        self.mode = self.mode.next();
        self.image_state = None;
        self.last_hd_key = None;

        if let Some(proto) = match self.mode {
            RenderMode::Diorama | RenderMode::NativePixel => None,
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
        if self.mode == RenderMode::Diorama {
            self.set_theme(if midnight_mode {
                Theme::Night
            } else {
                Theme::Day
            });
            self.render_diorama(f, area, agents, tick);
            return;
        }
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
            order.sort_by(|&a, &b| {
                agents[a]
                    .y
                    .partial_cmp(&agents[b].y)
                    .unwrap_or(Ordering::Equal)
            });

            for idx in order {
                let agent = &agents[idx];
                let px = agent.x.round() as i64;
                let py = agent.y.round() as i64;

                let shadow = RgbaImage::from_pixel(34, 8, Rgba([12, 12, 20, 115]));
                imageops::overlay(
                    &mut canvas,
                    &shadow,
                    px + 15,
                    py + (self.frame_h as i64) - 8,
                );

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

    pub fn set_theme(&mut self, theme: Theme) {
        self.scene.set_theme(theme);
    }

    /// Pixels per terminal cell.
    fn cell_px(&self) -> (u32, u32) {
        let font = self.diorama_picker.font_size();
        (font.width.max(1) as u32, font.height.max(1) as u32)
    }

    /// Terminal rows needed to show the scene at `scale`.
    pub fn rows_for_scale(&self, scale: f32) -> u16 {
        let (_, ch) = self.cell_px();
        (BASE_H as f32 * scale / ch as f32).ceil() as u16
    }

    /// Terminal columns needed to show the scene at `scale`.
    pub fn cols_for_scale(&self, scale: f32) -> u16 {
        let (cw, _) = self.cell_px();
        (BASE_W as f32 * scale / cw as f32).ceil() as u16
    }

    /// The scale the scene is actually drawn at in a `cols` x `rows` area.
    ///
    /// Whole-number scales keep every art pixel the same size, so they win when they are
    /// close to the largest fit; otherwise the scene fills the space with a nearest-neighbour
    /// fractional scale (still sharp, a few pixels slightly wider). Below 1x it shrinks smoothly.
    pub fn display_scale(&self, cols: u16, rows: u16) -> f32 {
        BASE_W as f32 * self.unit_scale(cols, rows, BASE_W, BASE_H) / BASE_W as f32
    }

    /// Like [`Self::display_scale`], but for an image of `w` x `h` (e.g. the HD scene), so
    /// the whole-number preference applies to that image's own pixels.
    fn unit_scale(&self, cols: u16, rows: u16, w: u32, h: u32) -> f32 {
        let (cw, ch) = self.cell_px();
        let k = (cols as f32 * cw as f32 / w as f32).min(rows as f32 * ch as f32 / h as f32);
        if k < 1.0 {
            return k;
        }
        let whole = k.floor();
        if (k - whole) / k < 0.2 {
            whole
        } else {
            k
        }
    }

    /// Detail level for an area: HD on graphics terminals with room for at least 2x,
    /// native pixel art otherwise. `preference` forces a level (1 = native, 2 = HD).
    pub fn detail_for(&self, cols: u16, rows: u16, preference: Option<u32>) -> u32 {
        if let Some(d) = preference {
            return d.clamp(1, MAX_DETAIL);
        }
        if self.diorama_picker.protocol_type() == ProtocolType::Halfblocks {
            return 1;
        }
        let (cw, ch) = self.cell_px();
        let k =
            (cols as f32 * cw as f32 / BASE_W as f32).min(rows as f32 * ch as f32 / BASE_H as f32);
        if k >= 2.0 {
            MAX_DETAIL
        } else {
            1
        }
    }

    fn render_diorama(
        &mut self,
        f: &mut Frame,
        area: Rect,
        agents: &[IsometricAgent],
        tick: usize,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let base = self.compose(area, agents, tick, self.detail);

        let reuse = matches!(&self.cache, Some((a, b, _)) if *a == area && *b == base);
        if !reuse {
            let img = self.fit(&base, area);
            match self.diorama_picker.new_protocol(
                DynamicImage::ImageRgba8(img),
                area.into(),
                Resize::Fit(None),
            ) {
                Ok(proto) => self.cache = Some((area, base, proto)),
                Err(_) => self.cache = None,
            }
        }
        if let Some((_, _, proto)) = &mut self.cache {
            f.render_widget(Image::new(proto), area);
        }
    }

    /// The scene frame for an area, at the detail level chosen for it.
    pub fn compose(
        &mut self,
        area: Rect,
        agents: &[IsometricAgent],
        tick: usize,
        detail: Option<u32>,
    ) -> RgbaImage {
        self.scene
            .set_detail(self.detail_for(area.width, area.height, detail));
        let sprites: Vec<AgentSprite> = agents.iter().map(IsometricAgent::sprite).collect();
        self.scene.compose(&sprites, tick)
    }

    /// Scales the base frame to the area, centred on a backdrop-coloured canvas that fills it.
    ///
    /// Pixel art never goes through a smoothing filter, which blurs it. When it fits, it is
    /// scaled up by nearest neighbour. When it does not, a crisp 1:1 view is cropped around
    /// the floor if at least half the room still shows; otherwise it is shrunk, again by
    /// nearest neighbour, so pixels stay hard-edged.
    pub fn fit(&self, base: &RgbaImage, area: Rect) -> RgbaImage {
        let (cw, ch) = self.cell_px();
        let (tw, th) = (area.width as u32 * cw, area.height as u32 * ch);
        let k = self.unit_scale(area.width, area.height, base.width(), base.height());
        let scaled = if k < CROP_BELOW && crop_shows_enough(base, tw, th) {
            let (w, h) = (base.width().min(tw), base.height().min(th));
            let x = (base.width() - w) / 2;
            // Centre a little above the middle, so the agents at the back keep their heads.
            let cy = (base.height() as f32 * 0.47) as u32;
            let y = cy.saturating_sub(h / 2).min(base.height() - h);
            imageops::crop_imm(base, x, y, w, h).to_image()
        } else {
            let (w, h) = (
                ((base.width() as f32 * k) as u32).clamp(1, tw.max(1)),
                ((base.height() as f32 * k) as u32).clamp(1, th.max(1)),
            );
            imageops::resize(base, w, h, imageops::FilterType::Nearest)
        };
        let mut canvas = RgbaImage::from_pixel(tw, th, self.scene.theme().backdrop());
        let x = (tw.saturating_sub(scaled.width())) / 2;
        let y = (th.saturating_sub(scaled.height())) / 2;
        imageops::overlay(&mut canvas, &scaled, x as i64, y as i64);
        canvas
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
                    if col % 2 == 0 {
                        0
                    } else {
                        3
                    }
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
                imageops::overlay(
                    &mut sheet,
                    &foot,
                    (ox + 19) as i64 + stride,
                    (oy + 72) as i64,
                );
                imageops::overlay(
                    &mut sheet,
                    &foot,
                    (ox + 35) as i64 - stride,
                    (oy + 72) as i64,
                );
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
        let mut picker = fixed_picker(8, 16);
        picker.set_protocol_type(ProtocolType::Halfblocks);
        let mut diorama_picker = fixed_picker(1, 2);
        diorama_picker.set_protocol_type(ProtocolType::Halfblocks);
        IsometricStudioRenderer {
            mode,
            diorama_picker,
            scene: Scene::new(Theme::Day, None),
            cache: None,
            detail: None,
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
            IsometricAgent::new("sora", "Sora", "/to-spec", Station::Whiteboard, 0),
            IsometricAgent::new("mina", "Mina", "/tdd", Station::DevDesk, 1),
            IsometricAgent::new("ren", "Ren", "/qa", Station::ServerRack, 2),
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
    fn native_pixel_lights_the_inspected_agents_badge_and_ring() {
        let mut renderer = test_renderer(RenderMode::NativePixel);
        let mut agents = vec![IsometricAgent::new(
            "sora",
            "Sora",
            "/to-spec",
            Station::Lounge,
            0,
        )];
        let draw = |r: &mut IsometricStudioRenderer, agents: &[IsometricAgent]| {
            let mut t = Terminal::new(TestBackend::new(140, 44)).unwrap();
            t.draw(|f| r.render(f, Rect::new(0, 0, 140, 44), agents, 7, false, true))
                .unwrap();
            t.backend().buffer().clone()
        };
        let plain = draw(&mut renderer, &agents);
        agents[0].focused = true;
        let lit = draw(&mut renderer, &agents);
        let light = ratatui::style::Color::Rgb(255, 231, 168);
        let badge_lit = (0..44)
            .any(|y| (0..140).any(|x| lit[(x, y)].symbol() == "S" && lit[(x, y)].bg == light));
        assert!(badge_lit, "the badge takes the light");
        let changed = (0..44)
            .flat_map(|y| (0..140).map(move |x| (x, y)))
            .filter(|&p| plain[p] != lit[p])
            .count();
        assert!(
            changed > 6,
            "more than the badge changes: the ring ({changed} cells)"
        );
    }

    #[test]
    fn hd_halfblocks_renders_visible_cells() {
        let mut renderer = test_renderer(RenderMode::HdHalfblocks);
        let agents = vec![IsometricAgent::new(
            "sora",
            "Sora",
            "/to-spec",
            Station::Whiteboard,
            0,
        )];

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
        assert!(
            non_blank > 100,
            "expected rendered halfblock cells, got {non_blank}"
        );
    }

    #[test]
    fn render_mode_cycle_forms_closed_loop() {
        let mut m = RenderMode::Diorama;
        for _ in 0..6 {
            m = m.next();
        }
        assert_eq!(m, RenderMode::Diorama);
    }

    #[test]
    fn iterm2_avoids_the_inline_file_prompt() {
        let p = choose_protocol(ProtocolType::Iterm2, "iTerm.app", "iTerm2", "");
        assert_eq!(p, ProtocolType::Sixel);
        let p = choose_protocol(ProtocolType::Iterm2, "tmux", "iTerm2", "");
        assert_eq!(p, ProtocolType::Sixel);
    }

    #[test]
    fn other_terminals_keep_detection_and_env_overrides() {
        let p = choose_protocol(ProtocolType::Iterm2, "WezTerm", "", "");
        assert_eq!(p, ProtocolType::Iterm2);
        let p = choose_protocol(ProtocolType::Kitty, "", "", "");
        assert_eq!(p, ProtocolType::Kitty);
        let p = choose_protocol(ProtocolType::Iterm2, "iTerm.app", "", "Kitty");
        assert_eq!(p, ProtocolType::Kitty);
        let p = choose_protocol(ProtocolType::Sixel, "", "", "halfblocks");
        assert_eq!(p, ProtocolType::Halfblocks);
    }

    #[test]
    fn diorama_draws_with_halfblocks_and_sixel() {
        let cfg = StudioConfig::default();
        let agents: Vec<IsometricAgent> = cfg
            .agents
            .iter()
            .enumerate()
            .map(|(i, a)| IsometricAgent::from_config(a, i))
            .collect();
        for proto in [ProtocolType::Halfblocks, ProtocolType::Sixel] {
            let mut picker = fixed_picker(8, 16);
            picker.set_protocol_type(proto);
            let mut r = IsometricStudioRenderer::with_picker(&cfg, picker);
            let mut term = Terminal::new(TestBackend::new(110, 40)).unwrap();
            term.draw(|f| r.render(f, f.area(), &agents, 3, false, false))
                .unwrap();
        }
    }

    #[test]
    fn agents_walk_around_furniture_to_their_station() {
        let cfg = StudioConfig::default();
        let mut agent = IsometricAgent::from_config(&cfg.agents[1], 1);
        agent.walk_to_station(Station::Lounge, 1);
        for _ in 0..2000 {
            agent.tick_walk(WALK_SPEED);
        }
        let (dest, _) = scene::station_spot(Station::Lounge, 1);
        assert!(agent.waypoints.is_empty());
        assert!((agent.pos.0 - dest.0).abs() < 1e-3 && (agent.pos.1 - dest.1).abs() < 1e-3);
        assert_eq!((agent.x, agent.y), tile_to_px(agent.pos));
        assert_eq!(agent.anim, AnimState::Idle);
    }
}
