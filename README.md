# Hakoniwa

Isometric pixel-art virtual office TUI for AI coding agents. By default it draws a detailed pixel-art room (the `Diorama` mode) with the best image protocol your terminal has; `[p]` switches to the native text-cell renderer or the painted HD art.

New here? The [cookbook](docs/cookbook.md) walks through setting up agents and running Hakoniwa, one short recipe at a time.

## Install

With Homebrew (macOS on Apple Silicon, Linux on ARM or Intel/AMD):

```bash
brew install planktonsoft/tap/hakoniwa
```

Or from source:

```bash
cargo install --path .
```

The painted HD art (`assets/`) is built into the binary, so an installed `hakoniwa` shows it from any folder. A file at the same path in the folder you run it from replaces the built-in one.

### Checks (CI)

Every pull request and every push to `main` runs `.github/workflows/ci.yml`: `cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test` on Linux and macOS, plus a smoke test of the release binary (`--help`, and `hakoniwa hook` always printing `{}`), and `cargo deny check`. That last one enforces the dependency policy in `deny.toml`: no known vulnerabilities or yanked crates, only the listed licences, no wildcard versions, and crates.io as the only source. Run the same checks before you push:

```bash
cargo fmt --all --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
```

`cargo deny` is a separate install: `cargo install --locked cargo-deny`, then `cargo deny --locked check`.

`Cargo.lock` is committed, so CI and releases build with exactly the tested dependency versions.

Every Monday:

- **Dependabot** (`.github/dependabot.yml`) opens grouped update PRs: one for minor and patch Rust updates, one for major ones, and one for GitHub Actions. The actions in `release.yml` are skipped there, because `dist` generates that file; update them by raising `cargo-dist-version` in `dist-workspace.toml` and running `dist generate`.
- **Security audit** (`.github/workflows/security-audit.yml`) runs `cargo audit` on `Cargo.lock` and keeps one issue labelled `security-audit` up to date: opened when there are findings, commented on when they change, closed when the audit is clean. Run it any time from **Actions → Security audit → Run workflow**, or locally with `cargo install cargo-audit && cargo audit`.

### Releasing

Releases are built by [`dist`](https://github.com/axodotdev/cargo-dist) (config in `dist-workspace.toml`, workflow in `.github/workflows/release.yml`). To publish one, bump `version` in `Cargo.toml`, then on GitHub open **Actions → Release → Run workflow** and enter the tag (e.g. `v0.1.0`; `dry-run` only plans). The run first repeats the CI checks and stops if any fail; then it builds the binaries, creates the GitHub release and pushes the updated formula to [`planktonsoft/homebrew-tap`](https://github.com/planktonsoft/homebrew-tap). It needs a `HOMEBREW_TAP_TOKEN` repository secret that can push to the tap, and the repository must be public for `brew install` to download the release.

## Run

```bash
cargo run
# or specify a custom config / replay existing events:
cargo run -- --config hakoniwa.toml --replay
```

To see what it looks like before connecting anything, run the demo:

```bash
hakoniwa --demo   # or: cargo run -- --demo
```

The built-in team (Sora, Mina and Ren) acts out a short story on a loop: a spec, an approval you can answer with `Y` / `N` (the story answers it itself if you don't), TDD, a review and QA, then a coffee break. The demo ignores `hakoniwa.toml` and writes nothing: no events, decisions, pipeline state or agent runs, so it is safe to try in any folder.

## Configure Agents (`hakoniwa.toml`)

Edit [`hakoniwa.toml`](hakoniwa.toml) to customize studio settings, pipeline stages, and any number of agents — no recompilation needed:

```toml
[studio]
title = "HAKONIWA"
midnight_mode = false
events_file = ".hakoniwa/events.jsonl"
decisions_file = ".hakoniwa/decisions.jsonl"
auto_spawn_agents = true     # an unknown agent id in an event gets its own character
idle_lounge_secs = 120       # quiet this long -> walk to the Lounge (0 = never)
log_history = 200            # activity log entries kept for scrolling back
notify = true                # desktop notification and bell on approvals and pipeline stops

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
harness = "claude"           # optional: claude | gemini | antigravity (shown in the TEAM panel)
model = "opus"               # optional: model to use when Hakoniwa starts the agent
effort = "high"              # optional, Claude: low | medium | high | xhigh | max
                             #   Codex: none | minimal | low | medium | high | xhigh | max | ultra | persistent
worktree = ".worktrees/sora" # optional: folder the agent works in (created by /run if missing)
skills = ["tdd"]             # optional: skills its runs get (see "Runs" below)
```

`home_station` works as another name for `station`. Roles are free text (`dev`, `qa`, `reviewer`, `/to-spec`, …), so you can add any kind of team member without changing code. Commands can name an agent by id, name or role: `/move @qa Lounge`, `/gate @reviewer`. If two agents share a role, Hakoniwa lists them and asks you to name one instead of guessing.

Agents start out **resting** at their station and only show **working** once an event or command sends them somewhere. An agent that hears nothing for `idle_lounge_secs` walks to the Lounge, unless it is waiting at the Approval Gate. Its next event brings it back: to the station the event names or, if none, to its own station. An event from an id that isn't in `[[agents]]` (say `claude-review`) adds a character to the office. Its colours, hair, style and prop come from a hash of the id, so it looks the same every time. Set `auto_spawn_agents = false` to log `[warn] Unknown agent` instead.

## Drive Agents Live (`hakoniwa emit` / JSONL Bridge)

Any script, CLI wrapper, or coding-agent hook (Claude Code, Codex, Gemini, Git hooks) can control characters in real time while the TUI is running:

```bash
# Move an agent and log what they're doing
cargo run -- emit --agent mina --station DevDesk --log "Running cargo test"

# Update pipeline stage status (done | active | pending | failed)
cargo run -- emit --stage "/tdd" --status active

# Request human sign-off (walks agent to the Torii Approval Gate & lights lantern)
cargo run -- emit --agent mina --approval "Apply patch to src/auth.rs (+12/-3)" --branch "feat/auth"
```

Or append one JSON line directly to `.hakoniwa/events.jsonl`:

```bash
echo '{"v":1,"agent":"ren","station":"ServerRack","log":"CI green on main"}' >> .hakoniwa/events.jsonl
```

Every field, the decision format and how the format may change are in [docs/events.md](docs/events.md).

When you press `Y` or `N` on a pending approval in the TUI, Hakoniwa appends the decision to `.hakoniwa/decisions.jsonl`:

```json
{"v":1,"accepted":true,"summary":"Apply patch to src/auth.rs (+12/-3)","branch":"feat/auth"}
```

Several approvals wait in a queue (the bar shows `APPROVAL 1/3`); `Y` / `N` answers the oldest. A request sent with `hakoniwa gate` (below) also has a `request_id`, and its decision carries the same id.

## Connect Claude Code, Gemini CLI and Antigravity (`hakoniwa hook`)

`hakoniwa hook` is a hook command for coding agents. It reads the agent's hook payload from stdin, moves the agent to the matching station and logs what it is doing:

| Agent does | Station | Log example |
| --- | --- | --- |
| Reads or searches (`Read`, `Grep`, `read_file`, `view_file`, …) | Whiteboard | `Read Cargo.toml` |
| Starts on a new prompt (`UserPromptSubmit`, `BeforeAgent`, Antigravity's first `PreInvocation` of a turn) | Whiteboard | `Reading a new prompt` |
| Edits files (`Edit`, `Write`, `write_file`, `write_to_file`, …) | DevDesk | `Edited auth.rs` |
| Runs commands (`Bash`, `run_shell_command`, `run_command`, …) | ServerRack | `Ran cargo test` |
| Asks for permission (`PermissionRequest`, permission `Notification`) | ApprovalGate (alert) | `Wants to run rm -rf target` |
| Finishes a turn or waits for input (`Stop`, `AfterAgent`, idle `Notification`) | Lounge | `Turn complete` (`Turn failed` for an Antigravity turn that ended in an error) |

It always prints valid JSON and exits 0, even on a payload it can't read or a flag it doesn't know, so it never stalls the agent. The reply is `{}`, except Antigravity's `PreToolUse`, which gets `{"decision":"allow"}`: older Antigravity versions deny the tool call on any other answer. Put `hakoniwa` on your `PATH` first:

```bash
cargo install --path .
```

Then connect your agents from the project folder:

```bash
hakoniwa connect claude          # or: gemini, antigravity, all
hakoniwa connect gemini --agent ren --dry-run   # show the changes first
hakoniwa disconnect all          # remove only Hakoniwa's hooks
```

`connect` adds the hook entries to `.claude/settings.json`, `.gemini/settings.json` or Antigravity's `.agents/hooks.json`, and keeps everything else in those files. `--global` uses the ones in your home folder (for Antigravity, `~/.gemini/config/hooks.json`, which its app and `agy` CLI share); `--local` uses Claude's personal `.claude/settings.local.json`, which Claude Code keeps out of git. Running it again changes nothing. It also adds the agent to `hakoniwa.toml` with its own colour, hotkey and `harness` if it isn't there yet, so `/run` can start it. A new `hakoniwa.toml` holds only the connected agents, not the demo team or its pipeline, and ends with a commented-out `[[pipeline]]` example. `disconnect` removes only Hakoniwa's hooks (commands starting with `hakoniwa hook`, or Antigravity's `"hakoniwa"` group) and leaves the roster as it is.

Antigravity loads a project's `.agents/hooks.json` only once you trust the folder in Antigravity. Its hooks have no permission event, so an Antigravity agent never walks to the Approval Gate.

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

Antigravity (`.agents/hooks.json`). The top level holds named groups, and Hakoniwa owns the `"hakoniwa"` group: `connect` replaces only that, and `disconnect` deletes it (and the file, if nothing else was in it). Each command names its harness and event, because Antigravity before agy 1.5.4 doesn't put the event in the payload:

```json
{
  "hakoniwa": {
    "SessionStart":  [{ "type": "command", "command": "hakoniwa hook --harness antigravity --agent agy --event SessionStart", "timeout": 10 }],
    "PreInvocation": [{ "type": "command", "command": "hakoniwa hook --harness antigravity --agent agy --event PreInvocation", "timeout": 10 }],
    "PreToolUse":    [{ "matcher": ".*", "hooks": [{ "type": "command", "command": "hakoniwa hook --harness antigravity --agent agy --event PreToolUse", "timeout": 10 }] }],
    "Stop":          [{ "type": "command", "command": "hakoniwa hook --harness antigravity --agent agy --event Stop", "timeout": 10 }]
  }
}
```

The research behind this, with sources and the open questions, is in [docs/research/antigravity-hooks.md](docs/research/antigravity-hooks.md).

After-tool events (`PostToolUse`, `AfterTool`, `PostInvocation`) are ignored, so registering them only costs time. Add `--verbose` to see on stderr why a payload was skipped.

## Approve From Hakoniwa (`--gate`)

By default the Approval Gate only shows that an agent is waiting; you still answer in the agent's own terminal. With the gate turned on, you answer in Hakoniwa instead:

```bash
hakoniwa connect claude --gate
```

Now when Claude Code would ask for permission, the agent walks to the gate and the request shows up in Hakoniwa's approval bar. Press `Y` to allow it or `N` to reject it, and Claude carries on (or stops) without you switching windows.

`A` allows it and keeps allowing the same thing from that agent until you close Hakoniwa. For a shell command that is the exact command: allowing `cargo test` doesn't allow `cargo test && rm -rf ~`, `cargo fmt` or any other command, so each new one is asked about. For other tools, such as an edit, it is every call of that tool by that agent. A request that doesn't say what it would run (a `hakoniwa gate` summary, or a shell request from an older hook) has no `[A]`, and `A` approves it once.

Text from agents is never drawn as it was sent. In the approval bar and the diff view nothing is hidden: a terminal escape shows as `␛`, a line break inside a command as `␊`, and an invisible character, such as a bidi override that could make `rm -rf ~` read as something else, as `⟨U+202E⟩`. In logs, run output and notifications, colour codes and other escape sequences are dropped.

It is opt-in, and Claude always keeps its own prompt as a fallback. When Hakoniwa isn't running, or nobody presses `Y`/`N` within 120 seconds (`--gate-timeout <secs>` on the hook command), the hook steps aside and Claude asks in its terminal as usual. Closing Hakoniwa hands any waiting requests back to Claude right away. Run `hakoniwa connect claude` without `--gate` to turn it off.

`connect --gate` writes this `PermissionRequest` hook, with a `timeout` longer than the gate's wait so Claude doesn't cut it off:

```json
"PermissionRequest": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "hakoniwa hook --agent mina --gate", "timeout": 180 }] }]
```

Gemini CLI and Antigravity can be gated too:

```bash
hakoniwa connect gemini --gate
hakoniwa connect antigravity --gate
```

Neither tells a hook when it would ask you, so the gate asks about their **edits and shell commands** instead (`write_file`, `replace`, `run_shell_command`, `write_to_file`, `run_command`, …). Reads, searches and tools Hakoniwa doesn't know go straight through. `connect --gate` puts `--gate` on their tool hook (`BeforeTool` or `PreToolUse`), with a timeout longer than the gate's wait.

| Your answer | Gemini CLI | Antigravity |
| --- | --- | --- |
| `Y` | The call goes on to Gemini's own approval rules. In its default mode Gemini still asks in its terminal for edits and commands; with `--approval-mode auto_edit`, for shell commands only. With `--yolo`, Hakoniwa's `Y` is the only question, and `N` still blocks. | Runs it without agy asking again (`auto_approve`, agy 1.5.7 or later). |
| `N` | Blocked, with "Rejected in the Hakoniwa approval gate". | Blocked, with the same reason. |
| No answer, or Hakoniwa closed | Gemini's own rules decide, as without the gate. | agy's normal checks, as without the gate. |

Agents that Hakoniwa starts itself (`/run`, `/pipeline`) aren't gated this way: their connected hooks stand down, and headless runs follow each tool's own rules (see above).

Scripts can ask too. `hakoniwa gate` waits for your answer and reports it in its exit code:

```bash
if hakoniwa gate --agent mina --summary "Deploy to production"; then ./deploy.sh; fi
```

| Exit code | Meaning |
| --- | --- |
| `0` | Approved (`Y`) |
| `2` | Rejected (`N`) |
| `3` | No answer: Hakoniwa isn't running, or `--timeout` (default 120 s) passed |

Hakoniwa knows it's running from `.hakoniwa/tui.alive`, which it refreshes every second and deletes when it quits.

### Notifications

When an approval waits or a pipeline finishes or stops, Hakoniwa sends a desktop notification (OSC 9) and rings the terminal bell, so you hear about it while you work in another window. Terminals that support OSC 9 (iTerm2, WezTerm, kitty, Ghostty, Windows Terminal and others) show the notification; the rest just ring. Set `notify = false` under `[studio]` to turn both off.

Inside tmux the notification is wrapped so tmux passes it on, which tmux 3.3 or later does only when passthrough is allowed. Add this to `~/.tmux.conf`, then run `tmux source-file ~/.tmux.conf`:

```tmux
set -g allow-passthrough all
```

`all` matters: with `on`, tmux passes it on only while Hakoniwa's pane is on screen, so nothing arrives while you work in another tmux window. Without passthrough you still get the bell: tmux marks Hakoniwa's window in its status line and passes the bell on to your terminal by default (`bell-action any`).

## Start Agents From Hakoniwa (`/run`)

Hakoniwa can also give agents work. Type a prompt for an agent in the prompt bar:

```text
/run @dev fix the failing test in src/auth.rs
/resume @dev now add a regression test        # continues dev's last session
/cancel @dev                                  # stops dev and drops its queued prompts
/tdd #2 @dev                                  # an agent's own `command`, sent as a prompt
```

Hakoniwa starts the agent's harness headless (`claude -p … --output-format stream-json`) in its `worktree`, or in the project folder when it has none. A missing worktree is created with `git worktree add` on a branch `hakoniwa/<id>` from the current branch. The agent's `model` is passed on, and so is `effort`: `--effort` for a Claude agent, `-c model_reasoning_effort=<level>` for a Codex agent (new and resumed runs). Which Codex levels work depends on the model. Gemini CLI sets its thinking in its own settings, an Antigravity model name already carries the level (pick one from `agy models`), and Hakoniwa has no way to pass one to OpenCode, so it refuses `effort` for those harnesses when it loads the config.

Before each run starts, the agent's `skills` are put where its harness reads skills in the run's folder: `.claude/skills/` for Claude, `.agents/skills/` for Gemini and Antigravity. A name is looked up as in the prompt bar: the project's and your own skill folders, and Claude plugins (`pocock:grill`, or `grill` if only one plugin has it). So a worktree agent gets the project's skills, and an Antigravity agent can use a skill that only a Claude plugin has.
- A skill the harness already sees from there is left where it is: a Claude plugin skill for a Claude agent, a skill in your home folder, or a project skill when the run is in the project.
- The rest are copied, with the same marker as `hakoniwa skills add`, and copied again when their source changes. In a worktree, the copies are added to git's exclude file, so they don't show up as changes.
- A folder of the same name that Hakoniwa didn't install is never touched; the log says once that it was kept.
- A skill Hakoniwa can't find stops the run before it starts, naming the skill.
- The log says `[Mina] installed skills: tdd` when something was copied. The TEAM panel marks a running agent with `▶` and its queued prompts with `+n`, and the activity log shows each run start and finish with its result.

- **Approvals:** the run gets Hakoniwa's hooks, permission requests included, so you answer every tool permission with `Y`/`N` in the approval bar. A request nobody answers in 120 seconds is denied, and Claude carries on without that tool. You don't need `hakoniwa connect` for this. If the project is connected too, its hooks stand down inside a run, so nothing shows up twice.
- **One run per agent:** a prompt for a busy agent waits in its queue and starts when the current run ends.
- **Sessions:** each run is recorded in `.hakoniwa/runs.jsonl` with its session id, result, exit code and cost. `/resume` picks up the agent's last session, even after Hakoniwa restarts.
- **Stopping:** `/cancel` stops the run and everything it started. Quitting Hakoniwa stops every run.

The same from a terminal or script. It waits for the run and prints the result; the exit code is 0 when it succeeded:

```bash
hakoniwa run --agent @dev "fix the failing test in src/auth.rs"
hakoniwa run --agent dev --resume last "now add a regression test"
```

Agents with `harness = "claude"`, `"gemini"` or `"antigravity"` can be started. Set `HAKONIWA_CLAUDE_BIN`, `HAKONIWA_GEMINI_BIN` or `HAKONIWA_AGY_BIN` to use a `claude`, `gemini` or `agy` that isn't on your `PATH`.

- **Claude Code** permission requests come to the approval gate. With `hakoniwa run` and Hakoniwa closed, nobody can answer them, so they are denied.
- **Gemini CLI** keeps its own approval rules. Run headless, it denies every tool call that would need your approval (writing files and running shell commands, by default), and the gate can't change that. Allow tools in Gemini's own settings or policies if the agent needs them. Hakoniwa animates a Gemini run from its output, so it needs no `connect`. Gemini refuses to run headless in a folder it doesn't trust: trust the folder in `gemini` first, or set `GEMINI_CLI_TRUST_WORKSPACE=true`.
- **Antigravity** (`agy`) doesn't stop to ask when run headless: tools run as its own permission settings allow (in testing with agy 1.5.31, shell commands ran without asking), and the gate never sees them. Give an Antigravity agent only work you'd let it do unattended. Like Gemini, a run is animated from its output and needs no `connect`. `model` takes a name from `agy models`, and `--resume` continues the agy conversation.

## Pipeline (`/pipeline`)

The `[[pipeline]]` stages in `hakoniwa.toml` can hand work from agent to agent. Give each stage a `role` (an agent id, name or role) and, usually, a `skill`:

```toml
[[pipeline]]
name = "spec"
role = "qa"
skill = "to-spec"
reviewers = ["security"]     # check the stage's result before it moves on
gate = true                  # wait for Y/N before the next stage

[[pipeline]]
name = "tdd"
role = "dev"
skill = "tdd"
station = "DevDesk"          # where the agent works during the stage (default: its own station)
per_ticket = true            # run once per open issue labelled ready-for-agent
ship = true                  # each ticket to a pull request before the next (see below)
reviewers = ["qa"]           # a review that blocks sends the work back to dev
max_fix_rounds = 2           # how often (default 2), then you decide

[[pipeline]]
name = "test"
role = "qa"
prompt = "Run the tests and try it out. Don't change the code; report what fails."
```

Then type `/pipeline fix the login timeout` in the prompt bar. Each stage runs in turn:

1. The stage's agent walks to its station and gets the stage's skill on your input (`/to-spec fix the login timeout`), followed by what the previous stage handed on: its result, and its reviewers' findings.
   - A stage's `prompt` says what its agent should do. It follows the skill, or, with no skill, it is the agent's task and your input is given as the chain's goal.
   - A later stage with neither is told which stage it does and that the earlier stages have done theirs. Without that, a `test` stage told only "fix the login timeout" would fix it all over again.
   - A `per_ticket` stage first lists the project's open GitHub issues labelled `ready-for-agent` (with `gh`), and runs once per issue, oldest first: `/tdd #12 Add a parser`. The runs go to its agent one at a time. The stage is done when every issue's run has finished, and it hands on each issue's result under a `## #12 Add a parser` heading. One failed run fails the stage, naming the issue. With no ready issues, the stage says so and is done. The list is saved with the chain, so a restart reruns only the issues that weren't finished.
   - With `ship = true`, a `per_ticket` stage takes **each ticket all the way to a pull request before the next starts**, instead of starting them all at once. See *Shipping tickets* below.
2. Its `reviewers` then each review that result; on a `per_ticket` stage, each issue's, as soon as its run ends. A reviewer lists what must be fixed, then any nits, and ends with `Verdict: block` or `Verdict: pass`.
   - When every reviewer passes it, the work goes on, and the nits are handed on with it.
   - When one blocks it, the stage's agent gets the blocking reviews to fix (only that issue, on a `per_ticket` stage), and then the reviewers look again. The log says `blocked by Ren; back to Mina (fix round 1/2)`.
   - When it is still blocked after `max_fix_rounds` rounds (2 unless set; 0 asks you at the first block), or a reviewer's reply has no `Verdict:` line, the work waits for you. Once the stage's other work is done, the approval bar asks `the tdd review needs you … Go on anyway?`, and the log shows each held piece with the first line of each review. `Y` goes on with the reviews handed on (it answers the stage's own gate too), and `N` stops the chain.
3. At a `gate` stage, the approval bar asks whether to go on: `Y` starts the next stage, `N` stops the chain.

### Shipping tickets (`ship = true`)

On a `per_ticket` stage, `ship = true` finishes one issue before starting the next:

1. Before the first ticket, the stage's agent's folder (its `worktree`, or the project) must have no uncommitted changes. Hakoniwa fetches and moves it to `origin/<default branch>` (detached), so the work starts from an up-to-date base.
2. The agent works on the ticket. Its prompt says Hakoniwa does the git work: it may commit, but doesn't switch branches, push or open a pull request.
3. The stage's `reviewers` review it, and blocks go back for fixes as usual. Reviewers are told the ticket's changes are everything since its base branch. A review that can't settle asks you right away: `Y` ships the ticket anyway, `N` stops the chain.
4. Hakoniwa ships it. It creates branch `hakoniwa/issue-<n>` from what the agent left and commits any uncommitted changes. It then pushes the branch, opens a pull request with `gh` (title: the issue's title; body: `Closes #n`, what was done and the reviews), and removes the issue's `ready-for-agent` label. The log shows `#12 Add a parser: pull request https://…`.
5. The next ticket starts on top of that commit, so it can use the earlier work. **The pull requests stack:** the second one goes into the first one's branch, and so on. Merge them in order. When you merge one and delete its branch, GitHub moves the next pull request onto `main`.

The stage hands on each ticket's result with its pull request link. A git or `gh` failure (a rejected push, say) fails the stage and names the ticket. Pull requests already open stay open. A ticket that left no changes fails too, because there is nothing to open. After a restart, a ship step that was under way is repeated. An existing pull request for the branch is reused, not opened twice.

Set `HAKONIWA_GH_BIN` to use a `gh` that isn't on your `PATH`. The PIPELINE panel shows each stage as `·` pending, `▶` active, `✓` done or `✗` failed. A failed run fails its stage and stops the chain. `/pipeline` on its own says where the chain is, and `/pipeline stop` stops it and its runs. The chain is saved in `.hakoniwa/pipeline.json`, so if you quit, the next start picks it up at the stage it was on.

A `hakoniwa.toml` with its own `[[agents]]` and no `[[pipeline]]` has no stages: the PIPELINE panel is hidden and `/pipeline` says how to add some. Only the demo team, with no `[[agents]]` in the file, comes with the demo chain. Stages run through `/run` (see above), so every stage's agent needs a `harness` that Hakoniwa can start. Stages without a `role` are only shown, and `hakoniwa emit --stage` still updates them.

## Skills (`/name`)

Skills are folders with a `SKILL.md`, in the Agent Skills format that Claude Code, Gemini CLI and Antigravity all read. Type one in the prompt bar like a command, and add `@agent` or `@role` for who should do it. With no `@`, it goes to the agent you're inspecting (`Tab`):

```text
/tdd add a parser for the config file @dev
/mattpocock-skills:grill-me the plan @qa
/grill-me the plan                             # a plugin skill by its own name works too
```

- **Claude** and **Antigravity** agents get the line as typed (`/tdd add a parser …`), and the harness runs the skill. Antigravity sees the skills Gemini sees.
- **Gemini** agents choose skills themselves, so they are asked by name: ``Use the `tdd` skill: add a parser …``.
- An agent whose harness can't see the skill isn't sent it; Hakoniwa says why instead.
- Any other `/x` goes to the agent as typed too, for skills Hakoniwa didn't find and the harness's own commands.

Typing `/` lists Hakoniwa's commands and every skill found, with descriptions; `@` lists agents and roles. `↑`/`↓` choose, `Tab` fills it in. Hakoniwa finds skills in:

| Harness | Project | User |
| --- | --- | --- |
| Claude Code | `.claude/skills/` | `~/.claude/skills/` and installed plugins (as `plugin:skill`) |
| Gemini CLI | `.gemini/skills/`, `.agents/skills/` | `~/.gemini/skills/`, `~/.agents/skills/` |

It looks again every 15 seconds, so a skill you add shows up while Hakoniwa is open.

**Hakoniwa's own commands** also work as `/hk:name` (`/hk:run`, `/hk:gate`, …). When a skill has the same name as one of them, the bare name runs the skill and `/hk:` reaches Hakoniwa's command.

**Install a skill once for both harnesses:**

```bash
hakoniwa skills add https://github.com/<owner>/<repo>         # every skill in a git repository
hakoniwa skills add ./my-skills --skill tdd                    # just one, from a folder
hakoniwa skills add <source> --global                          # into ~ instead of the project
hakoniwa skills list
hakoniwa skills remove tdd
```

A skill is copied into `.agents/skills/<name>/` (which Gemini reads) and linked into `.claude/skills/<name>` (which Claude reads). Adding it again updates it. Hakoniwa never replaces or removes a skill it didn't install unless you pass `--force`.

## Controls

- `1` / `2` / `3` (or custom `hotkey`): Toggle each agent between `station` and `hotkey_station`
- `g`: Walk agent to the Sign-Off Gate · `c`: Send all agents to the Coffee Lounge
- `Y` / `N`: Approve or reject the oldest pending gate request
- `Tab` / `Shift+Tab`: Inspect the next or previous agent · `Esc`: back to everyone (see below)
- `PgUp` / `PgDn` (or `[` / `]`): Scroll the activity log · `End`: back to the newest line
- `/run @agent <prompt>`, `/resume @agent <prompt>`, `/cancel @agent`: start, continue or stop an agent's work (see below)
- `/move <agent> <station>`, `/gate [agent]`, `/coffee`, `/quit` (plus custom agent `command`s); each also as `/hk:name`
- `/pipeline <what to do>`, `/pipeline stop`: run the pipeline's stages in turn (see above)
- `/skill … @agent`: run a skill (see above) · typing `/` or `@` lists what fits: `↑`/`↓` choose, `Tab` fills it in
- `z` or `b`: Zoom: hide the side panels so the office fills the window
- `p`: Cycle render mode (`Diorama` → `Native Pixel` → `HD Halfblocks` → `HD Kitty` → `HD Sixel` → `HD iTerm2`)
- `t`: Toggle midnight theme · `q`: Quit

## Activity Log & Agent Inspector

Every line in **ACTIVITY** has the time it happened, and Hakoniwa keeps the last `log_history` lines (200 by default) to scroll back through. While you're scrolled up, the title shows how far (`ACTIVITY ↑12`), and new lines arrive below without moving what you're reading.

Press `Tab` to inspect an agent, and again for the next one. The inspected agent gets a light ring on the floor and a marker over its head (in Native Pixel mode, its name badge lights up), and its TEAM row is marked with `›`. The activity panel then shows the agent's card first:

- name, role and harness;
- what it's doing, where, and for how long;
- its branch and worktree, once a hook event or a `/run` has told Hakoniwa;
- its `/run` state: running (and how many prompts are queued), or how the last run ended.

Below the card, the log shows only that agent's lines. `Esc` (or `Tab` past the last agent) goes back to everyone.

## Diorama Mode (Default)

A hand-built isometric room: whiteboard, desk with monitors, server racks, torii approval gate, sofa lounge, day and night lighting. Agents take their hair and outfit colours from `hakoniwa.toml` (`style = "ponytail"` gives long hair) and walk around the furniture to their station. Each station has five spots: an agent arriving takes the first free one and keeps it until it leaves, so agents sharing a station stand side by side and nobody already there moves.

- **Image protocol**: Hakoniwa asks the terminal what it supports. Kitty, WezTerm and other graphics terminals get real pixels; others get half-block characters. In iTerm2 it uses Sixel, because iTerm2 asks "Allow Terminal-Initiated Display?" for every iTerm2-protocol image. Force one with `HAKONIWA_GRAPHICS=sixel|kitty|iterm2|halfblocks`.
- **Detail**: with room for 2× or more on a graphics terminal, the room is drawn at HD detail (faces, wood grain, monitor code). Force it with `HAKONIWA_DETAIL=native|hd`.
- **Sharp pixels**: the art is never smoothed. When the office is smaller than the room, you see a sharp crop of the floor if at least half of it fits, otherwise hard-edged shrinking. Press `z` for more room.
- **Layout**: `Wide` and `Standard` put the office beside a sidebar sized so the room fits at 1× or more, `Stacked` puts it above the panels, and `Mini` is text only.

## Responsive Viewport & Pixel Tiers

`Native Pixel` adapts automatically as you resize your terminal or run inside a narrow IDE split pane alongside Claude Code / Gemini CLI:
- **Adaptive TUI Layout**: `Wide` (`105+` cols, clamped sidebar), `Standard` (`90–104` cols, non-truncating sidebar), `Stacked` (`60–89` cols, 100%-width office with bottom split strip), and `Mini` (`< 60` cols).
- **Crisp Integer Pixel Tiers**: Uncapped room sizing automatically switches sprites and furniture across `1×`, `2×`, and `3×` integer pixel scales (unlocking progressive detail like window mullions, glasses bridges, keyboard keycaps, and wood-grain highlights) with automatic badge density (`Full` → `Initial+Icon` → `Icon`) and collision de-overlapping.

## Custom HD Art Assets (Optional)

Used when toggled into an `HD` render mode via `[p]`:
- `assets/office_bg.png` — `960×540` isometric office room
- `assets/chars/<id>.png` — `256×384` sprite sheets (`4×4` grid of `64×96` frames: Idle, Walk Front, Walk Back, Work)

## Security

To report a vulnerability, such as a way past the Approval Gate, please don't open a public issue. See [SECURITY.md](SECURITY.md) for how to report it privately and what is in scope.

## License

MIT. See [LICENSE](LICENSE).
