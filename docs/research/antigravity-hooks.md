# Google Antigravity hooks: how `hakoniwa hook` and `connect antigravity` should work

> **Status:** the changes in "What hakoniwa should change" below shipped with issue #22. The open questions are still open.

Research date: 2026-12-13. Versions checked that day: Antigravity CLI (`agy`) changelog up to **1.5.30** (`google-antigravity/antigravity-cli@c41a9ac`), `google-antigravity` Python SDK **0.1.24** on PyPI (bundles the agent engine binary `localharness`), and captured `agy` hook payloads for **1.2.12** and **1.5.9** in Google's `GoogleCloudPlatform/scion` repo. Antigravity ships often, and the hook contract changed several times in 2026. Check again before you build on it.

**Network note.** `antigravity.google` (the official docs, including `/docs/hooks`), `ai.google.dev`, and `discuss.ai.google.dev` were refused by this sandbox's proxy. So the official hooks docs page itself was **not read**. Everything marked VERIFIED below comes from Google-owned GitHub repos (the official CLI changelog and SDK, plus Google-authored integrations), or from strings inside the Google-built engine binary from PyPI. Nothing downloaded was executed.

Labels used below:

- **VERIFIED**: seen in a primary source, cited next to the claim.
- **VERIFIED (impl)**: seen in a Google-owned integration that runs against real `agy` (for example scion's captured fixtures). These are not product docs, but they are Google's own code and recorded payloads.
- **UNVERIFIED**: only secondary sources (search-result snippets, forum posts) or inference.

## TL;DR

- **Yes, mostly. Hakoniwa can support Antigravity through hooks today.** Antigravity (the 2.0 desktop app and the `agy` CLI share one agent engine and one settings store) has native **command hooks** configured in `hooks.json`. They receive a camelCase JSON payload on stdin and reply with JSON on stdout. [S1, S2, S4]
- **Config files.** Workspace hooks go in `<workspace>/.agents/hooks.json` (loaded only for trusted folders). User-global hooks go in `~/.gemini/config/hooks.json`. They are **not** in `.gemini/settings.json`, and **not** in `~/.gemini/antigravity-cli/hooks.json`. The file is **not** Claude-shaped: the top-level keys are named hook *groups*, and each group maps event names to handlers. [S1, S5, S7]
- **Events:** `SessionStart`, `PreInvocation`, `PostInvocation`, `PreToolUse`, `PostToolUse`, `Stop`. That is all. There is **no** `PermissionRequest`, `Notification`, `UserPromptSubmit` (as a native event), or `SessionEnd` hook. [S2, S4, S6]
- **Payload casing is camelCase:** `hookEventName`, `conversationId`, `toolCall.name`, `toolCall.args`, `toolCall.id`, `stepIdx`, `cwd`, `lastUserInput`, `terminationReason`, `fullyIdle`, … Tool *argument* keys are **PascalCase** (`CommandLine`, `Cwd`, `TargetFile`, `AbsolutePath`, `Url`). [S1, S2, S5]
- **Two hakoniwa assumptions are wrong, and one of them is dangerous:**
  1. `{}` is **not** a safe reply to `PreToolUse` on older `agy`. Before **1.5.30**, a `PreToolUse` hook that exited 0 with JSON lacking `decision` (such as `{}`) **denied the tool call**. The safe reply is `{"decision":"allow"}`. [S1]
  2. `hookEventName` only exists from **1.5.4**. Older builds send no event name at all, so the event has to be passed on the command line (for example `--event PreToolUse`). [S1, S5]
- **Approvals are not observable through hooks.** The closest official signals are `tool_confirmation_pending` in the custom `statusLine`/`title` command payloads (CLI only), and `session/request_permission` in `agy acp`. [S1, S3]

## 1. Does Antigravity have hooks?

**Yes. VERIFIED.**

- The Antigravity CLI changelog documents command hooks in `hooks.json` throughout 2026, for example: "Changed user and workspace `PreToolUse` hooks in `hooks.json` to fail open on execution errors …" (1.5.25). It also documents the `/hooks` manager command and plugin-bundled hooks. [S1]
- The CLI and the desktop app run the same engine and share settings: "Both interfaces run on the same core agent engine", and "Preferences and permissions sync bidirectionally" (CLI README). [S3] The 1.0.8 changelog says `/hooks` now writes "the shared `~/.gemini/config/hooks.json`, ensuring hooks remain synchronized between the TUI and the backend". [S1]
- The engine binary that Google ships in the `google-antigravity` wheel contains the hook protobufs `google3/third_party/jetski/hooks_pb` (`HookArgs`, `HookArgsCommon`, `PreToolHookArgs`, `StopHookArgs`, …) and a `hookcaller` package. [S2]

Other official ways to observe the agent (VERIFIED unless marked otherwise):

- **ACP:** `agy acp` speaks Agent Client Protocol, including `session/request_permission` and `tool_call` notifications. [S1]
- **Custom `statusLine` and window `title` commands:** they receive a JSON state payload on stdin with `agent_state` (`initializing|idle|thinking|working|tool_use`), `workspace.current_dir`, `context_window.*`, `conversation_title`, and `tool_confirmation_pending` (1.5.28+). This is CLI only. [S1, S3b]
- **Transcript file:** `transcriptPath` points at `~/.gemini/antigravity-cli/brain/<conversationId>/.system_generated/logs/transcript_full.jsonl`. Google's BigQuery plugin tails it. [S5, S6]
- **In-process SDK hooks** (`google.antigravity.hooks`: `PreToolCallDecideHook`, `PostToolCallHook`, …) exist only for agents you build with the Python SDK. They do not apply to the user's own IDE or CLI sessions. [S8]
- The IDE also has OSC 9;4 "needs attention" terminal progress indicators (1.5.28) and Remote Control "Agent finished" push notifications. [S1]

## 2. Where hooks are configured

| Scope | Path | Status |
|---|---|---|
| Workspace / project | `<workspace>/.agents/hooks.json` | **VERIFIED.** 1.1.1: "workspace-local hooks defined in `<workspace>/.agents/hooks.json`" load after trusting a folder [S1]. scion writes exactly this file [S5] |
| User / global | `~/.gemini/config/hooks.json` | **VERIFIED.** 1.0.8 changelog [S1]. Google's safety-gate installer writes it [S6b] |
| Global, wrong path | `~/.gemini/antigravity-cli/hooks.json` | **VERIFIED (impl).** scion: "The global path (`~/.gemini/antigravity-cli/hooks.json`) loads but never executes" [S5]. Consistent with the 1.0.8 fix [S1] |
| Plugin | `<plugin root>/hooks.json`. `hooks/hooks.json` is **not** read | **VERIFIED** [S1 1.4.3]. Example: Google's BigQuery plugin [S6] |
| `settings.json` | `~/.gemini/antigravity-cli/settings.json` holds other settings (permissions, model, statusLine …), **not** hooks | Hooks-not-loaded-from-settings is **UNVERIFIED** (search snippet of the official docs only). The changelog warns about "a Claude Code-style top-level `"hooks"` key" in plugin validation [S1 1.4.3] |

Workspace hooks load only when the folder is trusted. **VERIFIED** [S1 1.1.1].

**File shape. VERIFIED (impl)** in three Google repos [S5, S6, S6b], and consistent with the binary's `HookHandlerConfig{command, handler, prompt, timeout}` [S2]:

```json
{
  "<group-name>": {
    "enabled": true,
    "SessionStart":   [ { "type": "command", "command": "…", "timeout": 10 } ],
    "PreInvocation":  [ { "type": "command", "command": "…", "timeout": 10 } ],
    "PostInvocation": [ { "type": "command", "command": "…", "timeout": 10 } ],
    "Stop":           [ { "type": "command", "command": "…", "timeout": 10 } ],
    "PreToolUse":  [ { "matcher": ".*", "hooks": [ { "type": "command", "command": "…", "timeout": 10 } ] } ],
    "PostToolUse": [ { "matcher": ".*", "hooks": [ { "type": "command", "command": "…", "timeout": 10 } ] } ]
  }
}
```

- The top level is an object of named groups (`"scion-hooks"`, `"safety-gate"`, `"bigquery-agent-analytics"`). This is not Claude's `{"hooks": {...}}`. `"enabled"` per group is optional; safety-gate sets it [S6b].
- **Non-tool events take a flat list of handlers. Tool events take `{matcher, hooks:[…]}` groups.** [S5, S6]
- **Matcher** is a regular expression on the tool name. The changelog warns about "hook matchers that aren't valid regular expressions and so never match" (1.4.3) [S1]. scion uses `".*"`, and its captured 1.2.12 fixture shows that `".*"` fires [S5]. Google's BigQuery plugin uses `"*"`, which is not a valid RE2 regex. Whether `"*"` is special-cased is **UNVERIFIED**, so use `".*"`. Alternation works, for example `"run_command|write_to_file|…|mcp_.*"` [S6b].
- `timeout` is in seconds (Google samples use 5, 10, and 30). The default is 30 s, which is **UNVERIFIED** (search snippet). `agy plugin import` gives converted hooks a default of 60 s [S1 1.5.5]. On timeout, the whole process group is killed on Linux and macOS [S1 1.5.14].
- Prompt-type hooks also exist (`PromptHook{model, prompt}`) [S2]. They are not needed here.

## 3. Event names and payloads

Delivery: **one JSON object on stdin**, and the hook replies with JSON on stdout. **VERIFIED** [S1, S5, S6]. Field names are proto3 JSON names, so they are camelCase (`json=hookEventName`, `json=conversationId`, `json=toolCall`, …) [S2].

**Common fields** (`HookArgsCommon`, [S2]). Seen in real payloads [S5]:

| Field | Notes |
|---|---|
| `hookEventName` | **Only since 1.5.4** [S1]. The 1.2.12 capture has no native event name: scion injects `hook_event_name` itself with `jq` [S5]. The 1.5.9 capture has both, but `hook_event_name` there is still scion's injection |
| `conversationId` | Session id (UUID). Always present. Use it to identify the session |
| `rootConversationId`, `parentConversationId` | For subagents. `rootConversationId` was fixed for command hooks in 1.5.22 [S1] |
| `cwd` | Since 1.5.4 [S1] |
| `workspacePaths` | Array of workspace roots |
| `transcriptPath`, `artifactDirectoryPath` | Under `~/.gemini/antigravity-cli/brain/<conversationId>/` |
| `modelName` | Display alias, such as `gemini-3.1-pro-low` |
| `lastUserInput` | Since 1.4.7 [S1] |
| `agentName`, `executionId`, `callerContext` | In the proto [S2]. Not seen in captures |

**Per event** (from the binary's `HookArgs` oneof [S2], plus captures [S5] and Google plugin code [S6]):

| Event | When | Extra fields |
|---|---|---|
| `SessionStart` | Session start | none known. Its result can inject steps (`SessionStartHookResult.injectSteps`) [S2] |
| `PreInvocation` | Before **each** model request (several per turn) | `invocationNum` (resets to 0 each turn), `initialNumSteps` |
| `PostInvocation` | After each model request. Not fired when the request errors [S5] | as `PreInvocation`, plus `modelOutput`, `modelThinking` [S2, S6] |
| `PreToolUse` | Before a tool runs | `toolCall {name, args, id}` (`id` since 1.5.4), `stepIdx` |
| `PostToolUse` | After a tool runs | `toolCall`, `stepIdx`, `error` (`""` on success), `result` (since 1.5.22) |
| `Stop` | Turn ends | `terminationReason` (`NO_TOOL_CALL`, `ERROR`, …), `error`, `fullyIdle`, `executionNum`, `finalModelOutput`, `continuationActive` (1.5.6) |

A real `PreToolUse` payload, agy 1.2.12 (scion fixture [S5]; `hook_event_name` was added by scion's jq):

```json
{"artifactDirectoryPath":"/home/scion/.gemini/antigravity-cli/brain/1111…","conversationId":"1111…",
 "hook_event_name":"PreToolUse","modelName":"gemini-3.1-pro-low","stepIdx":2,
 "toolCall":{"name":"run_command","args":{"CommandLine":"cat README.md","Cwd":"/workspace",
   "WaitMsBeforeAsync":3000,"toolAction":"Reading README.md","toolSummary":"Read the README"}},
 "transcriptPath":"…/transcript_full.jsonl","workspacePaths":["/workspace"]}
```

A real `Stop` payload, agy 1.5.9 (native `hookEventName` [S5]):

```json
{"conversationId":"0000…","cwd":"/workspace","hookEventName":"Stop","executionNum":0,"fullyIdle":true,
 "continuationActive":false,"terminationReason":"ERROR","error":"generating and executing: Error 400 …",
 "lastUserInput":"Say hello","modelName":"gemini-3.1-pro-low", "...": "..."}
```

**Tool names and argument keys.** These come from Google's safety-gate code, which runs against `agy` [S6b], from the binary's tool arg schemas [S2], and from the changelog [S1]. Built-in tool names changed over time: older names first, newer names after.

| Kind | Tool names | Arg keys |
|---|---|---|
| Shell | `run_command` | `CommandLine`, `Cwd`, `WaitMsBeforeAsync`, `toolAction`, `toolSummary` (VERIFIED: fixture [S5] + binary schema [S2]) |
| Read / search | `view_file`, `read_file`, `view_file_outline`, `view_code_item`, `grep_search`, `list_dir`, `find_by_name` | `AbsolutePath`, `Path`, `File`, `TargetFile`, `SearchPath`, `DirectoryPath`, `SearchDirectory`. Safety-gate probes all of these [S6b], so the exact key per tool is **UNVERIFIED**. `read_file` takes `StartLine`/`EndLine` [S5 README] |
| Edit | `write_to_file`, `write_file`, `replace_file_content`, `multi_replace_file_content`, `edit_file`, `notebook_edit` | `TargetFile` (also `Path`, `NotebookPath`) [S6b] |
| Web / browser | `read_url_content`, `search_web`, `open_browser_url`, `read_browser_page` | `Url` (binary schema: `json:"Url"`, "URL to read content from" [S2]) |
| Other | `manage_task`, `call_mcp_tool`, `mcp_*`, subagent and workflow tools (`run_workflow`, `/swarm`) | n/a |

## 4. Hook output, exit codes, timeouts, environment

- **`PreToolUse` reply: VERIFIED.** It is `{"decision": "<d>", "reason"?: …, "overwrite"?: …, "permissionOverrides"?: …}`, with `d` ∈ `allow | deny | ask | force_ask | deny_unless_prior_grant`, plus `auto_approve` (seen in the changelog 1.5.7 and in Google's dgem gate [S1, S6c]). The binary's schema says: "'allow' to proceed, 'deny' to block, 'ask' to request user confirmation" [S2]. `allow` keeps the normal permission checks. `auto_approve` skips the prompt [S1 1.5.30, 1.5.7].
  - **Only `{"decision":"allow"}` is a no-op on every version.** Before 1.5.30, JSON without `decision` (`{}`) *denied* the call [S1 1.5.30]. Before 1.5.25, execution errors (missing binary, timeout, invalid JSON) also blocked every matching tool call. Since 1.5.25 they fail open [S1]. Google's own observers always print `{"decision":"allow"}` and exit 0 [S6, S5 `dialect.yaml`].
- **`Stop` reply: VERIFIED.** It is `{"decision": "stop" | "continue" | "block", "reason"?}`. The binary's schema says: "'stop' to allow termination, 'continue' or 'block' to continue execution" [S2]. So in Antigravity `{"decision":"stop"}` is harmless and means "let it finish". That is the opposite of Claude Code's `"block"` semantics. `{}` is also used as the Stop no-op by scion and the BigQuery plugin [S5, S6]. A looping stop hook is capped at 10 consecutive continuations [S1 1.1.9, 1.5.22].
- **Other events:** `{}` is the no-op [S5, S6]. `PreInvocation`/`PostInvocation` can return `terminationBehavior: "terminate"` and `injectSteps` [S1 1.4.11, S2]. `PostToolUse` can return `overwriteResult` [S1 1.5.21]. A failing `PostToolUse` hook no longer marks the tool as failed [S1 1.4.3].
- **Exit code:** exit 0 with JSON on stdout. Since 1.5.25, "safety gates must now exit `0` with `{"decision": "deny"}`", so the decision is carried in JSON, not in the exit code [S1]. Google's samples always exit 0 [S6, S6b].
- **Timeout:** per-handler `timeout` in seconds. Default 30 s is UNVERIFIED (see section 2). Keep the hook fast: the BigQuery plugin targets under 150 ms [S6].
- **Environment:**
  - Plugin hooks get `PLUGIN_ROOT` and `PLUGIN_DATA`, and run with cwd = the plugin folder [S1 1.5.3, 1.5.6]. VERIFIED.
  - For user and workspace hooks, the working directory and environment are **UNVERIFIED**. Rely on payload `cwd`, `workspacePaths`, and `conversationId`, not on the process cwd or env.
  - The binary contains `ANTIGRAVITY_CONVERSATION_ID=%s` and `ANTIGRAVITY_TRAJECTORY_ID=` [S2]. Whether hook processes receive them, or whether they are only for terminal commands, is **UNVERIFIED**.
  - Whether the hook inherits the user's shell environment (for example `HAKONIWA_AGENT_ID`) is **UNVERIFIED**, so don't depend on it. Pass `--agent` on the command line.
  - On Windows, hook commands are run through `cmd.exe` exactly as written [S1 1.5.8].

## 5. Approval, idle, and session-end events

- **Permission / approval request: none.** **VERIFIED by absence** in the engine's `HookArgs` oneof, which holds only SessionStart, PreInvocation, PostInvocation, PreToolUse, PostToolUse, and Stop [S2], and in every Google integration [S5, S6]. Hooks can *cause* a prompt (`ask`, `force_ask`) but are not told when one is shown or answered. Ways to observe approvals:
  - `statusLine`/`title` command payload: `tool_confirmation_pending: true`, which since 1.5.28 also covers subagents [S1]. CLI only.
  - `agy acp`: `session/request_permission`, with `_meta.antigravity.autoReview` [S1].
- **Turn complete / idle:** `Stop`, with `fullyIdle: true` and `terminationReason` (`NO_TOOL_CALL` = normal finish, `ERROR` = failed) [S5].
- **Session end:** no hook. The binary has a `SessionEndRequest` in the SDK's localharness protocol and an `OnSessionEnd` SDK hook, but no command hook for it [S2, S8].
- **New prompt:** there is no `UserPromptSubmit` native event. `PreInvocation` with `invocationNum == 0` marks the start of a turn and carries `lastUserInput` [S1 1.4.7, S5]. Since 1.5.23, `agy plugin validate` accepts `UserPromptSubmit` in Agent Plugins 1.1.0 *portable* `hooks.json` files [S1]. Whether the engine then fires it for user or workspace hooks is **UNVERIFIED**.
- A forum thread title says "Stop and PostToolUse hooks in .agents/hooks.json never fire (Antigravity IDE 1.107.0, Windows)". **UNVERIFIED** (forum, search result only). Note that 1.1.10 fixed `Stop` hooks "sitting unreachable behind the built-ins" in the CLI [S1].

## 6. Relationship to Gemini CLI and VS Code

- **Not a Gemini CLI fork. VERIFIED.** The engine is Go code from Google's internal `google3/third_party/jetski/…` ("cortex", "oneharness") [S2], while Gemini CLI is TypeScript. The hook event names differ: Gemini CLI uses `BeforeTool`/`AfterAgent`; Antigravity uses Claude-style `PreToolUse`/`Stop`.
- **It does share the `~/.gemini/` directory, but not Gemini CLI's files. VERIFIED.**
  - CLI settings and state live in `~/.gemini/antigravity-cli/` (`settings.json`, OAuth token, `brain/`) [S5].
  - Shared app + CLI config lives in `~/.gemini/config/` (`hooks.json`, `config.json`, `mcp_config.json`, `plugins/`, `skills/`, rules) [S1, S5].
  - Rules: `~/.gemini/GEMINI.md`, `~/.gemini/AGENTS.md`, and workspace `GEMINI.md`/`AGENTS.md` are read [S1 1.2.15].
  - The workspace config directory is `.agents/` (`hooks.json`, `skills.json`, `plugins.json`, `agents/`, `rules/`, `workflows/`) [S1, S2].
- **Hooks in `.gemini/settings.json` (Gemini CLI's file): not read.** No source mentions Antigravity reading hooks from it, and the changelog flags a top-level `"hooks"` key as Claude-style and wrong [S1]. A positive statement exists only in a search snippet of the official docs, so this is **UNVERIFIED**.
- It can import Claude Code plugins (`agy plugin import claude`), converting `PreToolUse`/`PostToolUse`/`Stop`/`SessionStart` hooks and mapping tool names (`Bash` → `run_command`) [S1 1.5.5]. Plugin variable syntax `${extensionPath}` from Gemini CLI extensions resolves [S1 1.0.7].
- **VS Code heritage of the desktop app: UNVERIFIED** (not checked; not needed here).

## What hakoniwa should change

### `hakoniwa connect antigravity`

- **Files:**
  - `--local`: `<project>/.agents/hooks.json`. Remind the user that the folder must be trusted in Antigravity.
  - `--global`: `~/.gemini/config/hooks.json`.
  - Never write `.gemini/settings.json` or `~/.gemini/antigravity-cli/hooks.json` for Antigravity.
- **Shape:** own one top-level group key, `"hakoniwa"`. Connect replaces only that key and keeps every other group and key in order. Disconnect deletes that key, and deletes the file if it becomes `{}` and hakoniwa created it. This is simpler than the Claude/Gemini `is_managed` stripping.
- **Entry to write** (`<id>` = the agent id). `--event` is needed because `agy` before 1.5.4 sends no event name:

```json
{
  "hakoniwa": {
    "SessionStart":  [ { "type": "command", "command": "hakoniwa hook --harness antigravity --agent <id> --event SessionStart",  "timeout": 10 } ],
    "PreInvocation": [ { "type": "command", "command": "hakoniwa hook --harness antigravity --agent <id> --event PreInvocation", "timeout": 10 } ],
    "PreToolUse": [ { "matcher": ".*", "hooks": [
      { "type": "command", "command": "hakoniwa hook --harness antigravity --agent <id> --event PreToolUse", "timeout": 10 } ] } ],
    "Stop":          [ { "type": "command", "command": "hakoniwa hook --harness antigravity --agent <id> --event Stop", "timeout": 10 } ]
  }
}
```

- **Events:** `PreToolUse`, `Stop`, and `PreInvocation` cover the stations. `SessionStart` is optional (spawn or seat the character). Skip `PostToolUse` and `PostInvocation`: they add a process spawn per tool or model call for no station change. `PreInvocation` already fires once per model call, which is acceptable at a 10 s timeout and a fast binary. Drop it if latency shows.
- Remove the "antigravity is not supported yet" error in `src/connect.rs`, and add `antigravity` to `all`.

### `src/hook.rs` payload → station mapping

1. **Reply per event (must fix).** For Antigravity `PreToolUse`, print `{"decision":"allow"}`, including on every error and fail-open path. Print `{}` for everything else. Today `run_hook` returns `{}` on all paths, which **denies the tool call on agy < 1.5.30**. Because `--harness auto` may not know the harness when parsing fails, have `connect antigravity` always pass `--harness antigravity`, and pick the reply from the harness plus the `--event` value, not from the payload.
2. **Event name.** Read `--event` first, then `hookEventName`, then `hook_event_name`. Older `agy` payloads carry no event name, so the current "no hook_event_name" error drops every event.
3. **Detection.** Treat `conversationId` (always present), `hookEventName`, or `toolCall` as Antigravity. Today a pre-1.5.4 `Stop` or `PreInvocation` payload has neither of the latter two and is misread as Claude.
4. **Event mapping:**
   - `PreToolUse` → existing `tool_event(toolCall.name, toolCall.args)`. This is correct as is.
   - `Stop` → Lounge, "Turn complete". When `terminationReason == "ERROR"` or `error` is non-empty, log "Turn failed" (optionally `alert`).
   - `PreInvocation` with `invocationNum == 0` → Whiteboard, "Reading a new prompt" (this replaces `UserPromptSubmit`). Ignore other `invocationNum` values, or show "Thinking".
   - `SessionStart` → Lounge, "Session started".
   - There is no `PermissionRequest`/`Notification`/`SessionEnd` mapping for Antigravity. Document that the ApprovalGate is not driven by Antigravity hooks.
5. **Arg keys.**
   - Add `Path`, `File`, `SearchPath`, `SearchDirectory`, and `NotebookPath` to `file_arg`. `TargetFile`, `AbsolutePath`, and `DirectoryPath` are already there; keys are case-sensitive, and lowercase `path` does not match `Path`.
   - `command_arg` already reads `CommandLine`. Optionally prefer `toolSummary`/`toolAction` (for example "Read the README") for the log line.
6. **Tool lists.**
   - Add `open_browser_url`, `read_browser_page`, and `view_file_outline` to READ_TOOLS. Add `notebook_edit` to EDIT_TOOLS.
   - Treat `call_mcp_tool` and `mcp_*` as unknown (DevDesk default) until MCP stations exist.
   - `search_web`, `read_url_content`, `view_file`, `grep_search`, `list_dir`, `find_by_name`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`, `write_file`, `edit_file`, and `run_command` are already present.
7. **Session identity.** Use `conversationId`, plus `rootConversationId` for subagents, if hakoniwa ever maps sessions to characters.
8. **Fix the comment and test** that say Antigravity's `{"decision":"stop"}` could keep the agent running. In Antigravity, `stop` means "allow termination". The current `{}` on Stop is still fine.
9. **Test fixtures.** Use the scion fixtures [S5] as test input: they are real, scrubbed payloads (1.2.12 without a native event name, 1.5.9 with `hookEventName`).

## Open questions / unverified

- The official hooks page (`antigravity.google/docs/hooks`, also `/docs/ide/hooks` and the `ai.google.dev` "agent hooks" page) was blocked here. Reading it would settle several points: the default timeout, whether `"*"` is a valid matcher, the env vars hooks receive, whether hooks in `settings.json` are ignored, and the exact args per read tool.
- Whether the **desktop app** (version 1.107.x) fires user and workspace `Stop`/`PostToolUse` hooks reliably. A forum report says no on Windows (UNVERIFIED).
- Whether `ANTIGRAVITY_CONVERSATION_ID` and the user's environment reach hook processes.
- Whether `UserPromptSubmit` from Agent Plugins 1.1.0 portable `hooks.json` fires natively (since 1.5.23).
- The exact argument keys of the newer `read_file`/`edit_file`/`write_file` tools. Safety-gate probes several keys, which suggests they vary by version.
- The minimum `agy` version to support. Recommendation: support ≥ 1.2 via `--event` and `{"decision":"allow"}`. Hooks before 1.1.1 (workspace load) and 1.1.10 (Stop reachable) are unreliable anyway.

## Sources

Commit-pinned GitHub paths were fetched through `raw.githubusercontent.com` on 2026-12-13.

- **[S1]** Antigravity CLI changelog (official, Google org `google-antigravity`), versions 1.0.0–1.5.30: https://github.com/google-antigravity/antigravity-cli/blob/c41a9ac00a3e6f59dac39b694747df65e415c404/CHANGELOG.md. Key entries are 1.5.30 (decision-less `PreToolUse` used to deny), 1.5.25 (fail-open), 1.5.22 (`rootConversationId`, `result`), 1.5.21 (`overwriteResult`), 1.5.14 (process-group kill), 1.5.7 (`auto_approve`), 1.5.6 (`continuationActive`, plugin cwd), 1.5.5 (plugin import), 1.5.4 (`hookEventName`, `cwd`, `toolCall.id`), 1.5.3 (`PLUGIN_ROOT`/`PLUGIN_DATA`), 1.4.11 (`terminationBehavior`), 1.4.7 (`lastUserInput`), 1.4.3 (plugin validate: regex matchers, no `hooks/hooks.json`, no top-level `"hooks"`), 1.1.10/1.1.9 (Stop ordering and loop cap), 1.1.1 (`.agents/hooks.json` after trust), and 1.0.8 (`~/.gemini/config/hooks.json`).
- **[S2]** `google-antigravity` 0.1.24 wheel (PyPI, author Google LLC), `google/antigravity/bin/localharness`, inspected with `strings` only, never executed: https://pypi.org/project/google-antigravity/0.1.24/. It contains the proto getters for `hooks_pb.HookArgs*`, `PreToolHookResult`, and `StopHookResult`; the proto JSON tags (`json=hookEventName`, …); and the decision JSON schemas.
- **[S3]** Antigravity CLI README: https://github.com/google-antigravity/antigravity-cli/blob/c41a9ac00a3e6f59dac39b694747df65e415c404/README.md. **[S3b]** statusLine/title examples: https://github.com/google-antigravity/antigravity-cli/tree/c41a9ac00a3e6f59dac39b694747df65e415c404/examples (`title/title.sh`: `agent_state` values).
- **[S4]** Official docs, not reachable here: https://antigravity.google/docs/hooks (seen only as search-result titles and snippets, so UNVERIFIED).
- **[S5]** GoogleCloudPlatform/scion @ `c7dcb3af21eb4baa9fb99bc874eea1663950b219`:
  - `harnesses/antigravity/provision.py` (`_generate_hooks_json`)
  - `harnesses/antigravity/dialect.yaml`
  - `harnesses/antigravity/README.md`
  - `pkg/sciontool/hooks/dialects/testdata/antigravity/{README.md,hook-payloads-1.2.12.jsonl,api-error-400-1.5.9.jsonl}` (real captured payloads)

  Browse: https://github.com/GoogleCloudPlatform/scion/tree/c7dcb3af21eb4baa9fb99bc874eea1663950b219/harnesses/antigravity
- **[S6]** GoogleCloudPlatform/BigQuery-Agent-Analytics-Plugins @ `1aab016f1a42c61be4390400c0140cd97cb66790`, `plugins/antigravity/{hooks.json,plugin.json,README.md,scripts/hook_entrypoint.py}`: https://github.com/GoogleCloudPlatform/BigQuery-Agent-Analytics-Plugins/tree/1aab016f1a42c61be4390400c0140cd97cb66790/plugins/antigravity
- **[S6b]** GoogleCloudPlatform/devrel-demos @ `24f5a1e457caf5beb53eaa77baadbf980c3d88a6`, `agents/safety-gate/{README.md,ARCHITECTURE.md,cli_install.py,safety_gate.py}`. Also `agents/newsroom-harness/glowworm/hooks_cli.py` (Stop `decision: stop|continue`).
- **[S6c]** GoogleCloudPlatform/dgem @ `5748c71ed0656f4a490e1354cf8a8136fb0e0d03`, `examples/agy-safety-gate/dgem_gate.py` (`auto_approve|ask|deny`; hooks.json paths).
- **[S7]** As S5, `provision.py` lines ~535–536 (global CLI path not executed).
- **[S8]** google-antigravity/antigravity-sdk-python @ `97c5c53d0741c601ea8c2401497cad3b5ee8dc98`, `google/antigravity/hooks/README.md` (SDK in-process hooks; different system).
- Secondary, not relied on: the discuss.ai.google.dev thread "Stop and PostToolUse hooks in .agents/hooks.json never fire (Antigravity IDE 1.107.0, Windows)" (search title only), and a Medium post "A developer's guide to agent hooks in Antigravity CLI" (not read).
