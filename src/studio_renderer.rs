use std::{collections::VecDeque, path::Path};

use image::{imageops, DynamicImage, RgbaImage};
use ratatui::{layout::Rect, Frame};
use ratatui_image::{
    picker::{Picker, ProtocolType},
    protocol::Protocol,
    Image, Resize,
};

use crate::scene::{self, AgentSprite, Pose, Scene, Theme, BASE_H, BASE_W, MAX_DETAIL};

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
    pub station: String,
    /// Position in room tile coordinates (see [`scene`]), independent of output resolution.
    pub pos: (f32, f32),
    pub waypoints: VecDeque<(f32, f32)>,
    pub facing: Facing,
    /// Facing to adopt once the agent arrives at its station.
    pub arrive_facing: Facing,
    pub anim: AnimState,
    pub is_alert: bool,
}

/// Walking speed in tiles per tick.
pub const WALK_SPEED: f32 = 0.055;

impl IsometricAgent {
    pub fn new(id: &str, name: &str, role: &str, station: &str, idx: usize) -> Self {
        let (pos, facing) = scene::station_spot(station, idx);
        Self {
            id: id.to_string(),
            name: name.to_string(),
            role: role.to_string(),
            station: station.to_string(),
            pos,
            waypoints: VecDeque::new(),
            facing,
            arrive_facing: facing,
            anim: AnimState::Work,
            is_alert: false,
        }
    }

    /// Plans a route around the furniture to the station's slot.
    pub fn walk_to_station(&mut self, station: &str, idx: usize) {
        self.station = station.to_string();
        let (dest, facing) = scene::station_spot(station, idx);
        self.arrive_facing = facing;
        self.waypoints = scene::find_path(self.pos, dest).into();
    }

    pub fn tick_walk(&mut self, speed: f32) {
        let Some(&(ti, tj)) = self.waypoints.front() else {
            self.anim = if self.is_alert || self.station == "Lounge" {
                AnimState::Idle
            } else {
                AnimState::Work
            };
            return;
        };

        let (di, dj) = (ti - self.pos.0, tj - self.pos.1);
        let dist = (di * di + dj * dj).sqrt();

        if dist <= speed {
            self.pos = (ti, tj);
            self.waypoints.pop_front();
            if self.waypoints.is_empty() {
                self.facing = self.arrive_facing;
            }
            return;
        }

        self.anim = AnimState::Walk;
        self.pos.0 += di / dist * speed;
        self.pos.1 += dj / dist * speed;

        // Screen-space direction: x grows with (i - j), y grows with (i + j).
        let (sx, sy) = (di - dj, di + dj);
        self.facing = match (sx >= 0.0, sy >= 0.0) {
            (true, true) => Facing::DownRight,
            (false, true) => Facing::DownLeft,
            (true, false) => Facing::UpRight,
            (false, false) => Facing::UpLeft,
        };
    }

    fn sprite(&self) -> AgentSprite<'_> {
        let pose = match self.anim {
            AnimState::Walk => Pose::Walk,
            AnimState::Idle if self.station == "Lounge" => Pose::Sit,
            AnimState::Idle => Pose::Idle,
            AnimState::Work => Pose::Work,
        };
        let front = matches!(self.facing, Facing::DownRight | Facing::DownLeft);
        let flip = matches!(self.facing, Facing::DownLeft | Facing::UpLeft);
        AgentSprite {
            id: &self.id,
            pos: self.pos,
            pose,
            front,
            flip,
            alert: self.is_alert,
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

/// Renders the office diorama into a terminal area at the largest crisp integer scale.
pub struct IsometricStudioRenderer {
    picker: Picker,
    scene: Scene,
    cache: Option<(Rect, RgbaImage, Protocol)>,
}

impl IsometricStudioRenderer {
    pub fn new() -> Self {
        let mut picker =
            Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        picker.set_protocol_type(choose_protocol(
            picker.protocol_type(),
            &env("TERM_PROGRAM"),
            &env("LC_TERMINAL"),
            &env("HAKONIWA_GRAPHICS"),
        ));
        Self::with_picker(picker)
    }

    pub fn with_picker(picker: Picker) -> Self {
        // Half-blocks always map one cell to 1x2 pixels, whatever the real font size.
        let picker = if picker.protocol_type() == ProtocolType::Halfblocks {
            let mut p = Picker::from_fontsize((1, 2));
            p.set_protocol_type(ProtocolType::Halfblocks);
            p
        } else {
            picker
        };
        let custom_bg = Path::new("assets/office_bg.png")
            .is_file()
            .then(|| {
                image::open("assets/office_bg.png")
                    .ok()
                    .map(|i| i.to_rgba8())
            })
            .flatten();
        Self {
            picker,
            scene: Scene::new(Theme::Day, custom_bg),
            cache: None,
        }
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.scene.set_theme(theme);
    }

    /// Pixels per terminal cell.
    fn cell_px(&self) -> (u32, u32) {
        let (w, h) = self.picker.font_size();
        (w.max(1) as u32, h.max(1) as u32)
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
        if self.picker.protocol_type() == ProtocolType::Halfblocks {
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

    pub fn render(
        &mut self,
        f: &mut Frame,
        area: Rect,
        agents: &[IsometricAgent],
        tick: usize,
        detail: Option<u32>,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let base = self.compose(area, agents, tick, detail);

        let reuse = matches!(&self.cache, Some((a, b, _)) if *a == area && *b == base);
        if !reuse {
            let img = self.fit(&base, area);
            match self
                .picker
                .new_protocol(DynamicImage::ImageRgba8(img), area, Resize::Fit(None))
            {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn sixel_frames_encode() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut picker = Picker::from_fontsize((8, 16));
        picker.set_protocol_type(ProtocolType::Sixel);
        let mut r = IsometricStudioRenderer::with_picker(picker);
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        term.draw(|f| r.render(f, f.area(), &[], 0, None)).unwrap();
    }
}
