# Agent visualization as a virtual office: landscape, features, and connecting Claude & Gemini

Research date: 2026-12-12. Versions checked that day: Claude Code 2.1.346 (local `claude --version`), `@google/gemini-cli` 0.73.0 (npm), `agent-client-protocol` crate 5.9.0, `rmcp` crate 3.13.0, `@agentclientprotocol/claude-agent-acp` 0.117.1. These tools change quickly. Check the flags again before you build on them.

## TL;DR

- **The closest prior art is Pixel Agents** (MIT, VS Code extension plus `npx pixel-agents`). It shows Claude Code sessions as pixel-art workers in an office. It gets events from Claude Code hooks (`SessionStart`, `PreToolUse`, `PermissionRequest`, `Stop`, …), and when hooks are unavailable it reads the `~/.claude/projects/*.jsonl` transcripts. Hakoniwa is the terminal-native version of the same idea, and its pipeline, gate, and slash-command concepts give it room to stand apart. [S1]
- **Most other "agent office" projects are simulations, not dashboards of real agents.** AI Town, Smallville (Generative Agents), ChatDev 1.0, and MetaGPT run their own LLM loops. Observability tools (Langfuse, AgentOps, disler's hooks dashboard) show live events as timelines, not as characters. [S3–S10]
- **The easiest way to connect both CLIs is hooks feeding a local endpoint inside Hakoniwa.** Claude Code has native `type: "http"` hooks. Gemini CLI has only `command` hooks, so a tiny `hakoniwa emit` subcommand forwards stdin to the same endpoint. This works with the interactive sessions the user already runs, and the work is about one day. [S11, S14]
- **Approvals.** Claude Code's `PermissionRequest` hook can block (default timeout 600 s) until the user presses Y or N in the TUI, then return `allow` or `deny`. Gemini CLI's `Notification(ToolPermission)` hook is observability-only and cannot grant permission, so it cannot be wired to Y/N. [S11, S14]
- **The best long-term "Hakoniwa drives the agents" path is ACP (Agent Client Protocol).** There is an official Rust crate, `agent-client-protocol`, at v5.9.0. Gemini CLI has `gemini --acp` built in (`--experimental-acp` still works but is deprecated). Claude reaches ACP through the `@agentclientprotocol/claude-agent-acp` adapter (renamed from `zed-industries/claude-code-acp`). ACP's `session/request_permission` maps one-to-one onto the Y/N gate. [S15–S19]
- **Headless `-p --output-format stream-json` works for both CLIs, but the event schemas differ, and approvals are awkward.** Claude needs `--permission-prompt-tool` or a hook. For Gemini, interactive approval in headless mode is unverified. Use it for one-shot "send agent to station" jobs, not as the main integration. [S12, S13]
- **Top features:** a real event bus with a session→character mapping, a live Y/N gate backed by real permission requests, cost/token/context meters, a task board driven by the pipeline, and an append-only audit log with replay. To generalize beyond software, make stations, roles, and pipelines data (TOML templates for each department) and bring in documents, email, and calendar through MCP connectors.

## A. Landscape

| Tool | What it shows | How it gets agent events | License | Lesson for Hakoniwa |
|---|---|---|---|---|
| **Pixel Agents** (`pixel-agents-hq/pixel-agents`, formerly `pablodelucca/pixel-agents`) [S1] | One pixel character per Claude Code terminal. Characters walk to desks, type while editing, read while searching, and show a speech bubble or chime when waiting for permission or input. Includes a layout editor, character wardrobe, usage and context "health bars", and sub-agents as separate characters | Hooks mode (default): a hook script sends authenticated events to the running Pixel Agents servers, which are discovered under `~/.pixel-agents/servers/`. Heuristic fallback: scans `~/.claude/projects/` JSONL. Fastify HTTP/WS server, with an AsyncAPI 3.0 contract in `core/` (CONTRIBUTING.md) | MIT | Copy the activity→animation mapping (Edit=type, Read/Grep=read, permission=alert). Keep a transcript fallback. Its roadmap lists Codex and Gemini as "planned", which leaves a gap Hakoniwa can fill |
| **disler/claude-code-hooks-multi-agent-observability** [S2] | Live web timeline of hook events across many agents, with filters, a chat-transcript modal, and a pulse chart | `Claude → hook scripts (uv/Python) → HTTP POST → Bun server → SQLite → WebSocket → Vue` (README). Covers 12 hook events | No LICENSE file found at repo root (unverified) | A ready-made event envelope (`source_app`, `session_id`, `hook_event_type`, payload). Storing events in SQLite makes replay straightforward |
| **claude-squad** [S3] | TUI that manages several Claude Code, Codex, and Gemini instances | Each agent runs in a tmux session with its own git worktree. Agents are driven through the terminal, not through structured events | AGPL-3.0 | Worktree-per-agent already matches Hakoniwa's `.worktrees/mina-impl` concept. Watch the license if you borrow code |
| **Crystal → Nimbalyst** [S4] | Multi-session desktop manager. Crystal was deprecated in Feb 2026 | Worktree isolation. Nimbalyst internals not reviewed | Crystal: MIT | Multi-session plus review-before-merge is now table stakes |
| **OpenHands "Agent Canvas"** [S5] | Self-hosted control center that runs OpenHands, Claude Code, Codex, Gemini, and "any ACP-compatible agent" on local, Docker, or VM backends | ACP for third-party agents | MIT | Shows that ACP is becoming the way to drive several agent CLIs from one client |
| **AI Town** (a16z) [S6] | 2D tile town (PixiJS) where LLM characters live and chat | Its own simulation engine on Convex. Not connected to external agents | MIT | Ideas for movement, idle behaviour, and conversation bubbles. Not an integration model |
| **Generative Agents / Smallville** (Stanford) [S7] | Sim town plus a replay front end for stored runs | Own simulation (`reverie` backend + Django front end). Replays saved runs | Apache-2.0 | "Replay a saved run" is a strong feature for an audit log |
| **ChatDev** [S8] | 1.0: a "virtual software company" (CEO, CTO, Programmer, Reviewer) with a visualizer, online log mode, and replay. 2.0 (DevAll): zero-code multi-agent workflows | Own orchestration. Its log or replay files feed the visualizer | Apache-2.0 | A role/seminar metaphor that maps to stations. It already has a human-reviewer mode |
| **MetaGPT** [S9] | PM, architect, and engineer roles following SOPs (`Code = SOP(Team)`) | Own framework | MIT | Treat pipelines as SOPs. This generalizes to business departments |
| **CrewAI** [S10] | Crews (role-based agents) and Flows. The commercial AMP Control Plane adds tracing and observability | Python SDK events. Control plane is SaaS | MIT (framework) | Role/goal/backstory templates suit department presets |
| **AutoGen Studio** [S10b] | No-code GUI for multi-agent workflows | AutoGen runtime. **The AutoGen repo is archived.** Microsoft points to Microsoft Agent Framework | CC-BY-4.0 docs / MIT code (unverified per file) | Do not build on AutoGen |
| **LangGraph Studio** [S10c] | Graph and trace visualizer for LangGraph | The LangGraph README now points to LangSmith for visual debugging. The old `langchain-ai/langgraph-studio` README returned 404 | n/a | A graph view of stages fits the pipeline panel |
| **AgentOps** [S10d] | Session replays and event graphs | Python SDK (`agentops.init()`), cloud dashboard | MIT | Session-replay UX plus cost per session |
| **Langfuse** [S10e] | Traces, sessions, evals, prompt management | SDKs plus an OTLP endpoint ("Built on OpenTelemetry") | MIT core, with separately licensed `ee` parts | Claude Code and Gemini CLI both export OTel, so Hakoniwa could later accept OTLP as well |

## B. Feature recommendations

Each item names the existing code it extends: `IsometricAgent` / `station` / `walk_to_station` in `src/studio_renderer.rs`; `PipelineStage`, `ApprovalRequest`, `logs`, and `submit_command` in `src/app.rs`; the event loop in `src/main.rs`.

### Now (software development, the next few weeks)

1. **Event bus and session→character binding.** Add an `AgentEvent` enum and a `tokio::sync::mpsc` channel. Drain it with `try_recv` in the 33 ms loop in `main.rs`, next to `app.on_tick()`. Map each `session_id` to a character slot (Sora, Mina, Ren, then generated characters). `App::new()` keeps the current simulated data as a "demo" source.
2. **Tool→station mapping.** This makes the office reflect what the agent is actually doing. For example: `Edit|Write|MultiEdit` / Gemini `write_file|replace` → DevDesk (`AnimState::Work`); `Read|Grep|Glob|WebSearch` → Whiteboard; `Bash` running tests or builds → ServerRack; `PermissionRequest` → ApprovalGate (`is_alert = true`); `Stop` or `idle_prompt` → Lounge. Keep this in a config table, not in `match` arms, so the business templates can reuse it.
3. **Real approval gate.** Change `App.approval: Option<ApprovalRequest>` into a queue (`VecDeque`) of requests. Each request carries `agent`, `tool`, a summary of `tool_input`, `cwd`/branch, and a `oneshot::Sender<Decision>`. Y/N resolves the head of the queue. Add `A` for "always allow", which maps to Claude's `permission_suggestions` or ACP's `allow_always`. Show the count of pending requests.
4. **Pipeline driven by events.** Advance `PipelineStage` from real signals instead of hard-coding it. For example, a `/to-spec` or `/tdd` slash-command `UserPromptSubmit` marks a stage Active; `Stop` marks it Done; a failed test (`PostToolUseFailure`) marks it red. Add a `Failed` variant to `StageStatus`.
5. **Meters.** Show cost, tokens, and context per agent in the roster. Claude stream-json `result` carries `total_cost_usd`. Gemini's `result` event carries per-model token usage. Claude OTel exposes `claude_code.cost.usage` and `claude_code.token.usage`. [S12, S13, S20]
6. **Activity log v2.** The log currently keeps 8 lines and drops the rest (`logs.remove(0)`). Write every event as JSONL to `~/.hakoniwa/events/<date>.jsonl` and render a scrollable tail.

### Next (multi-agent and Gemini parity, 1–2 months)

7. **ACP driver.** Slash commands such as `/tdd` spawn or prompt a real agent at a station, so Hakoniwa launches work instead of only watching it (see C).
8. **Worktree per character.** Each driven agent gets `.worktrees/<name>-<stage>`, as claude-squad and Crystal do. The Sign-Off Gate shows `git diff --stat` before merge.
9. **Replay mode.** Play back a JSONL event log through the same renderer, like Smallville and ChatDev replays. This is useful for demos and post-mortems.
10. **Speech bubbles.** Show the last assistant text (Claude `Stop.last_assistant_message`, ACP `agent_message_chunk`) above the character for N seconds.
11. **Optional OTLP receiver.** Accept OTLP/HTTP logs from both CLIs for richer metrics with no hooks installed. [S20, S21]

### Later (general office and business work)

12. **Office templates as data.** Use `office.toml` to define stations (name, coordinates, sprite), roles, tool→station rules, and pipelines. Ship presets: *Engineering* (the current one), *Sales* (CRM desk, Inbox, Call booth, Proposal → Review → Send), *Finance* (Ledger, Approvals, Close checklist), *HR* (Recruiting board, Policy library), and *Support* (Ticket queue, Knowledge base, Escalation gate). `station_coords` becomes data-driven.
13. **MCP connectors.** Agents already call MCP servers for documents, email, calendar, and CRM. Hakoniwa only needs to classify `mcp__<server>__<tool>` names (they appear in hook `tool_name`, and Gemini adds `toolCall._meta['gemini-cli'].mcp.server_name` in ACP permission requests [S16]) and map them to stations such as "Mailroom" or "Calendar wall".
14. **Policy-based human-in-the-loop.** Rules such as "anything that sends email, moves money, or pushes to main goes to the Sign-Off Gate; reads are auto-approved". Allow a two-person sign-off for finance.
15. **Task board.** A kanban panel where tasks (from a file, GitHub issues, or an MCP-backed tracker) are assigned to characters. Claude's `TaskCreated` and `TaskCompleted` hook events can feed it directly. [S11]
16. **Audit export and budgets.** Signed and exported logs, budget limits per department (Claude `--max-budget-usd` [S12]), and a daily summary.

## C. Connecting Claude and Gemini running locally

### Options compared

| Option | Effort | Event fidelity | Can drive Y/N approvals? | Claude | Gemini |
|---|---|---|---|---|---|
| **Hooks → local endpoint** | Low. One endpoint plus a settings snippet | High for tool lifecycle (pre/post tool, prompt, stop, subagent, notification). No token streaming | **Claude: yes**, via a blocking `PermissionRequest` hook (`decision.behavior` allow/deny), or by denying in `PreToolUse`. **Gemini: partly.** A `BeforeTool` hook can block or deny, but `Notification(ToolPermission)` cannot grant | Native `http` hook type [S11] | `command` hooks only [S14] |
| **Headless stream-json child process** | Low–medium. Two parsers | High (messages, tool_use, tool_result, result with usage/cost). Only for runs Hakoniwa starts | Claude: through `--permission-prompt-tool` (MCP) or a hook. With nothing approving, `-p` denies by default (Manual mode, v2.1.302+). Gemini: `--approval-mode` only; interactive approval unverified | `claude -p --output-format stream-json --verbose [--input-format stream-json]` [S12] | `gemini -p … --output-format stream-json` (`init`, `message`, `tool_use`, `tool_result`, `error`, `result`) [S13] |
| **ACP client** | Medium. Rust crate, JSON-RPC over stdio | High and uniform: `session/update` carries `agent_message_chunk`, `tool_call`, `tool_call_update`, `plan`, `usage_update`, … | **Yes, first-class.** `session/request_permission` with options `allow_once/allow_always/reject_once/reject_always` | Through the `claude-agent-acp` adapter (npm or standalone binary) [S18] | `gemini --acp` [S16] |
| **Claude Agent SDK** (TS/Python) | Medium–high. Needs a Node or Python sidecar | Highest for Claude (`canUseTool` callback) | Yes | Yes [S22] | No |
| **OpenTelemetry** | Medium. OTLP receiver | Metrics and events. Good for cost and tokens, weak for live "where is the agent" | No | `CLAUDE_CODE_ENABLE_TELEMETRY=1`, OTLP/console exporters; traces in beta [S20] | `telemetry.target/otlpEndpoint/outfile` [S21] |
| **Transcript tailing** | Low | Medium. Inferred state, some lag | No | `~/.claude/projects/<project>/*.jsonl` [S1, S12] | `~/.gemini/tmp/<project_hash>/chats/` [S23] |
| **Hakoniwa as MCP server** (`rmcp`) | Medium | Only what the agent chooses to report (`report_status` tool). Depends on the model calling it | Only as Claude's `--permission-prompt-tool` | Yes | Yes |

### Recommended path

**Phase 1 (easy, observe and approve existing sessions): a hook ingest server inside Hakoniwa.**

- Spawn a tokio task in `main.rs` that serves `POST /v1/events/{agent}` on `127.0.0.1:47800`. Use axum or a hand-rolled hyper server. Require a per-run token header, as Pixel Agents does. [S1]
- Most events: return `{}` at once and push `AgentEvent` into the mpsc channel.
- `PermissionRequest` (Claude): push an `ApprovalRequest` holding a `oneshot::Sender`, `await` the user's Y/N (up to about 590 s), then reply with the decision JSON. If Hakoniwa is not running, the HTTP call fails. Claude treats that as a non-blocking error, and the normal terminal prompt appears.

Claude Code (`~/.claude/settings.json`, or the project `.claude/settings.local.json`):

```json
{
  "hooks": {
    "PreToolUse":        [{ "matcher": "*", "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "headers": {"X-Hakoniwa-Token": "$HAKONIWA_TOKEN"}, "allowedEnvVars": ["HAKONIWA_TOKEN"], "timeout": 5 }] }],
    "PostToolUse":       [{ "matcher": "*", "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "timeout": 5 }] }],
    "PermissionRequest": [{ "matcher": "*", "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "timeout": 600 }] }],
    "Notification":      [{ "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "timeout": 5 }] }],
    "Stop":              [{ "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "timeout": 5 }] }],
    "SubagentStop":      [{ "hooks": [{ "type": "http", "url": "http://127.0.0.1:47800/v1/events/claude", "timeout": 5 }] }]
  }
}
```

The response for a TUI decision has the form `{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}`. Use `"deny"` to reject. [S11] Add `SessionStart`, `UserPromptSubmit`, and `TaskCreated` in the same way.

Gemini CLI (`~/.gemini/settings.json`). Hooks must print only JSON to stdout. [S14]

```json
{
  "hooks": {
    "BeforeTool":   [{ "matcher": ".*", "hooks": [{ "type": "command", "command": "hakoniwa emit gemini", "timeout": 5000 }] }],
    "AfterTool":    [{ "matcher": ".*", "hooks": [{ "type": "command", "command": "hakoniwa emit gemini", "timeout": 5000 }] }],
    "Notification": [{ "hooks": [{ "type": "command", "command": "hakoniwa emit gemini" }] }],
    "AfterAgent":   [{ "hooks": [{ "type": "command", "command": "hakoniwa emit gemini" }] }]
  }
}
```

`hakoniwa emit <agent>` is a subcommand of the same binary. It reads stdin, POSTs it to the endpoint, prints the response (or `{}` on error), and exits 0. It must never block the agent when Hakoniwa is down. A `BeforeTool` hook *could* wait for Y/N and return `{"decision":"deny"}`, but it fires for every tool, so it should do so only for a configurable set of dangerous tools (for example `run_shell_command|write_file`).

**Phase 2 (Hakoniwa launches and drives agents): ACP client.**

```rust
// Cargo.toml: agent-client-protocol = "5"   (check MSRV/edition against this crate first)
// One task per character; events flow into the same mpsc as Phase 1.
let agent = AcpAgent::from_str("gemini --acp")?;            // or "claude-agent-acp"
agent_client_protocol::Client.v1()
    .on_receive_notification(move |n: SessionNotification, _| {
        let tx = tx.clone();
        async move { tx.send(AgentEvent::from_acp(char_id, n.update)).await.ok(); Ok(()) }
    }, agent_client_protocol::on_receive_notification!())
    .on_receive_request(move |req: RequestPermissionRequest, responder, _| {
        let tx = tx2.clone();
        async move {
            let (dtx, drx) = tokio::sync::oneshot::channel();
            tx.send(AgentEvent::Approval { char_id, req: req.clone(), reply: dtx }).await.ok();
            // TUI Y/N/A -> pick option by kind: AllowOnce / RejectOnce / AllowAlways
            let outcome = match drx.await {
                Ok(kind) => pick_option(&req.options, kind),       // -> Selected(option_id)
                Err(_)   => RequestPermissionOutcome::Cancelled,
            };
            responder.respond(RequestPermissionResponse::new(outcome))
        }
    }, agent_client_protocol::on_receive_request!())
    .connect_with(agent, |conn| async move {
        conn.send_request(InitializeRequest::new(ProtocolVersion::V1)).block_task().await?;
        let s = conn.send_request(NewSessionRequest::new(worktree_path)).block_task().await?;
        conn.send_request(PromptRequest::new(s.session_id, vec![text("/tdd ...")])).block_task().await?;
        Ok(())
    }).await?;
```

This is adapted from the crate's `examples/yolo_one_shot_client.rs`. [S17] The handler shapes (`on_receive_notification!`, `connect_with`, `block_task`) come from v5.x and may change.

**Mapping the Y/N gate to each agent's permission mechanism**

| TUI key | Claude hook (`PermissionRequest`) | ACP (`session/request_permission`) | Gemini hook (`BeforeTool`) |
|---|---|---|---|
| `Y` | `decision.behavior = "allow"` | option of kind `allow_once` | exit 0, `{}` (or `{"decision":"allow"}`) |
| `N` | `decision.behavior = "deny"` (with message) | `reject_once` | `{"decision":"deny","reason":…}` |
| `A` (new) | `allow` plus `updatedPermissions` from `permission_suggestions` | `allow_always` | n/a (edit policy) |
| timeout or quit | no response, so the native prompt is used | `Cancelled` | `{}`, so the native flow is used |

## Open questions

- Should Hakoniwa only *observe* the user's own terminal sessions (Phase 1), or also *own* the agent processes (Phase 2, ACP)? This decides whether worktrees and prompts live in Hakoniwa.
- Unverified: how Gemini CLI headless (`-p`) behaves when a tool needs approval under `--approval-mode default`. Test this before relying on stream-json for Gemini.
- Check the `agent-client-protocol` 5.x MSRV and its tokio and async-closure requirements against this crate (edition 2021).
- Security: hooks in `.claude/settings.json` run for any session, including `claude -p` runs in untrusted folders. [S12] Keep the endpoint on loopback with a token, and decide whether hooks go in user or project scope.
- Is Pixel Agents' AsyncAPI event contract (`core/`) worth adopting, so that hook scripts are interchangeable between the two projects? [S1]
- Art licensing for business-office sprite packs. Pixel Agents credits the JIK-A-4 Metro City pack; its licence terms are unverified.

## Sources

- [S1] Pixel Agents README and CONTRIBUTING: https://github.com/pixel-agents-hq/pixel-agents (README.md "How It Works", CONTRIBUTING.md architecture table), LICENSE (MIT)
- [S2] https://github.com/disler/claude-code-hooks-multi-agent-observability (README.md)
- [S3] https://github.com/smtg-ai/claude-squad (README.md "How It Works", LICENSE.md AGPL-3.0)
- [S4] https://github.com/stravu/crystal (README.md, "Deprecated: February 2026"; LICENSE MIT)
- [S5] https://github.com/All-Hands-AI/OpenHands (README.md "Agent Canvas", ACP agents; LICENSE MIT)
- [S6] https://github.com/a16z-infra/ai-town (README.md, LICENSE MIT)
- [S7] https://github.com/joonspk-research/generative_agents (README.md, LICENSE Apache-2.0); paper https://arxiv.org/abs/2304.03442
- [S8] https://github.com/OpenBMB/ChatDev (README.md, LICENSE Apache-2.0)
- [S9] https://github.com/FoundationAgents/MetaGPT (README.md, LICENSE MIT)
- [S10] https://github.com/crewAIInc/crewAI (README.md, LICENSE MIT)
- [S10b] https://github.com/microsoft/autogen (README.md archive notice, AutoGen Studio section)
- [S10c] https://github.com/langchain-ai/langgraph (README.md, LangSmith pointer); https://github.com/langchain-ai/langgraph-studio README returned 404 on 2026-12-12
- [S10d] https://github.com/AgentOps-AI/agentops (README.md, LICENSE MIT)
- [S10e] https://github.com/langfuse/langfuse (README.md, LICENSE)
- [S11] Claude Code hooks reference: https://code.claude.com/docs/en/hooks (event list, common stdin fields, `type: "http"`, PermissionRequest decision, 600 s default timeout, Notification types)
- [S12] Claude Code headless / programmatic: https://code.claude.com/docs/en/headless (stream-json, `--permission-prompt-tool`, `--permission-prompts`, Manual mode default for `-p` since v2.1.302, `total_cost_usd`, `--resume` with a `.jsonl` path); local `claude --help` (v2.1.346, `--include-hook-events`)
- [S13] Gemini CLI headless: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/headless.md; flags: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/cli-reference.md
- [S14] Gemini CLI hooks: https://github.com/google-gemini/gemini-cli/blob/main/docs/hooks/index.md and docs/hooks/reference.md (only `"command"` type; Notification is observability-only)
- [S15] ACP spec repo: https://github.com/agentclientprotocol/agent-client-protocol (README.md; schema/v1/schema.json methods `session/request_permission`, `session/update`; LICENSE Apache-2.0)
- [S16] Gemini CLI ACP mode: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/acp-mode.md; `--acp` / deprecated `--experimental-acp` in packages/cli/src/config/config.ts
- [S17] ACP Rust SDK: https://github.com/agentclientprotocol/rust-sdk (README.md; src/agent-client-protocol/examples/yolo_one_shot_client.rs); crate https://crates.io/crates/agent-client-protocol (5.9.0, 2026-12-11)
- [S18] Claude ACP adapter: https://github.com/zed-industries/claude-code-acp (now `@agentclientprotocol/claude-agent-acp`, README.md); npm deprecation notice on `@zed-industries/claude-code-acp`
- [S19] MCP Rust SDK: https://github.com/modelcontextprotocol/rust-sdk; https://crates.io/crates/rmcp (3.13.0)
- [S20] Claude Code OpenTelemetry: https://code.claude.com/docs/en/monitoring-usage
- [S21] Gemini CLI telemetry: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/telemetry.md
- [S22] Claude Agent SDK user input / `canUseTool`: https://code.claude.com/docs/en/agent-sdk/user-input (linked from S12; page not fetched directly)
- [S23] Gemini CLI sessions and checkpointing: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/session-management.md, docs/cli/checkpointing.md
