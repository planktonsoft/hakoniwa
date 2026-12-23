use std::{cmp::Ordering, collections::VecDeque, path::Path};

use image::{DynamicImage, Rgba, RgbaImage, imageops};
use ratatui::{Frame, layout::Rect};
use ratatui_image::{
    Image, Resize, StatefulImage,
    picker::{Picker, ProtocolType},
    protocol::{Protocol, StatefulProtocol},
};

use crate::config::{AgentConfig, AgentStyle, Harness, HexColor, Station, StudioConfig, WorkProp};
use crate::scene::{self, AgentLook, AgentSprite, BASE_H, BASE_W, MAX_DETAIL, Pose, Scene, Theme};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Facing {
    DownRight,
    DownLeft,
    UpRight,
    UpLeft,
}

impl Facing {
    /// The way to face when walking `(di, dj)` tiles.
    fn toward((di, dj): (f32, f32)) -> Self {
        // Screen-space direction: x grows with (i - j), y grows with (i + j).
        match (di - dj >= 0.0, di + dj >= 0.0) {
            (true, true) => Self::DownRight,
            (false, true) => Self::DownLeft,
            (true, false) => Self::UpRight,
            (false, false) => Self::UpLeft,
        }
    }

    /// Towards the viewer, showing the face.
    fn front(self) -> bool {
        matches!(self, Self::DownRight | Self::DownLeft)
    }

    /// Sprites are drawn facing right.
    fn flipped(self) -> bool {
        matches!(self, Self::DownLeft | Self::UpLeft)
    }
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
        let Some(&target) = self.waypoints.front() else {
            self.anim = self.standing_anim();
            return;
        };
        let (di, dj) = (target.0 - self.pos.0, target.1 - self.pos.1);
        let dist = (di * di + dj * dj).sqrt();
        if dist <= speed {
            self.reach(target);
            return;
        }
        self.anim = AnimState::Walk;
        self.set_pos((
            self.pos.0 + di / dist * speed,
            self.pos.1 + dj / dist * speed,
        ));
        self.facing = Facing::toward((di, dj));
    }

    /// What the agent does when it isn't walking.
    fn standing_anim(&self) -> AnimState {
        if self.active && !self.is_alert && self.station != Station::Lounge {
            AnimState::Work
        } else {
            AnimState::Idle
        }
    }

    /// Steps onto the next waypoint, `at`. The last one is the station.
    fn reach(&mut self, at: (f32, f32)) {
        self.set_pos(at);
        self.waypoints.pop_front();
        if self.waypoints.is_empty() {
            self.facing = self.arrive_facing;
        }
    }

    fn sprite(&self) -> AgentSprite {
        let pose = match self.anim {
            AnimState::Walk => Pose::Walk,
            AnimState::Idle if self.station == Station::Lounge => Pose::Sit,
            AnimState::Idle => Pose::Idle,
            AnimState::Work => Pose::Work,
        };
        AgentSprite {
            look: AgentLook::from_colors(
                &self.id,
                self.hair.0,
                self.outfit.0,
                self.style == AgentStyle::Ponytail,
            ),
            pos: self.pos,
            pose,
            front: self.facing.front(),
            flip: self.facing.flipped(),
            alert: self.is_alert,
            focused: self.focused,
        }
    }
}

/// What `HAKONIWA_GRAPHICS` can say, in lower case.
const PROTOCOL_NAMES: [(&str, ProtocolType); 7] = [
    ("kitty", ProtocolType::Kitty),
    ("sixel", ProtocolType::Sixel),
    ("iterm2", ProtocolType::Iterm2),
    ("iterm", ProtocolType::Iterm2),
    ("halfblocks", ProtocolType::Halfblocks),
    ("halfblock", ProtocolType::Halfblocks),
    ("blocks", ProtocolType::Halfblocks),
];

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
    let wanted = override_.trim().to_ascii_lowercase();
    if let Some((_, protocol)) = PROTOCOL_NAMES.iter().find(|(name, _)| *name == wanted) {
        return *protocol;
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

/// Every mode, in the order `p` goes through them (also that of [`RenderMode`]), with its
/// label and the protocol the HD ones need.
const RENDER_MODES: [(RenderMode, &str, Option<ProtocolType>); 6] = [
    (RenderMode::Diorama, "Diorama", None),
    (RenderMode::NativePixel, "Native Pixel", None),
    (
        RenderMode::HdHalfblocks,
        "HD Halfblocks",
        Some(ProtocolType::Halfblocks),
    ),
    (RenderMode::HdKitty, "HD Kitty", Some(ProtocolType::Kitty)),
    (RenderMode::HdSixel, "HD Sixel", Some(ProtocolType::Sixel)),
    (
        RenderMode::HdIterm2,
        "HD iTerm2",
        Some(ProtocolType::Iterm2),
    ),
];

impl RenderMode {
    pub fn next(self) -> Self {
        RENDER_MODES[(self as usize + 1) % RENDER_MODES.len()].0
    }

    pub fn label(self) -> &'static str {
        RENDER_MODES[self as usize].1
    }

    fn protocol(self) -> Option<ProtocolType> {
        RENDER_MODES[self as usize].2
    }
}

/// The size of one frame of a sprite sheet, in pixels.
const FRAME_W: u32 = 64;
const FRAME_H: u32 = 96;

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
    /// The latest HD picture, with the [`hd_key`] it was drawn for.
    hd_image: Option<(u64, StatefulProtocol)>,
    bg_layer: RgbaImage,
    sheets: Vec<(String, RgbaImage)>,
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

        let bg_layer = load_rgba(&cfg.office_bg).unwrap_or_else(procedural_office_bg);

        let mut sheets = Vec::with_capacity(cfg.agents.len());
        for agent in &cfg.agents {
            let fallback_path = Path::new("assets/chars").join(format!("{}.png", agent.id));
            let sprite_path = agent.sprite.as_deref().unwrap_or(&fallback_path);
            let [r, g, b] = agent.outfit.0;
            let sheet = load_rgba(sprite_path)
                .unwrap_or_else(|| procedural_sprite_sheet(Rgba([r, g, b, 255])));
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
            hd_image: None,
            bg_layer,
            sheets,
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
        self.hd_image = None;
        if let Some(protocol) = self.mode.protocol() {
            self.use_protocol(protocol);
        }
    }

    /// Draws the HD modes with `protocol`. The first that isn't half-blocks asks the
    /// terminal for its font size.
    fn use_protocol(&mut self, protocol: ProtocolType) {
        if !self.picker_queried && protocol != ProtocolType::Halfblocks {
            if let Ok(queried) = Picker::from_query_stdio() {
                self.picker = queried;
            }
            self.picker_queried = true;
        }
        self.picker.set_protocol_type(protocol);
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
        match self.mode {
            RenderMode::Diorama => {
                self.set_theme(if midnight_mode {
                    Theme::Night
                } else {
                    Theme::Day
                });
                self.render_diorama(f, area, agents, tick);
            }
            RenderMode::NativePixel => crate::micro_studio::render_micro_studio(
                f.buffer_mut(),
                area,
                agents,
                tick,
                midnight_mode,
                has_approval,
            ),
            _ => self.render_hd(f, area, agents, tick),
        }
    }

    fn render_hd(&mut self, f: &mut Frame, area: Rect, agents: &[IsometricAgent], tick: usize) {
        let key = hd_key(agents, tick);
        let (_, image) = match self.hd_image.take().filter(|(drawn, _)| *drawn == key) {
            Some(current) => self.hd_image.insert(current),
            None => {
                let canvas = DynamicImage::ImageRgba8(self.compose_hd(agents, tick));
                let image = self.picker.new_resize_protocol(canvas);
                self.hd_image.insert((key, image))
            }
        };
        f.render_stateful_widget(StatefulImage::default(), area, image);
    }

    /// The office background with the agents on it, those at the back first.
    fn compose_hd(&self, agents: &[IsometricAgent], tick: usize) -> RgbaImage {
        let mut canvas = self.bg_layer.clone();
        let mut order: Vec<&IsometricAgent> = agents.iter().collect();
        order.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(Ordering::Equal));
        for agent in order {
            self.draw_hd_agent(&mut canvas, agent, tick);
        }
        canvas
    }

    fn draw_hd_agent(&self, canvas: &mut RgbaImage, agent: &IsometricAgent, tick: usize) {
        let (x, y) = hd_pos(agent);
        let shadow = Rgba([12, 12, 20, 115]);
        fill(canvas, (x + 15, y + FRAME_H as i64 - 8), (34, 8), shadow);
        if let Some((_, sheet)) = self.sheets.iter().find(|(id, _)| id == &agent.id) {
            imageops::overlay(canvas, &extract_frame(sheet, agent, tick), x, y);
        }
        if agent.is_alert && beacon_lit(tick) {
            let beacon = Rgba([255, 92, 112, 240]);
            fill(canvas, (x + 26, y - 14), (12, 12), beacon);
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
        if (k - whole) / k < 0.2 { whole } else { k }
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
        if k >= 2.0 { MAX_DETAIL } else { 1 }
    }

    fn render_diorama(
        &mut self,
        f: &mut Frame,
        area: Rect,
        agents: &[IsometricAgent],
        tick: usize,
    ) {
        if area.is_empty() {
            return;
        }
        let base = self.compose(area, agents, tick, self.detail);
        let drawn = self.cache.as_ref();
        if drawn.is_none_or(|(a, b, _)| *a != area || *b != base) {
            self.cache = self.encode(base, area);
        }
        if let Some((_, _, image)) = &self.cache {
            f.render_widget(Image::new(image), area);
        }
    }

    /// The picture for `area`. `None` when the terminal's protocol can't show it: the office
    /// stays empty, and the next frame tries again.
    fn encode(&self, base: RgbaImage, area: Rect) -> Option<(Rect, RgbaImage, Protocol)> {
        let image = DynamicImage::ImageRgba8(self.fit(&base, area));
        let image = self
            .diorama_picker
            .new_protocol(image, area.into(), Resize::Fit(None));
        Some((area, base, image.ok()?))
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
}

/// Changes when the HD picture does (an animation frame, an alert's blink, an agent's
/// position), so it is only drawn and encoded again then.
fn hd_key(agents: &[IsometricAgent], tick: usize) -> u64 {
    let start = (tick / 3) as u64 ^ ((beacon_lit(tick) as u64) << 62);
    agents.iter().fold(start, |key, agent| {
        let (x, y) = hd_pos(agent);
        key.wrapping_mul(1099511628211)
            ^ (x as u64).wrapping_shl(16)
            ^ (y as u64)
            ^ ((agent.is_alert as u64) << 48)
    })
}

/// Where an agent's frame goes on the office background.
fn hd_pos(agent: &IsometricAgent) -> (i64, i64) {
    (agent.x.round() as i64, agent.y.round() as i64)
}

/// The light over an agent that waits blinks.
fn beacon_lit(tick: usize) -> bool {
    tick % 10 < 5
}

fn extract_frame(sheet: &RgbaImage, agent: &IsometricAgent, tick: usize) -> RgbaImage {
    let col = ((tick / 3) % 4) as u32;
    let x = (col * FRAME_W).min(sheet.width().saturating_sub(FRAME_W));
    let y = (sheet_row(agent) * FRAME_H).min(sheet.height().saturating_sub(FRAME_H));
    let frame = imageops::crop_imm(sheet, x, y, FRAME_W, FRAME_H).to_image();
    if agent.facing.flipped() {
        imageops::flip_horizontal(&frame)
    } else {
        frame
    }
}

/// The row of a sprite sheet that shows what the agent does.
fn sheet_row(agent: &IsometricAgent) -> u32 {
    match agent.anim {
        AnimState::Idle => 0,
        AnimState::Walk if agent.facing.front() => 1,
        AnimState::Walk => 2,
        AnimState::Work => 3,
    }
}

/// Draws a `w`x`h` rectangle of one colour, the part of it that is on `canvas`.
fn fill(canvas: &mut RgbaImage, (x, y): (i64, i64), (w, h): (u32, u32), color: Rgba<u8>) {
    imageops::overlay(canvas, &RgbaImage::from_pixel(w, h, color), x, y);
}

/// Where the fallback background marks each station (Whiteboard, DevDesk, ServerRack,
/// ApprovalGate, Lounge).
const STATION_MARKS: [((i64, i64), Rgba<u8>); 5] = [
    ((255, 289), Rgba([100, 180, 255, 255])),
    ((375, 319), Rgba([180, 120, 255, 255])),
    ((555, 259), Rgba([95, 220, 150, 255])),
    ((505, 409), Rgba([255, 110, 120, 255])),
    ((215, 404), Rgba([245, 190, 105, 255])),
];

/// The 960x540 isometric floor and stations drawn when assets/office_bg.png is absent.
fn procedural_office_bg() -> RgbaImage {
    let wall = Rgba([20, 24, 36, 255]);
    let mut img = RgbaImage::from_fn(960, 540, |x, y| floor_color(x, y).unwrap_or(wall));
    for (at, color) in STATION_MARKS {
        fill(&mut img, at, (56, 28), color);
    }
    img
}

/// The checkered floor, a diamond around (480, 290) with its top cut off. `None` outside it.
fn floor_color(x: u32, y: u32) -> Option<Rgba<u8>> {
    const TILES: [Rgba<u8>; 2] = [Rgba([46, 52, 72, 255]), Rgba([40, 46, 65, 255])];
    let dx = (x as f32 - 480.0) / 360.0;
    let dy = (y as f32 - 290.0) / 180.0;
    let tile = (x / 32 + y / 16) % 2;
    (y >= 120 && dx.abs() + dy.abs() <= 1.0).then_some(TILES[tile as usize])
}

/// How the fallback character moves in the four frames of a row: how far its body rises, and
/// how far its feet are apart.
type Motion = [(i64, i64); 4];

const STANDING: Motion = [(0, 0), (0, 0), (1, 0), (0, 0)];
const WALKING: Motion = [(0, -3), (3, 0), (0, 3), (3, 6)];

/// The rows of a sprite sheet (see [`sheet_row`]).
const SHEET_MOTIONS: [Motion; 4] = [STANDING, WALKING, WALKING, STANDING];

/// The 4x4 chibi sprite sheet drawn when assets/chars/<id>.png is absent.
fn procedural_sprite_sheet(accent: Rgba<u8>) -> RgbaImage {
    let mut sheet = RgbaImage::new(4 * FRAME_W, 4 * FRAME_H);
    for (row, motion) in (0..).zip(SHEET_MOTIONS) {
        for (col, (rise, stride)) in (0..).zip(motion) {
            let (x, y) = (col * FRAME_W as i64, row * FRAME_H as i64);
            let skin = Rgba([250, 224, 204, 255]);
            let shoe = Rgba([34, 38, 52, 255]);
            // Head, hair, torso, feet.
            fill(&mut sheet, (x + 18, y + 18 - rise), (28, 26), skin);
            fill(&mut sheet, (x + 17, y + 14 - rise), (30, 12), accent);
            fill(&mut sheet, (x + 19, y + 44 - rise), (26, 28), accent);
            fill(&mut sheet, (x + 19 + stride, y + 72), (10, 12), shoe);
            fill(&mut sheet, (x + 35 - stride, y + 72), (10, 12), shoe);
        }
    }
    sheet
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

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
            hd_image: None,
            bg_layer: procedural_office_bg(),
            sheets: vec![
                (
                    "sora".to_string(),
                    procedural_sprite_sheet(Rgba([112, 198, 255, 255])),
                ),
                (
                    "mina".to_string(),
                    procedural_sprite_sheet(Rgba([255, 134, 180, 255])),
                ),
                (
                    "ren".to_string(),
                    procedural_sprite_sheet(Rgba([138, 232, 168, 255])),
                ),
            ],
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
    fn the_mode_table_is_in_the_order_of_the_modes() {
        for (i, (mode, _, _)) in RENDER_MODES.into_iter().enumerate() {
            assert_eq!(mode as usize, i);
        }
    }

    #[test]
    fn the_hd_picture_is_drawn_again_only_when_it_changes() {
        let mut agent = IsometricAgent::new("sora", "Sora", "", Station::DevDesk, 0);
        let key = |agent: &IsometricAgent, tick| hd_key(std::slice::from_ref(agent), tick);
        let first = key(&agent, 0);
        assert_eq!(key(&agent, 2), first, "the same animation frame");
        assert_ne!(key(&agent, 3), first, "the next one");
        agent.x += 1.0;
        let moved = key(&agent, 0);
        assert_ne!(moved, first);
        agent.is_alert = true;
        assert_ne!(key(&agent, 0), moved);
    }

    #[test]
    fn an_hd_frame_shows_what_the_agent_does_and_faces_its_way() {
        // Each frame has its own colour, and a mark at its left edge.
        let sheet = RgbaImage::from_fn(4 * FRAME_W, 4 * FRAME_H, |x, y| {
            let mark = if x % FRAME_W == 0 { 255 } else { 0 };
            Rgba([(x / FRAME_W) as u8, (y / FRAME_H) as u8, mark, 255])
        });
        let mut agent = IsometricAgent::new("sora", "Sora", "", Station::DevDesk, 0);
        for (anim, facing, row, flipped) in [
            (AnimState::Idle, Facing::UpLeft, 0, true),
            (AnimState::Walk, Facing::DownRight, 1, false),
            (AnimState::Walk, Facing::DownLeft, 1, true),
            (AnimState::Walk, Facing::UpRight, 2, false),
            (AnimState::Walk, Facing::UpLeft, 2, true),
            (AnimState::Work, Facing::DownRight, 3, false),
        ] {
            (agent.anim, agent.facing) = (anim, facing);
            let frame = extract_frame(&sheet, &agent, 7);
            let edge = if flipped { FRAME_W - 1 } else { 0 };
            assert_eq!(
                frame.get_pixel(edge, 0),
                &Rgba([2, row, 255, 255]),
                "{anim:?} {facing:?}"
            );
        }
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
