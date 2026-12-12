# Hakoniwa

Isometric pixel-art virtual office TUI rendered inside your terminal using `ratatui` and `ratatui-image` (Kitty / Ghostty / WezTerm / iTerm2 / Sixel, with automatic half-block fallback).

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

## Custom Art Assets (Optional)

Drop high-res PNGs into `assets/` to replace the built-in procedural fallback:
- `assets/office_bg.png` — `960×540` isometric office room
- `assets/chars/{sora,mina,ren}.png` — `256×384` sprite sheets (`4×4` grid of `64×96` frames: Idle, Walk Front, Walk Back, Work)
