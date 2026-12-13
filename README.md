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

## Connect Claude Code and Gemini CLI (`hakoniwa hook`)

`hakoniwa hook` is a hook command for coding agents. It reads the agent's hook payload from stdin, moves the agent to the matching station and logs what it is doing:

| Agent does | Station | Log example |
| --- | --- | --- |
| Reads or searches (`Read`, `Grep`, `read_file`, …) | Whiteboard | `Read Cargo.toml` |
| Edits files (`Edit`, `Write`, `write_file`, `replace`, …) | DevDesk | `Edited auth.rs` |
| Runs commands (`Bash`, `run_shell_command`, …) | ServerRack | `Ran cargo test` |
| Asks for permission (`PermissionRequest`, permission `Notification`) | ApprovalGate (alert) | `Wants to run rm -rf target` |
| Finishes a turn or waits for input (`Stop`, `AfterAgent`, idle `Notification`) | Lounge | `Turn complete` |

It always prints valid JSON (`{}`) and exits 0, even on a payload it can't read, so it never stalls the agent. Put `hakoniwa` on your `PATH` first:

```bash
cargo install --path .
```

Then connect your agents from the project folder:

```bash
hakoniwa connect claude          # or: gemini, all
hakoniwa connect gemini --agent ren --dry-run   # show the changes first
hakoniwa disconnect all          # remove only Hakoniwa's hooks
```

`connect` adds the hook entries to `.claude/settings.json` or `.gemini/settings.json` (`--global` uses the ones in your home folder) and keeps everything else in those files. Running it again changes nothing. It also adds the agent to `hakoniwa.toml` with its own colour and hotkey if it isn't there yet. A new `hakoniwa.toml` holds only the connected agents, not the demo team. `disconnect` removes only Hakoniwa's hooks (commands starting with `hakoniwa hook`) and leaves the roster as it is. Antigravity isn't supported by `connect` yet.

The agent id must match an `id` in `hakoniwa.toml`. `HAKONIWA_AGENT_ID` overrides `--agent`; with neither, the id is `claude`, `gemini` or `antigravity`.

To set the hooks up by hand instead, this is what `connect` writes. Claude Code (`.claude/settings.json` in your project):

```json
{
  "hooks": {
    "PreToolUse":       [{ "matcher": "*", "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina" }] }],
    "PermissionRequest": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina" }] }],
    "Notification":     [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina" }] }],
    "Stop":             [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina" }] }]
  }
}
```

Gemini CLI (`.gemini/settings.json`):

```json
{
  "hooks": {
    "BeforeTool":   [{ "matcher": ".*", "hooks": [{ "type": "command", "command": "hakoniwa hook --agent ren" }] }],
    "Notification": [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent ren" }] }],
    "BeforeAgent":  [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent ren" }] }],
    "AfterAgent":   [{ "hooks": [{ "type": "command", "command": "hakoniwa hook --agent ren" }] }]
  }
}
```

After-tool events (`PostToolUse`, `AfterTool`) are ignored, so registering them only costs time. Add `--verbose` to see on stderr why a payload was skipped.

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
