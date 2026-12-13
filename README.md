# Hakoniwa

Isometric pixel-art virtual office TUI rendered inside your terminal using `ratatui` and `ratatui-image` (Kitty / Ghostty / WezTerm / iTerm2 / Sixel, with automatic half-block fallback).

In graphics terminals (Kitty, Ghostty, WezTerm, iTerm2, Sixel) the office is drawn in **HD**:

| Day | Night (`t`) |
|---|---|
| ![HD office by day](docs/images/office-hd-day.png) | ![HD office at night](docs/images/office-hd-night.png) |

Other terminals get the **native** pixel-art version through half-blocks:

| Day | Night |
|---|---|
| ![Native office by day](docs/images/office-day.png) | ![Native office at night](docs/images/office-night.png) |

![Hakoniwa in a 130x40 terminal](docs/images/tui-130x40.png)

## Run

```bash
cargo run
```

## Controls

- `1` / `2` / `3`: Walk Sora, Mina, or Ren to a new station
- `g`: Walk Mina to the Sign-Off Gate
- `c`: Send all agents to the Coffee Lounge
- `Y` / `N`: Approve or reject the pending action
- `/to-spec`, `/tdd`, `/qa`, `/gate`, `/coffee`, `/quit`: Slash commands
- `t`: Day / night theme · `p`: Pixel detail (auto → native → HD) · `z`: Zoom the office to the whole window · `q`: Quit

## Pixel detail

The office is described on a 96x64 grid and drawn at one of two detail levels:

- **Native** (96x64): classic chunky pixel art, used for half-block terminals.
- **HD** (192x128): the same room with one-pixel outlines, wood grain, a wall clock, keyboard
  keys, more server lights, and hand-drawn 20x28 characters (faces, blinking, long or short
  hair). Used automatically in graphics terminals when the panel has room for it.

Press `p` to cycle auto → native → HD, or start with `HAKONIWA_DETAIL=native` / `HAKONIWA_DETAIL=hd`.

**Image protocol.** Hakoniwa picks the terminal's graphics protocol itself. In iTerm2 it draws
with Sixel, because iTerm2 asks "Allow Terminal-Initiated Display?" for every iTerm2-protocol
(OSC 1337) image, which would be every frame. To force one, set
`HAKONIWA_GRAPHICS=sixel|kitty|iterm2|halfblocks`.

**Small windows.** The art is never smoothed, which would blur it. When the office has less
room than one pixel per art pixel, Hakoniwa shows a sharp, cropped view of the floor if at
least half the room fits, and otherwise shrinks it with hard-edged pixels. Press `z` to give
the office the whole window. Half-block mode needs about 98×34 cells for the full room at 1x;
graphics mode (Sixel, Kitty, iTerm2) draws real pixels and needs far fewer cells.

## Responsive layout

The scene is scaled to fit:
whole-number scales when they are close to the best fit (every art pixel the same size),
otherwise a sharp fractional scale that fills the panel. The layout adapts to the terminal:

| Mode | When | Layout |
|---|---|---|
| Wide / Standard | the office fits at 1x beside a 28-44 column sidebar | office + Team / Pipeline / Activity sidebar |
| Stacked | narrower or portrait terminals | office on top, pipeline chips, Team and Activity below |
| Mini | very small terminals | text only: team, pipeline, activity |

In half-block mode (no graphics protocol) one cell is 1x2 pixels, so the side-by-side
layout needs roughly 126x39 cells; graphics terminals fit it almost anywhere.

## Art snapshots

```bash
cargo test snapshots -- --ignored
```

writes the scene (both themes, native and HD), the exact image a graphics terminal receives,
and the whole TUI at several terminal sizes in half-block mode to
`target/snapshots/` (PNG and HTML), handy when changing art or layout.

## Custom Art Assets (Optional)

Drop `assets/office_bg.png` to replace the procedural room and furniture. It is resized to the
canvas (`96x64` native, `192x128` HD), so author it at `192x128` for crisp pixels in both.
Characters are drawn procedurally; each agent ID gets a stable outfit.
