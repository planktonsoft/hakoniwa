# Hakoniwa

Isometric pixel-art virtual office TUI for AI coding agents, rendered natively inside your terminal (zero image-protocol popups by default, with optional HD Kitty / Sixel / iTerm2 toggle via `[p]`).

## Run

```bash
cargo run
# or specify a custom config / replay existing events:
cargo run -- --config hakoniwa.toml --replay
```

## Configure Agents (`hakoniwa.toml`)

Edit [`hakoniwa.toml`](hakoniwa.toml) to customize studio settings, pipeline stages, and any number of agents — no recompilation needed:

```toml
[studio]
title = "HAKONIWA"
midnight_mode = false
events_file = ".hakoniwa/events.jsonl"
decisions_file = ".hakoniwa/decisions.jsonl"

[[agents]]
id = "sora"
name = "Sora"
role = "/to-spec"
station = "Whiteboard"       # Whiteboard | DevDesk | ServerRack | ApprovalGate | Lounge
command = "/to-spec"
hotkey = "1"
hotkey_station = "DevDesk"
outfit = "#70C6FF"
hair = "#2A2E3E"
open_cardigan = true
style = "glasses"            # plain | glasses | ponytail | cap
prop = "notebook"            # none | notebook | headphones | tablet | mug
sprite = "assets/chars/sora.png"
```

## Drive Agents Live (`hakoniwa emit` / JSONL Bridge)

Any script, CLI wrapper, or coding-agent hook (Claude Code, Codex, Gemini, Git hooks) can control characters in real time while the TUI is running:

```bash
# Move an agent and log what they're doing
cargo run -- emit --agent mina --station DevDesk --log "Running cargo test"

# Update pipeline stage status (done | active | pending)
cargo run -- emit --stage "/tdd" --status active

# Request human sign-off (walks agent to the Torii Approval Gate & lights lantern)
cargo run -- emit --agent mina --approval "Apply patch to src/auth.rs (+12/-3)" --branch "feat/auth"
```

Or append one JSON line directly to `.hakoniwa/events.jsonl`:

```bash
echo '{"v":1,"agent":"ren","station":"ServerRack","log":"CI green on main"}' >> .hakoniwa/events.jsonl
```

When you press `Y` or `N` on a pending approval in the TUI, Hakoniwa appends the decision to `.hakoniwa/decisions.jsonl`:

```json
{"v":1,"accepted":true,"summary":"Apply patch to src/auth.rs (+12/-3)","branch":"feat/auth"}
```

## Controls

- `1` / `2` / `3` (or custom `hotkey`): Toggle each agent between `station` and `hotkey_station`
- `g`: Walk agent to the Sign-Off Gate · `c`: Send all agents to the Coffee Lounge
- `Y` / `N`: Approve or reject the pending gate request
- `/move <agent> <station>`, `/gate [agent]`, `/coffee`, `/quit` (plus custom agent `command`s)
- `b`: Toggle Zen mode (hide/show side panels to expand `VIRTUAL OFFICE` to 100% viewport)
- `p`: Cycle render mode (`Native Pixel` → `HD Halfblocks` → `HD Kitty` → `HD Sixel` → `HD iTerm2`)
- `t`: Toggle midnight theme · `q`: Quit

## Responsive Viewport & Pixel Tiers

`Native Pixel` adapts automatically as you resize your terminal or run inside a narrow IDE split pane alongside Claude Code / Gemini CLI:
- **Adaptive TUI Layout**: `Wide` (`105+` cols, clamped sidebar), `Standard` (`90–104` cols, non-truncating sidebar), `Stacked` (`60–89` cols, 100%-width office with bottom split strip), and `Mini` (`< 60` cols or `[b]` Zen toggle).
- **Crisp Integer Pixel Tiers**: Uncapped room sizing automatically switches sprites and furniture across `1×`, `2×`, and `3×` integer pixel scales (unlocking progressive detail like window mullions, glasses bridges, keyboard keycaps, and wood-grain highlights) with automatic badge density (`Full` → `Initial+Icon` → `Icon`) and collision de-overlapping.

## Custom HD Art Assets (Optional)

Used when toggled into an `HD` render mode via `[p]`:
- `assets/office_bg.png` — `960×540` isometric office room
- `assets/chars/<id>.png` — `256×384` sprite sheets (`4×4` grid of `64×96` frames: Idle, Walk Front, Walk Back, Work)
