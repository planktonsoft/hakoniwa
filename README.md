# Hakoniwa

Isometric pixel-art virtual office TUI rendered inside your terminal using `ratatui` and `ratatui-image` (Kitty / Ghostty / WezTerm / iTerm2 / Sixel, with automatic half-block fallback).

| Day | Night (`t`) |
|---|---|
| ![Office by day](docs/images/office-day.png) | ![Office at night](docs/images/office-night.png) |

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
- `t`: Toggle accent theme · `q`: Quit

## Responsive layout

The office is a 96x64 pixel-art diorama drawn procedurally and scaled to fit:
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

writes the scene (both themes, 6x) and the whole TUI at several terminal sizes to
`target/snapshots/` (PNG and HTML), handy when changing art or layout.

## Custom Art Assets (Optional)

Drop `assets/office_bg.png` to replace the procedural room and furniture. It is resized to the
native `96x64` canvas, so author it at that size (or an exact multiple) for crisp pixels.
Characters are drawn procedurally; each agent ID gets a stable outfit.
