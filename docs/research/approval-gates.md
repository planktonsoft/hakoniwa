# Tool approval gates: how Claude Code, Gemini CLI, and Antigravity cut prompt noise, and what Hakoniwa should change

> **Status:** research report on why `hakoniwa connect --gate` and `hakoniwa run` prompt far more often than expected today, how Claude Code, Gemini CLI, and Google Antigravity balance safety with low approval fatigue, and four modular design proposals for Hakoniwa. Filed as parent spec **#102** with `ready-for-agent` sub-issues **#103**, **#104**, **#105**, and **#106** (and ACP follow-up tracked in **#9**).

Research date: 2026-12-21. Code checked: `planktonsoft/hakoniwa` at **`98e6e9d`**. Local tools checked: Claude Code **`2.1.353`** (`/opt/homebrew/bin/claude --version`, `/opt/homebrew/bin/claude --help`), Google Antigravity CLI **`1.6.1`** (`/opt/homebrew/bin/agy --version`, `/opt/homebrew/bin/agy --help`, `/opt/homebrew/bin/agy acp --help`, `/opt/homebrew/bin/agy changelog`), and Antigravity's bundled customization docs (`~/.gemini/antigravity/builtin/skills/agy-customizations/docs/hooks.md`, `~/.gemini/antigravity/builtin/skills/antigravity_guide/`). Gemini CLI (`gemini`) was not installed on this machine; its behaviour was checked against official documentation on `geminicli.com/docs/` and source/issues on `google-gemini/gemini-cli`. Official online docs checked: `code.claude.com/docs/en/{permissions,hooks,sandboxing}`, `geminicli.com/docs/{hooks,cli,core}`, `github.com/google-gemini/gemini-cli`, and `antigravity.google/docs/{permissions,sandbox,hooks,cli/reference}`.

**Network note.** All local inspection commands ran inside the terminal sandbox (`BypassSandbox: false`) without direct network access. Official web documentation on `code.claude.com`, `geminicli.com`, `github.com/google-gemini/gemini-cli`, and `antigravity.google` was queried through `search_web` scoped with `site:` / domain filters against primary first-party documentation and cross-checked against the locally installed `claude` (`2.1.353`) and `agy` (`1.6.1`) binaries, `agy changelog`, and Hakoniwa's earlier primary-source capture in `docs/research/antigravity-hooks.md`. Third-party blog posts were excluded.

Labels used below:

- **VERIFIED**: confirmed directly in this repo at `98e6e9d`, in local first-party CLI binaries/changelogs/bundled docs (`claude 2.1.353`, `agy 1.6.1`), or in official vendor documentation (`code.claude.com`, `geminicli.com`, `google-gemini/gemini-cli`, `antigravity.google`), cited next to the claim.
- **UNVERIFIED**: behaviour inferred or only partially visible without executing a live Gemini CLI binary locally.
- **PROPOSAL**: a recommended design change for Hakoniwa, aligned with its pure-core / Unix-philosophy architecture.

## TL;DR

- **Hakoniwa gates at two incompatible layers (`98e6e9d`).** For Claude Code and Codex, `--gate` hooks `PermissionRequest`, which fires **only after** the harness's own permission mode, allow rules, read-only shell parser, and OS sandbox have decided a human must be asked (`src/connect.rs:64-70`, `:230-237`). For Antigravity (`PreToolUse`), Gemini CLI (`BeforeTool`), and OpenCode (`tool.execute.before`), Hakoniwa intercepts **before** the harness's own sandbox and policy engine and prompts on **every** file-editing and shell tool (`changes_things` at `src/hook.rs:369-378`, `:479-481`) — including normal workspace edits, sandboxed commands (`BypassSandbox: false` in Antigravity), and read-only commands (`git status`, `git diff`, `cargo test`). (VERIFIED)
- **Gemini CLI double-prompts.** Gemini's `BeforeTool` hook treats `"{}"` / `{"decision":"allow"}` as "proceed normally", not "skip user confirmation". When a user presses `[Y]` in Hakoniwa, `gate_reply` prints `"{}"` (`src/hook.rs:257`), and Gemini CLI then prompts a **second time** in its own terminal unless `--yolo` or a matching TOML `allow` rule is active (`src/hook.rs:247-250`). (VERIFIED)
- **`[A]` Always Allow is exact-string, RAM-only, and never fed back to the harness.** Shell grants key on `(agent, tool, Some(exact_full_command))` (`src/app.rs:2340-2365`), so allowing `git diff src/a.rs` still prompts on `git diff src/b.rs`. Edit grants key on `(agent, tool, None)` per tool spelling (`Edit` ≠ `Write`) with zero workspace-path or `.env` protection. Grants live only in `App::session_allow` (`src/app.rs:161`), vanish on TUI restart, and `gate::find_decision` (`src/gate.rs:88-100`) drops `WireDecision.always` (`src/events.rs:125-126`) before `hook.rs` sees it — so Hakoniwa never returns Claude Code's `updatedPermissions` (`permission_suggestions`). (VERIFIED)
- **Headless `hakoniwa run` passes no permission or sandbox flags.** Dispatched Claude runs (`claude -p … --settings …`, `src/dispatch.rs:193-222`) default to `manual`/`default` mode unless `.claude/settings.json` sets `defaultMode`, halting `/pipeline` stages on every `Edit` and `cargo test`. Dispatched Gemini runs (`src/dispatch.rs:226-235`) have no gate hook and silently auto-deny every unapproved write or command (`src/dispatch.rs:9-12`). (VERIFIED)
- **How the three harnesses avoid approval fatigue:** all three combine **(1) OS-level terminal sandboxing** (macOS Seatbelt `sandbox-exec`, Linux `bubblewrap`/namespaces, Windows AppContainer) that auto-runs confined commands without prompting, **(2) workspace-scoped auto-edit modes** (`acceptEdits`, `auto_edit`, `accept-edits`/`auto`) with hard carve-outs for sensitive paths (`.env`, `.git`, hook/MCP configs), and **(3) AST/compound-aware shell prefix rules** that split `&&`/`||`/`;`/`|` chains and fall back to exact matching or prompts on substitutions (`$(...)`), redirections, or hijacking env vars (`PATH`, `LD_*`, `GIT_SSH_COMMAND`). (VERIFIED)
- **Top fixes for Hakoniwa (PROPOSAL):**
  1. In Antigravity `PreToolUse`, pass sandboxed `run_command` calls (`BypassSandbox` absent/`false`) and non-sensitive workspace edits straight through with `{"decision":"allow"}` so Antigravity's own OS sandbox runs them silently.
  2. Add a pure policy module (`src/policy.rs`) for workspace-relative edit auto-allow (protecting `.env`/`.git`/config files) and compound-split read-only shell commands, plus a configurable `permission_mode` for `hakoniwa run`.
  3. Upgrade `[A]` Always Allow to safe `(binary, subcommand)` prefixes with compound-command checking, persist rules to `.hakoniwa/allow.toml`, and echo `permission_suggestions` → `updatedPermissions` back to Claude Code.
  4. Move `hakoniwa run` for Antigravity and Gemini CLI onto **ACP** (`agy acp`, `gemini --acp`) and gate `session/request_permission` instead of `BeforeTool`/stream-only mode.

---

## 1. Why Hakoniwa asks to approve too often today (`98e6e9d`)

All findings in this section are **VERIFIED** directly in `planktonsoft/hakoniwa` at commit `98e6e9d`.

### 1.1 Hook-point asymmetry: post-policy (`PermissionRequest`) vs pre-policy (`PreToolUse` / `BeforeTool`)

Hakoniwa connects `--gate` at two fundamentally different points in an agent's tool lifecycle depending on the harness:

1. **Claude Code and Codex — post-policy (`PermissionRequest`):**
   `connect::install_hooks` attaches `--gate` **only** to the `PermissionRequest` event (`src/connect.rs:64-70`, `:83-89`, `:230-237`), and `dispatch::hook_settings` does the same for headless Claude runs (`src/dispatch.rs:177-182`). `PreToolUse` is registered without `--gate` solely to animate avatars across office stations (`src/hook.rs:321`, `:369`). Consequently, Claude Code evaluates its own permission mode, `.claude/settings.json` `allow`/`ask`/`deny` rules, built-in read-only Bash allowlist, working-directory checks, and Seatbelt/bubblewrap sandbox **first**, and invokes `hakoniwa hook --gate` only when Claude itself would have stopped to prompt a human.
2. **Antigravity, Gemini CLI, and OpenCode — pre-policy (`PreToolUse` / `BeforeTool`):**
   None of these three harnesses exposes a `PermissionRequest` command hook (`docs/research/antigravity-hooks.md:27`, `:138`; `src/hook.rs:363-364`). `connect` therefore attaches `--gate` to Antigravity's `PreToolUse` (`src/connect.rs:76-82`, `:150-156`), Gemini CLI's `BeforeTool` (`src/connect.rs:71-75`, `:238-244`), and OpenCode's `tool.execute.before` plugin hook (`src/opencode_plugin.js:60-74`).

Inside `hook::classify`, any `PreToolUse` or `BeforeTool` call from Gemini, Antigravity, or OpenCode produces a gate `ask` whenever `changes_things(t)` is true (`src/hook.rs:365-379`):

```rust
// src/hook.rs:369-378
("PreToolUse" | "BeforeTool", Some(_))
    if matches!(
        gated_harness,
        Harness::Gemini | Harness::Antigravity | Harness::OpenCode
    ) =>
{
    tool.filter(|t| changes_things(t))
        .map(|t| clean_log(&permission_log(t, &input)))
}
```

`changes_things(tool)` returns `true` for every tool mapped to `Station::DevDesk` (`EDIT_TOOLS`, 14 tool names at `src/hook.rs:103-118`) or `Station::ServerRack` (`SHELL_TOOLS`, 9 tool names at `src/hook.rs:121-131`) (`src/hook.rs:467-481`). It inspects **zero** arguments when deciding *whether* to ask:

- **Every workspace file edit prompts**, even when the user runs Antigravity in `auto` or `accept-edits` mode or Gemini CLI in `--approval-mode auto_edit`.
- **Every sandboxed Antigravity command prompts**, even when `toolCall.args.BypassSandbox` is `false` or omitted — the exact case Antigravity's terminal sandbox was designed to auto-run without user approval [S9, S10]. Worse, when the human presses `[Y]` in Hakoniwa, `gate_reply` answers `{"decision":"auto_approve"}` (`src/hook.rs:258`), which tells Antigravity to skip its own permission prompt too (except admin-enforced review [S11 1.5.7]).
- **Every read-only or routine shell command prompts** (`git status`, `git diff`, `git log`, `cargo test`, `ls`, `pwd`), because `run_command`, `run_shell_command`, and `bash` are unconditionally in `SHELL_TOOLS`.

### 1.2 Double-prompting on Gemini CLI

When `--gate` is enabled on Gemini CLI, `gate_reply` translates `Outcome::Approved` to `"{}"` and `Outcome::Rejected` to `{"decision":"deny","reason":"Rejected in the Hakoniwa approval gate"}` (`src/hook.rs:253-261`):

```rust
// src/hook.rs:255-257
(Harness::Gemini | Harness::Antigravity | Harness::OpenCode, Outcome::Rejected) => deny(),
(Harness::Gemini | Harness::OpenCode, _) => "{}".to_string(),
```

As `src/hook.rs:247-250` acknowledges, Gemini CLI's `BeforeTool` contract has no `auto_approve` decision: `"allow"` (or `{}`) merely lets execution continue into Gemini CLI's own confirmation/policy check [S7]. Unless the user launched Gemini with `--yolo` or already has a matching TOML `allow` rule, pressing `[Y]` in Hakoniwa is immediately followed by a **second confirmation prompt** in Gemini CLI's own terminal. Under `--approval-mode auto_edit`, file edits prompt once in Hakoniwa (even though the user asked Gemini *not* to prompt on edits), and shell commands prompt **twice** (once in Hakoniwa, once in Gemini).

### 1.3 `[A]` Always Allow: exact-match strings, unscoped edits, RAM-only lifetime, and dropped `always` flag

Pressing `[A]` in the Hakoniwa TUI calls `App::approve_always` (`src/app.rs:2412-2499`), which builds a key via `App::allow_rule_key` (`src/app.rs:2340-2365`):

```rust
// src/app.rs:29
pub type AllowRule = (String, String, Option<String>); // (agent_lower, tool_lower, exact_command)
```

Four separate limitations compound approval fatigue (and, for edits, create a subtle boundary gap):

1. **Exact full-command matching for shell tools (`src/app.rs:2349-2356`, `src/hook.rs:436-457`).**
   For any tool in `SHELL_TOOLS`, `allow_rule_key` puts the trimmed, multi-line `full_command` string into `AllowRule.2`. Pressing `[A]` on `cargo test hook` does not allow `cargo test gate`; pressing `[A]` on `git diff src/hook.rs` does not allow `git diff src/app.rs`. Every distinct argument string triggers a fresh gate prompt.
2. **Per-tool-name matching for edit tools, with no workspace or sensitive-file boundary (`src/app.rs:2357-2364`).**
   Non-shell tools store `None` in `AllowRule.2`, keying on `(agent, tool_name, None)`. First, each edit tool spelling is gated separately: approving `[A]` on `Edit` still prompts when the same agent calls `Write` or `MultiEdit` (or `replace_file_content` vs `write_to_file` in Antigravity). Second, `hook.rs` never checks *which path* is being edited (`file_arg` at `src/hook.rs:400-419` extracts only `basename` for the 80-char log line). Once a user presses `[A]` on `Write` for `src/lib.rs`, Hakoniwa auto-approves `Write` for **any** path — including `.env`, `.agents/hooks.json`, `.claude/settings.json`, or files outside the repository — whenever Hakoniwa is the sole gate (`auto_approve` on Antigravity, `behavior: "allow"` on Claude).
3. **In-memory, per-agent, single-TUI-run lifetime (`src/app.rs:161`, `:277`, `:2437`).**
   `session_allow: HashSet<AllowRule>` lives exclusively in `App` memory. Quitting and reopening the Hakoniwa TUI loses every `[A]` rule, even while connected agent sessions keep running in adjacent terminals. And because rule keys include `agent.id` (`src/app.rs:2359-2363`), allowing `cargo test` for `mina` still prompts when reviewer `ren` runs the exact same `cargo test`.
4. **`WireDecision.always` is discarded by `gate.rs` and never reaches Claude Code (`src/gate.rs:88-100`).**
   `App::approve_always` sets `always: Some(true)` on every `WireDecision` written to `.hakoniwa/decisions.jsonl` (`src/app.rs:2456`, `:2482`; `src/events.rs:117-127`; `src/main.rs:172`, `:378-380`, `:440-442`). However, `gate::find_decision` deserializes only two fields:

   ```rust
   // src/gate.rs:88-100
   fn find_decision(decisions: &Path, request_id: &str) -> Option<bool> {
       #[derive(serde::Deserialize)]
       struct Answer {
           accepted: bool,
           request_id: Option<String>,
       }
       ...
   ```

   `wait_for_decision` collapses `Some(true)` into `Outcome::Approved` (`src/gate.rs:112`), so `claude_permission_reply` (`src/hook.rs:265-278`) always emits `{"behavior":"allow"}` with **no** `updatedPermissions`. Even though Claude Code passes pre-built `permission_suggestions` on `PermissionRequest` stdin specifically so external UIs can persist "Always allow" rules back into Claude's own engine [S2], Hakoniwa ignores `permission_suggestions` and forces Claude Code to keep spawning hook processes for subsequent calls.

### 1.4 Dispatched headless runs (`hakoniwa run` and `/pipeline` in `src/dispatch.rs`)

When Hakoniwa itself starts agents via `/run` or `/pipeline` (`src/dispatch.rs:1310-1360`), none of the five argument builders passes a permission mode or sandbox flag:

| Harness | Exact invocation in `src/dispatch.rs` | Gate / approval behaviour today |
|---|---|---|
| **Claude Code** | `claude -p --output-format stream-json --verbose --settings <hook_settings>` (`:193-222`) | `--settings` injects `PermissionRequest --gate` (`:167-190`), **no** `--permission-mode` or `--allowedTools`. Unless `.claude/settings.json` changes `defaultMode`, headless Claude runs in `default` (`manual`) mode — every `Edit`, `Write`, and `Bash` (`cargo test`) in a `/pipeline` stage stops at the Hakoniwa gate. |
| **Gemini CLI** | `gemini --output-format stream-json [--model …] [--resume …] --prompt=…` (`:226-235`) | No `--approval-mode` (`auto_edit`/`yolo`), no `--sandbox`, no hooks (`:9-12`). Headless Gemini auto-denies **every** tool call that requires confirmation, and Hakoniwa's gate cannot approve it. |
| **Antigravity** | `agy --output-format stream-json [--model …] [--conversation …] --print=…` (`:239-248`) | No `--mode`, no `--sandbox`, no per-run hooks (`--settings` rejects `"hooks"`, `:13-16`). Since `agy` 1.5.7, `-p` sessions with no saved mode default to `auto` [S11 1.5.7]; escalations never reach Hakoniwa's gate. |
| **Codex CLI** | `codex exec [resume <id>] --json [--model …] [-c model_reasoning_effort=…] <prompt>` (`:251-268`) | Animated from JSONL stream (`:558-580`); no per-run `PermissionRequest` gate flag passed. |
| **OpenCode** | `opencode run --format json [--model …] [--session …] <prompt>` (`:271-282`) | Animated from JSONL stream (`:582-605`); only gated if `hakoniwa connect opencode --gate` was separately installed in `.opencode/plugins/hakoniwa.js`. |

---

## 2. How Claude Code handles approvals

All items below are **VERIFIED** from `claude --help` (`2.1.353`) [S4] and Anthropic's official Claude Code documentation (`code.claude.com/docs/en/permissions`, `hooks`, `sandboxing`) [S1, S2, S3].

### 2.1 Permission modes

Claude Code supports six permission modes selectable via `--permission-mode <mode>` (`claude --help` lists choices `"acceptEdits"`, `"auto"`, `"bypassPermissions"`, `"manual"`, `"dontAsk"`, `"plan"` [S4]), `Shift+Tab` in the TUI, `permissions.defaultMode` in `settings.json`, or `setMode` in hook `updatedPermissions` [S1, S2]:

- **`default` (`manual` on CLI):** Workspace file reads (`Read`, `Grep`, `Glob`) and built-in safe read-only Bash commands inside the working directory run without prompts. File edits, general shell commands, and network fetches prompt on first use [S1].
- **`acceptEdits`:** Automatically approves file edits and standard filesystem commands (`mkdir`, `touch`, `mv`, `cp`, `rm`) scoped to the working directory (and `--add-dir` paths), while still prompting for general shell commands and outside-workspace writes [S1].
- **`plan`:** Read-only exploration and planning mode; blocks source modifications until the plan is approved [S1].
- **`auto`:** Uses a background safety classifier to evaluate shell commands and network calls against the user's request, auto-approving routine actions while blocking or prompting on risky/escalated actions (content-scoped `ask` rules still force a prompt) [S1]. (`claude auto-mode` inspects or resets auto-mode configuration [S4].)
- **`dontAsk`:** Automatically **denies** every action that is not pre-approved by `permissions.allow` / `--allowedTools` or inherently read-only in the workspace; designed for unattended CI/CD runs [S1]. (Similarly, `--permission-prompts <host|none>` in `-p` print mode controls whether unapproved prompts route to the SDK/hook host or are auto-denied [S4].)
- **`bypassPermissions` (`--dangerously-skip-permissions`):** Skips permission prompts (recommended only inside isolated containers/VMs without internet access), though explicit `deny` rules and certain protected-path checks still apply [S1, S4]. (`claude 2.1.353` also adds `--restricted`, which strips command-execution tools unless named by `--tools`, refuses `bypassPermissions`, confines file tools to working directories, and requires human/handler approval for settings, `.git`, and tool-config writes [S4].)

### 2.2 Rule engine, `Tool(specifier)` syntax, and compound shell parsing

Permission rules in `~/.claude/settings.json`, `.claude/settings.json`, `.claude/settings.local.json`, and managed enterprise settings live under `permissions.{allow, ask, deny}` [S1]:

- **Strict evaluation order (`deny` → `ask` → `allow`):** Rules are checked in hard-coded precedence order — `deny` first, `ask` second, `allow` third — and the **first matching rule wins** [S1]. A broad `deny` rule (`Bash(aws *)`) always overrides a narrower `allow` rule (`Bash(aws s3 ls)`).
- **`Tool(specifier)` patterns:**
  - Bare `Tool` or `Tool(*)` matches every call to that tool (putting `Bash` in `deny` removes the tool from context) [S1].
  - `Bash(specifier)` uses glob `*` patterns where word-boundary spaces matter: `Bash(ls *)` matches `ls -la` but not `lsof`, whereas `Bash(ls*)` matches both [S1].
  - Path and domain specifiers scope file and web tools, e.g. `Edit(/src/**)` (project-root relative), `Read(~/.zshrc)`, `WebFetch(domain:github.com)` [S1].
- **Compound shell commands, subshells, and redirections:**
  - Claude Code parses compound Bash expressions across chaining and piping operators (`&&`, `||`, `;`, `|`, `|&`, `&`, and newlines) [S1]. **Every subcommand must independently pass permission checks** (matching an `allow` rule or the built-in safe read-only command list) for the compound command to execute without prompting — so `Bash(git *)` will **not** silently pass `git status && rm -rf /` [S1].
  - `deny` and `ask` rules match subcommands nested inside subshells, command substitutions (`$(...)`), and control-flow bodies (`for`/`while`) [S1].
  - **Untraceable shell constructs** — such as complex subshells or commands that `cd` multiple times so static analysis cannot track the working directory — force a permission prompt [S1].
  - **Redirections and working-directory boundaries:** Output redirections (`>`, `>>`) and file utilities (`cat`, `head`, `tail`, `sed`, `tee`) are checked against path `Read`/`Edit` rules, and built-in read-only commands (`ls`, `cat`, `pwd`, `grep`, `find`, `wc`) auto-run **only** when their targets stay inside the working directory (and `--add-dir` directories) [S1].

### 2.3 OS-level sandboxing (`sandbox.enabled` & `autoAllowBashIfSandboxed`)

Claude Code enforces kernel-level isolation on `Bash` and all child processes using **macOS Seatbelt** (`sandbox-exec`) on macOS and **bubblewrap** (`bwrap` + `socat`) on Linux/WSL2 [S3]:

- **Filesystem & network isolation:** By default, writes are confined to the current working directory and subdirectories (`sandbox.filesystem.allowWrite`), sensitive paths are protected, and network traffic is routed through a proxy enforcing `sandbox.network.allowedDomains` [S3].
- **`sandbox.autoAllowBashIfSandboxed`:** When `"enabled": true` and `"autoAllowBashIfSandboxed": true`, Bash commands that execute within the sandbox boundaries are **automatically approved without permission prompts** [S3]. (Note: in recent Claude Code releases `autoAllowBashIfSandboxed` defaults to `false` until explicitly enabled in `settings.json` or via `/sandbox` [S3].) Explicit `deny` rules, content-scoped `ask` rules (e.g. `Bash(git push *)`), and protected-file guards still trigger blocks or prompts even when `autoAllowBashIfSandboxed` is `true` [S3].
- **Escape hatches:** `sandbox.excludedCommands` lists tools that must always run unsandboxed (subject to normal permission rules), and `sandbox.allowUnsandboxedCommands` (`true` by default; `false` to hard-block escapes) controls whether Claude may request an unsandboxed retry — which then triggers a standard permission prompt (`PermissionRequest`) [S3].

### 2.4 Hooks contract: `PreToolUse` vs `PermissionRequest` (`permission_suggestions` & `updatedPermissions`)

Claude Code separates universal tool interception from prompt delegation [S2]:

- **`PreToolUse`** fires before **every** matching tool call, even one that would auto-run. Its `hookSpecificOutput` can return `permissionDecision: "allow" | "deny" | "ask" | "defer"` and `updatedInput` [S2].
- **`PermissionRequest`** fires **only** when a tool call requires a permission decision (about to show a user prompt, or in headless `-p` mode when a prompt handler is needed) [S2].
  - **Stdin payload:** Alongside `session_id`, `cwd`, `hook_event_name: "PermissionRequest"`, `tool_name`, and `tool_input`, Claude Code passes **`permission_suggestions`** — an array of pre-built permission update objects representing the "don't ask again" choices Claude's own TUI would offer for that exact call (for example, adding a scoped `Bash(...)` allow rule or switching to `acceptEdits`) [S2].
  - **Stdout response:** Beside `decision.behavior: "allow" | "deny"` (and `decision.message` on `"deny"`), an `"allow"` decision accepts **`decision.updatedPermissions`**, an array of permission update mutations supporting `addRules`, `replaceRules`, `removeRules`, `setMode` (with `mode` and `destination`, e.g. `"session"`), `addDirectories`, and `removeDirectories` — including echoing entries straight from incoming `permission_suggestions` [S2]:

    ```json
    {
      "hookSpecificOutput": {
        "hookEventName": "PermissionRequest",
        "decision": {
          "behavior": "allow",
          "updatedPermissions": [
            {
              "type": "setMode",
              "mode": "acceptEdits",
              "destination": "session"
            }
          ]
        }
      }
    }
    ```

---

## 3. How Gemini CLI handles approvals

All items below are **VERIFIED** from official Gemini CLI documentation (`geminicli.com/docs/`) and the `google-gemini/gemini-cli` repository [S5, S6, S7, S8].

### 3.1 Approval modes

Gemini CLI defines four approval modes (`--approval-mode <mode>` or `--yolo`) [S5]:

- **`default`:** Read-only tools auto-run; file modifications and shell commands require confirmation unless allowed by a policy rule [S5].
- **`auto_edit` (`autoEdit`):** Automatically approves file-editing tools (`write_file`, `replace`), while shell commands (`run_shell_command`) still evaluate against `default`/ask rules [S5].
- **`plan`:** Read-only planning mode; write and mutating tools are blocked unless explicitly allowed for plan artifacts [S5].
- **`yolo` (`--yolo`):** Auto-approves tool calls globally via a low-precedence runtime rule, though higher-priority `ask_user` or `deny` TOML rules (such as admin guardrails or `modes = ["yolo"]` rules) still override it [S5].

### 3.2 TOML Policy Engine (`packages/core/src/policy/policy-engine.ts`)

Gemini CLI uses a declarative TOML Policy Engine (`~/.gemini/policies/*.toml`, workspace `.gemini/policies/*.toml`, `--policy <path>`, `policyPaths` in `settings.json`, inspectable via `/policies list`) [S5, S8]:

- **Tiers & priority bands:** Policies load across ordered tiers (built-in defaults → user policies / `auto-saved.toml` → workspace policies → system/admin policies), and each `[[rule]]` carries a numeric `priority` (`0..999` within its tier; higher priority wins, and higher tiers cannot be overridden by lower tiers) [S5, S8].
- **Matchers & decisions:**
  - `toolName`: a tool name (`"run_shell_command"`), list of tools (`["write_file", "replace"]`), or `"*"` [S5].
  - `commandPrefix`: string or list of prefix strings matched against shell commands (`commandPrefix = ["git status", "git diff", "npm test"]`) [S5].
  - `commandRegex` / `argsPattern`: RE2 regular expression matched against the shell command or the canonical JSON serialization of tool arguments [S5].
  - `modes`: optional mode filter (e.g. `modes = ["default", "auto_edit"]`) [S5].
  - `decision`: `"allow"`, `"deny"` (with optional `deny_message`), or `"ask_user"` [S5].

### 3.3 Compound shell parsing & "Always allow" persistence

In `google-gemini/gemini-cli`, shell confirmation and policy evaluation parse compound commands before matching (`splitCommands` / tree-sitter & shell utilities in `packages/core/src/`) [S8]:

- **Sub-command decomposition:** Compound chains joined by `&&`, `||`, `;`, `|`, and subshells are split into individual sub-commands, and **every** sub-command is recursively validated against the Policy Engine — preventing `git status && rm -rf /` from matching `commandPrefix = "git status"` [S8].
- **Redirection & taint guards:** Redirections (`>`, `>>`) are checked explicitly (requiring `allow_redirection = true` on rules that permit redirected output), and commands carrying untrusted/"tainted" flags from external context suppress broad persistent auto-allow options [S8].
- **Persistent "Always allow" (`auto-saved.toml`):** When a user selects "Always allow" in Gemini CLI's confirmation UI, Gemini derives the root/prefix `commandPrefix` for the sub-command(s) and atomically writes a TOML `[[rule]]` into `auto-saved.toml` under the policies directory (`~/.gemini/policies/auto-saved.toml`), so future sessions auto-approve matching calls without prompting [S8].

### 3.4 Sandboxing, `BeforeTool` hooks, and ACP

- **Sandboxing (`-s` / `--sandbox` / `GEMINI_SANDBOX` / `tools.sandbox`):**
  - **macOS Seatbelt (`sandbox-exec`):** Built-in `.sb` profiles (`SEATBELT_PROFILE`), defaulting to `permissive-open` (confines filesystem writes strictly to the project folder, temp dirs, and caches while permitting reads and network), alongside `permissive-proxied`, `restrictive-open`, `restrictive-proxied`, `strict-open`, and `strict-proxied` [S6].
  - **Containers (`docker` / `podman`):** Runs tools inside `ghcr.io/google/gemini-cli:latest` (or a custom image) with the project workspace mounted at the identical host path and optional `sandboxNetworkAccess: false` [S6].
- **`BeforeTool` hook limitations vs ACP (`session/request_permission`):**
  - `BeforeTool` runs synchronously via JSON stdin/stdout (`exit 0` with JSON, or `exit 2` system block) [S7]. Its `decision` accepts `"allow"`, `"deny"` (alias `"block"`), and `"ask"` (in newer `coreToolScheduler` builds to force confirmation even in `yolo` mode) [S7, S8].
  - Crucially, `"allow"` (also the fallback when stdout is `{}`) means **"do not block at the hook layer; proceed normally"** [S7]. Unlike Antigravity's `"auto_approve"`, `BeforeTool` is a security/validation filter rather than a confirmation-UI replacement — which is why `hakoniwa connect gemini --gate` double-prompts on `[Y]`.
  - For external hosts and editors, Gemini CLI implements **Agent Client Protocol** (`gemini --acp` / `--experimental-acp`), delegating user confirmation over stdio JSON-RPC via `session/request_permission` only when the Policy Engine resolves to `ask_user` [S8].

---

## 4. How Google Antigravity (`agy` CLI & App/IDE) handles approvals

All items below are **VERIFIED** from `agy --help` and `agy changelog` (`1.6.1`) [S11], Antigravity's bundled customization docs (`hooks.md`) [S12], `docs/research/antigravity-hooks.md`, and official documentation on `antigravity.google/docs/{permissions,sandbox,cli/reference}` [S9, S10, S13].

### 4.1 Sandbox-first auto-execution (`BypassSandbox: false`)

Antigravity's primary defence against approval fatigue is **OS-native terminal sandboxing enabled by default** (`enableTerminalSandbox: true` in `~/.gemini/antigravity-cli/settings.json`, or `--sandbox` on the CLI), with zero container startup overhead [S10, S11, S13]:

- **OS mechanisms:** macOS Seatbelt (`sandbox-exec` SBPL profiles), Linux kernel namespaces, and Windows 11 AppContainer [S10].
- **Default sandbox boundary (`BypassSandbox: false` or omitted on `run_command`):**
  - **Read/write allowed:** Active workspace folders (`workspacePaths` / `--add-dir`), `<appDataDir>/brain/` (artifacts, scratch, logs), `/tmp`, and standard build caches [S10, S11].
  - **Read-only allowed:** System binaries/libraries (`/usr`, `/etc`, bundled runtimes) and common developer toolchain configs (Git, Go, npm, Python) [S10, S11 1.5.10].
  - **Hard-blocked:** **All network access** (unless pre-approved domains are configured), writes outside the workspace, `~/.ssh`, `.env`, `~/.git-credentials`, general `~/.config` / `AppData\Roaming` (blocked by default since `agy` 1.5.10), and Antigravity's own OAuth, Remote Control, and `mcp_config.json` credentials (unconditionally blocked even under broad file grants or symlinks in `agy` 1.6.0) [S10, S11].
- **How this eliminates prompts:** Under both `Request Review` / `proceed-in-sandbox` (`toolPermission: "proceed-in-sandbox"`, introduced in `agy` 1.0.1 and made the consolidated remote preset in 1.5.26 [S11]) and `Auto` mode, **every command with `BypassSandbox: false` executes automatically inside the sandbox without asking the user** [S9, S10, S11]. The agent is instructed to try sandboxed execution first and set `"BypassSandbox": true` on `run_command` **only** when a step genuinely needs network access, port binding, auth exchange, or host paths outside the workspace — and **only** that `BypassSandbox: true` call triggers an approval prompt (unless covered by an explicit `command(...)` allow rule or Auto-mode safe review) [S9, S10, S13].

### 4.2 Unified `action(target)` permission engine & prefix-matching shell rules

Antigravity models every sensitive operation as an `action(target)` resource — such as `command(git diff)`, `execute_url(https://...)`, `mcp(server/tool)`, and file read/edit targets — evaluated against three lists with strict **`Deny > Ask > Allow`** precedence [S9, S11]:

- **Shared persistence:** User-global rules in `~/.gemini/config/config.json` (shared bidirectionally between the Antigravity 2.0 App/IDE and `agy` CLI) and CLI/session settings in `~/.gemini/antigravity-cli/settings.json` (`permissions.{allow, ask, deny}`) [S11 1.3.4, 1.5.23, S13].
- **Prefix-matched "Always allow":** When a user grants "Always allow" on an unsandboxed command prompt, Antigravity generalizes by prefix-matching the binary and subcommand (e.g. `command(git)` or `command(git diff)` matches `git diff src/hook.rs`, recognizing multi-word developer subcommands such as `jj config` and `jj op` [S9, S11 1.2.9]).
- **Constructs that disable prefix-matching (exact-match fallback):** Because naive string-prefix matching on a shell line is trivial to bypass, Antigravity's shell analyzer disables prefix-matching and requires an **exact full-command match** whenever a command contains constructs that can hide arbitrary execution [S9, S11]:
  - Command or process substitutions (`$(...)`, backticks `` `...` ``, `<(...)`) and arithmetic expansion (`$((...))`) [S9] (nested command substitutions are still parsed so each inner command can match its own allowlist entry when safe, `agy` 1.1.2 [S11]).
  - Brace expansion (`{a,b}`), shell backgrounding (`&`), non-literal command names, and network/FD redirections [S9].
  - Wrapper or eval binaries (`env`, `sudo`, `timeout`, `xargs`, `eval`) and code-executing tool flags (`git -c core.pager=<cmd>`, `tar --to-command`) [S9].
  - Execution-hijacking environment variable assignments (`PATH`, `HOME`, `LD_*`, `DYLD_*`, `BASH_ENV`, `GIT_CONFIG*`, `GIT_SSH_COMMAND`, `GIT_EXTERNAL_DIFF`, `NODE_OPTIONS`, `PYTHONPATH`, `LESSOPEN`, hardened in `agy` 1.5.30 while keeping benign `FOO=bar` assignments prefix-matchable) [S9, S11 1.5.30].
  - Zero-word tokenizations (`command(time)`, comments, empty `()`, hardened in `agy` 1.1.11 so they match nothing) and all Windows shells (`PowerShell`, `pwsh`, `cmd.exe`) [S9, S11 1.1.11].

### 4.3 Execution modes (`agentMode`), presets (`toolPermission`), `PreToolUse`, and `agy acp`

- **`agentMode` (`--mode <accept-edits|auto|plan>`, `Shift+Tab`):**
  - **`auto` (default since `agy` 1.5.7 for both interactive and headless `-p` sessions when available [S11 1.5.7]):** Enables the terminal sandbox, auto-approves workspace file creations/edits, auto-approves outside-workspace file *reads* (since `agy` 1.5.14 [S11]), auto-approves MCP tools whose server advertises `readOnlyHint: true` and not `destructiveHint: true` (`agy` 1.6.0 [S11]), and uses a fast background reviewer (skipping the LLM review call whenever existing grants, deny/ask rules, or sandbox fallback already decide the outcome, `agy` 1.6.0 [S11]) to auto-approve safe, reversible unsandboxed commands [S9, S13].
  - **`accept-edits`:** Auto-approves workspace file creations and edits; prompts on outside-workspace edits and unsandboxed terminal commands [S11, S13].
  - **`""` (`default`):** Prompts before workspace file edits and unsandboxed terminal commands, while still auto-running sandboxed commands under `proceed-in-sandbox` [S11 1.5.7, S13].
  - **`plan`:** Prepends `/plan` for read-only analysis and planning before writing code [S13].
  - **Built-in sensitive-file floor:** Even in `default`, `accept-edits`, and `auto` modes, built-in protections always enforce review/denial on sensitive workspace and user paths (`.env`, `.git`, `.vscode`, `~/.gemini`, `config.json`, `hooks.json`, `mcp_config.json`), explicit user `Ask` rules, and `force_ask` hooks (`agy` 1.5.17, 1.5.24 [S11]). Setting `toolPermission: "strict"` also overrides `auto` and `accept-edits` so file edits require approval (`agy` 1.5.7 [S11]), while `Turbo` (`always-proceed` / `--dangerously-skip-permissions`) disables the sandbox and all prompts [S9, S11].
- **`PreToolUse` decisions vs `agy acp`:**
  - In `hooks.json`, a `PreToolUse` hook outputs `{"decision": "<d>"}` [S11, S12]:
    - `"allow"` (default): **defers to Antigravity's normal sandbox and permission engine** (does *not* bypass prompts that Antigravity itself would show, and does *not* force prompts on sandboxed commands) [`docs/research/antigravity-hooks.md:116-119`, S11].
    - `"auto_approve"`: **skips Antigravity's user prompt** (subject to enterprise admin-enforced review since `agy` 1.5.7 [S11]).
    - `"ask"`: forces a confirmation prompt (respecting cached "Always allow" rules) [S12].
    - `"force_ask"`: forces a one-time confirmation prompt, ignoring cached grants and hiding "Always allow" choices (`agy` 1.5.28 [S11, S12]).
    - `"deny"`: blocks the tool immediately [S12].
  - **`agy acp`:** Runs the shared Antigravity engine as an ACP stdio server (`agy 1.5.0+`), emitting `tool_call` notifications and `session/request_permission` requests (including subagent approvals since `1.5.15`, and `_meta.antigravity.autoReview` escalation metadata in `auto` and `accept-edits` modes since `1.5.26`) **only** when Antigravity's own sandbox and permission engine actually require human approval [S11].

---

## 5. Side-by-side comparison & proposals for Hakoniwa

### 5.1 Comparative matrix

| Dimension | Claude Code (`2.1.353`) | Gemini CLI | Google Antigravity (`agy 1.6.1`) | Hakoniwa today (`98e6e9d`) |
|---|---|---|---|---|
| **Default auto-allowed actions** | Workspace reads + built-in read-only Bash (`ls`, `cat`, `grep`, `find`, `wc`) inside `cwd` [S1] | Read/search tools (`read_file`, `glob`, `grep_search`, …) [S5] | Workspace & outside reads (`auto`), workspace edits (`auto`/`accept-edits`), **all sandboxed commands** (`BypassSandbox: false`), `readOnlyHint` MCP tools [S9, S11] | `READ_TOOLS` + unknown tools only; **0** edits and **0** shell commands on Gemini/Antigravity/OpenCode (`src/hook.rs:369-378`) |
| **Workspace auto-edit mode** | `acceptEdits` / `auto` [S1] | `auto_edit` / `yolo` [S5] | `accept-edits` / `auto` (default) [S11, S13] | None (relies on Claude's mode via `PermissionRequest`; overrides Antigravity/Gemini by gating every edit) |
| **Sensitive-path carve-out in auto-edit** | Settings, `.git`, tool-config files protected [S1, S4] | Policy `deny`/`ask_user` rules + taint checks [S5, S8] | `.env`, `.git`, `.vscode`, `~/.gemini`, `config.json`, `hooks.json`, `mcp_config.json`, OAuth files always protected [S10, S11] | **None** — `[A]` on `Write` allows writing `.env` or `~/.ssh/*` for the session (`src/app.rs:2357`) |
| **OS sandbox integration** | Seatbelt / `bubblewrap`; auto-runs Bash when `sandbox.enabled` + `autoAllowBashIfSandboxed: true` [S3] | Seatbelt `.sb` profiles / Docker / Podman (`-s` / `tools.sandbox`) [S6] | Seatbelt / Linux namespaces / Windows AppContainer **on by default**; `BypassSandbox: false` auto-runs without prompts [S10, S11] | **Ignores sandbox state** — gates Antigravity `run_command` even when `BypassSandbox` is `false`/absent |
| **Shell "Always allow" matching** | `Bash(glob)` word-aware prefix/glob rules [S1] | `commandPrefix` / `commandRegex` rules [S5, S8] | `command(prefix)` binary+subcommand prefix; falls back to **exact match** on `$(...)`, backticks, `{a,b}`, `&`, wrappers, hijacking env vars [S9, S11] | **Exact full command string only** (`AllowRule.2`, `src/app.rs:2349-2356`) |
| **Compound shell safety (`a && b`)** | Splits `&&`, `||`, `;`, `|`, `&`, `\n`, `$()`; **every** subcommand must pass [S1] | `splitCommands` decomposes chains; **every** subcommand checked against Policy Engine [S8] | Parses pipelines & nested `$()`; disables prefix grant on unsafe constructs [S9, S11] | Whole string matched verbatim (safe against `&&` injection, unusable for reuse) |
| **Rule persistence** | `~/.claude/settings.json`, `.claude/settings{.local}.json`, session `updatedPermissions` [S1, S2] | `~/.gemini/policies/auto-saved.toml` + workspace/admin TOML [S5, S8] | Shared `~/.gemini/config/config.json` + `~/.gemini/antigravity-cli/settings.json` [S11, S13] | **In-memory `HashSet` only** (`App::session_allow`), wiped on TUI exit (`src/app.rs:161`) |
| **Hook / protocol point for external gate UI** | `PermissionRequest` (post-policy, supports `updatedPermissions`) [S2] | `BeforeTool` (pre-policy, **cannot** `auto_approve` → double-prompts) or ACP `session/request_permission` [S7, S8] | `PreToolUse` (pre-policy, supports `allow` vs `auto_approve` vs `deny`) or `agy acp` `session/request_permission` [S11, S12] | `PermissionRequest` (Claude, Codex); `PreToolUse`/`BeforeTool` (Antigravity, Gemini, OpenCode) |

---

### 5.2 Ranked design proposals for Hakoniwa (`PROPOSAL`)

Following Hakoniwa's design principles — **pure core / thin shell, data over logic, small interfaces, separate policy from mechanism** — we can eliminate ~85–95% of redundant approval prompts in four small, independent steps ordered by impact-per-line-of-code.

#### Proposal 1 (Immediate, ~25 LoC in `src/hook.rs`): Respect Antigravity's terminal sandbox (`BypassSandbox`) and workspace edit boundaries

Today `hakoniwa connect antigravity --gate` asks for approval on actions that Antigravity's own kernel sandbox and default `auto`/`accept-edits` mode already isolate safely. Because Antigravity's `PreToolUse` reply `{"decision":"allow"}` means **"defer to Antigravity's own sandbox and permission rules"** (`src/hook.rs:165-170`, `docs/research/antigravity-hooks.md:116-119`), Hakoniwa does **not** need to gate sandboxed commands at all:

1. **Sandboxed `run_command` pass-through:** In `hook::classify` (`src/hook.rs:369-378`), when `gated_harness == Harness::Antigravity` and `tool == Some("run_command")`, inspect `input.get("BypassSandbox").and_then(Value::as_bool)`.
   - When `BypassSandbox` is `false` or absent (`None`), set `ask = None`! `run_hook` then appends the `Station::ServerRack` ("Ran …") animation event and returns `{"decision":"allow"}`. Antigravity executes the command inside Seatbelt/namespaces (or prompts itself if the user disabled the sandbox or matched an `Ask` rule).
   - Gate in Hakoniwa (`ask = Some(...)`) **only** when `BypassSandbox == Some(true)` — when the agent explicitly asks to escape the sandbox for network, port binding, or host access.
2. **Workspace-local edit pass-through (with protected-path floor):** Every Antigravity `PreToolUse` payload includes `workspacePaths: ["/path/to/repo", ...]` and `cwd` [S12]. When an Antigravity edit tool targets a path inside `workspacePaths` that is **not** in the sensitive-path denylist (`.env*`, `.git/**`, `.agents/**`, `.claude/**`, `.gemini/**`, `.hakoniwa/**`, `mcp_config.json`, `hooks.json`), set `ask = None` and return `{"decision":"allow"}` so Antigravity's own `agentMode` (`auto` / `accept-edits` / `default` / `strict`) governs it. Gate in Hakoniwa whenever an edit targets a path **outside** `workspacePaths` or touches a protected config/secret path.

*Impact:* Drops Antigravity gate prompts during normal coding and test runs to near zero while keeping every sandbox escape (`BypassSandbox: true`), outside-workspace write, and config/secret mutation gated in Hakoniwa.

#### Proposal 2 (Pure policy core, new `src/policy.rs` + `[permissions]` config): Workspace-scoped auto-edit, compound-safe read-only shell table, and `hakoniwa run` mode flags

For Gemini CLI, OpenCode, and `hakoniwa run` pipelines, introduce a pure, zero-I/O module `src/policy.rs` (`decide(call: &ToolCallView, policy: &GatePolicy) -> GateDecision { Allow, Ask, Deny }`) shared by `hook.rs` and `app.rs`:

1. **Workspace-scoped edit rule + sensitive-path table (data over logic):**
   - Normalize the target path lexically against `cwd` / project root (rejecting `..` escapes or absolute paths outside the project/worktree).
   - Check a static table of protected path patterns that **always** require `Ask` (even under `auto_edit` or `[A]` Always Allow!):
     `.git/**`, `.env`, `.env.*`, `.hakoniwa/**`, `.claude/**`, `.gemini/**`, `.agents/**`, `.codex/**`, `.opencode/**`, `mcp_config.json`, `hooks.json`, `~/.ssh/**`, `~/.aws/**`, `~/.config/**`.
   - Under `mode = "accept-edits"` (proposed default for `--gate` and `/pipeline` coding stages; configurable via `[permissions] mode = "default" | "accept-edits"` in `hakoniwa.toml`), non-protected workspace edits return `Allow` without prompting.
2. **Compound-aware read-only shell table:**
   - Write a small pure shell tokenizer/splitter in `src/policy.rs` that:
     - Escalates immediately to `Ask` if the command contains any untraceable or mutating shell metacharacter: command/process substitution (`$(`, `` ` ``, `<(`, `>(`), output/FD redirection (`>`, `>>`, `&>`), background/subshell grouping (`&` as background operator, `(`), multiline scripts with control-flow keywords, wrapper binaries (`sudo`, `env`, `eval`, `xargs`, `timeout`, `sh -c`, `bash -c`), or hijacking env assignments (`PATH=`, `HOME=`, `LD_*=`, `DYLD_*=`, `BASH_ENV=`, `GIT_CONFIG*=`, `GIT_SSH_COMMAND=`, `GIT_EXTERNAL_DIFF=`, `NODE_OPTIONS=`, `PYTHONPATH=`, `LESSOPEN=`).
     - Splits clean chains across `&&`, `||`, `;`, and `|`, and returns `Allow` if **every** subcommand matches a pure data table of read-only inspection commands (e.g. `git status|diff|log|show|branch|rev-parse|ls-files`, `ls`, `pwd`, `cat`, `head`, `tail`, `wc`, `stat`, `which`, `rg`, `grep`, `cargo check|clippy` / project-configured `safe_commands` in `hakoniwa.toml`).
3. **Pass explicit mode flags in `src/dispatch.rs` (`hakoniwa run` & `/pipeline`):**
   - Add an optional `permission_mode` on `[studio]` and `[[agents]]` (defaulting to `"accept-edits"` for `hakoniwa run` / `/pipeline` stages):
     - **Claude Code (`claude_args`):** pass `--permission-mode acceptEdits` (or the configured mode) so `/pipeline` TDD and review runs stop pausing on every single workspace `Edit`/`Write` while still routing `Bash` and outside-workspace `PermissionRequest`s to Hakoniwa's gate!
     - **Gemini CLI (`gemini_args`):** pass `--approval-mode auto_edit` (and optional `-s` / `--sandbox`) so headless Gemini pipeline stages can actually edit files in their worktree instead of silently auto-denying every `write_file`/`replace` (`src/dispatch.rs:9-12`).
     - **Antigravity (`agy_args`):** pass `--mode accept-edits --sandbox` (or `--mode auto --sandbox`) explicitly rather than relying on implicit CLI defaults.

#### Proposal 3: Prefix + compound-aware `[A]` Always Allow, `.hakoniwa/allow.toml` persistence, and Claude `permission_suggestions` → `updatedPermissions` pass-through

Replace the brittle `AllowRule = (String, String, Option<String>)` tuple (`src/app.rs:29`) with a structured rule model in `src/policy.rs`:

```rust
pub enum Scope {
    Agent(String),
    Project, // shared across mina, ren, sora in the same repo
}

pub enum AllowPattern {
    /// Workspace-only edits across all EDIT_TOOLS (never matches protected paths).
    WorkspaceEdits,
    /// Safe shell prefix tokens, e.g. ["cargo", "test"] or ["git", "diff"].
    /// Matches a compound command iff every subcommand matches at least one allowed prefix
    /// and no unsafe shell construct (`$()`, backticks, `>`, wrappers, hijacking env) appears.
    ShellPrefix(Vec<String>),
    /// Fallback when unsafe shell constructs are present: exact trimmed command string only.
    ShellExact(String),
    /// Non-edit, non-shell tool by normalized name (e.g. an MCP tool).
    Tool(String),
}
```

1. **Smart prefix derivation (Antigravity's rule):**
   - When the user presses `[A]` on a shell command, check if it is free of unsafe shell constructs. If clean, derive its `(binary, subcommand)` prefix from a small multi-word subcommand table (`cargo <subcmd>`, `git <subcmd>`, `npm run <script>` / `npm test`, `pnpm <subcmd>`, `go <subcmd>`, `pytest`, `gh <noun> <verb>`) — so `[A]` on `cargo test hook::tests` grants `ShellPrefix(["cargo", "test"])` and shows `[A: always allow "cargo test *"]` right in the approval bar before the user presses it!
   - If the command contains `$(...)`, backticks, redirections (`>`), `{a,b}`, wrappers (`sudo`, `env`, `bash -c`), or hijacking env vars, automatically downgrade `[A]` to `ShellExact(full_command)` and label it `[A: allow exact command]`.
   - When evaluating a future compound command (`cargo fmt --check && cargo test --lib`), split it into subcommands and auto-approve if **every** subcommand is covered by either the read-only table or an active `ShellPrefix` rule.
2. **Group all workspace edit tools under `WorkspaceEdits`:**
   - Pressing `[A]` on `Edit src/foo.rs` grants `WorkspaceEdits` (covering `Edit`, `Write`, `MultiEdit`, `write_to_file`, `replace_file_content`, etc. **inside** the workspace), while still refusing auto-approval on outside-workspace paths or protected files (`.env`, `.git/`, `.claude/`, `.agents/`).
3. **Propagate `always` through `gate.rs` into Claude Code's `updatedPermissions`:**
   - Change `gate::find_decision` (`src/gate.rs:88-100`) to read `always: Option<bool>` from `WireDecision` and return `Outcome::Approved { always: bool }` (keeping `hakoniwa gate` CLI exit code `0` for both).
   - In `src/hook.rs`, parse `permission_suggestions` from Claude Code's `PermissionRequest` stdin JSON. When `Outcome::Approved { always: true }` comes back, include `"updatedPermissions": suggestions` inside `hookSpecificOutput.decision` (`src/hook.rs:265-278`)! Claude Code then registers the rule natively in its own session engine and stops spawning `PermissionRequest` hook processes for matching calls.
4. **Persist rules in `.hakoniwa/allow.toml` (and evaluate directly in `hakoniwa hook --gate`):**
   - Save `[A]` grants atomically to `.hakoniwa/allow.toml` (gitignored inside `.hakoniwa/`, alongside `pipeline.json`), with optional committed project defaults under `[permissions] allow = ["cargo test", "cargo clippy", "git diff"]` in `hakoniwa.toml`.
   - Have `hakoniwa hook --gate` read `hakoniwa.toml` + `.hakoniwa/allow.toml` **before** appending an approval request to `events.jsonl` and polling `decisions.jsonl` (100 ms poll loop in `src/gate.rs:125`). Allowed calls then finish in <2 ms in the hook process itself and emit a normal station log (`Ran cargo test`) without walking the avatar to the Approval Gate.

#### Proposal 4 (Medium-term, eliminates Gemini double-prompting & unlocks headless gating): ACP (`session/request_permission`) for `hakoniwa run`

Both `agy acp` (`agy 1.5.0+`, verified locally in `agy 1.6.1` [S11]) and `gemini --acp` (`--experimental-acp` [S8]) run their native agent engines over stdio JSON-RPC using the **Agent Client Protocol (ACP)**:

- In ACP mode, the harness runs its own OS sandbox, TOML/JSON policy engine, and `auto` / `auto_edit` classifier first.
- It streams `tool_call` notifications (which `dispatch.rs` can map directly to `Whiteboard` / `DevDesk` / `ServerRack` avatar movements, just as `stream_wire_event` at `src/dispatch.rs:514-580` does today).
- Crucially, when — and **only** when — an action genuinely requires human confirmation, the harness sends a JSON-RPC `session/request_permission` request (carrying the tool call details and `"allow_once"` / `"allow_always"` / `"reject_once"` option IDs) and waits for Hakoniwa's JSON-RPC response!

Adding an ACP transport to `src/dispatch.rs` for `Harness::Antigravity` and `Harness::Gemini` fixes three structural gaps at once:
1. Headless `/pipeline` runs on **Gemini CLI** can pause at Hakoniwa's Approval Gate and continue once approved, instead of auto-denying every unapproved tool call (`src/dispatch.rs:9-12`).
2. Headless `/pipeline` runs on **Antigravity** route escalated (`BypassSandbox: true` / outside-workspace) prompts to Hakoniwa's Approval Gate, with `_meta.antigravity.autoReview` telling the human *why* Auto mode escalated [S11 1.5.26].
3. Choosing `[A]` in Hakoniwa replies with ACP's `"allow_always"` option ID, letting Gemini CLI (`auto-saved.toml`) and Antigravity (`config.json` / session grants) persist the grant natively with **zero** double-prompting.

*(Note: For interactive `hakoniwa connect gemini --gate` terminals outside `hakoniwa run`, where `BeforeTool` cannot skip Gemini's own prompt, `hakoniwa connect gemini --gate` should print a clear hint — just as `connect antigravity` prints a workspace-trust note at `src/connect.rs:344-347` — recommending `gemini --approval-mode auto_edit` or syncing `.hakoniwa/allow.toml` prefixes into `.gemini/policies/hakoniwa.toml` so Gemini's Policy Engine auto-allows what the user already granted in Hakoniwa.)*

---

## Sources

- **[S1]** Anthropic, *Claude Code Docs — Configure permissions* (`https://code.claude.com/docs/en/permissions`): permission modes (`default`, `acceptEdits`, `plan`, `auto`, `dontAsk`, `bypassPermissions`), `deny` → `ask` → `allow` evaluation precedence, `Tool(specifier)` glob rules (`Bash(...)`, `Edit(...)`, `WebFetch(...)`), compound Bash operator splitting (`&&`, `||`, `;`, `|`, `|&`, `&`, newlines), subshell/`$(...)`/redirection static analysis, and working-directory read-only command rules.
- **[S2]** Anthropic, *Claude Code Docs — Hooks reference* (`https://code.claude.com/docs/en/hooks`): `PreToolUse` (`permissionDecision: "allow" | "deny" | "ask" | "defer"`, `updatedInput`) vs `PermissionRequest` firing semantics, `permission_suggestions` input field on stdin, and `hookSpecificOutput.decision.updatedPermissions` (`addRules`, `replaceRules`, `removeRules`, `setMode`, `addDirectories`, `removeDirectories`) on stdout.
- **[S3]** Anthropic, *Claude Code Docs — Sandboxing* (`https://code.claude.com/docs/en/sandboxing`): OS-level Bash isolation via macOS Seatbelt and Linux/WSL2 `bubblewrap` (`bwrap` + `socat`), `sandbox.enabled`, `sandbox.autoAllowBashIfSandboxed`, `sandbox.excludedCommands`, `sandbox.allowUnsandboxedCommands`, `sandbox.filesystem.allowWrite`, and `sandbox.network.allowedDomains`.
- **[S4]** Local Claude Code CLI binary **`2.1.353`** (`/opt/homebrew/bin/claude --version`, `/opt/homebrew/bin/claude --help`), checked 2026-12-21: `--permission-mode` choices (`"acceptEdits"`, `"auto"`, `"bypassPermissions"`, `"manual"`, `"dontAsk"`, `"plan"`), `--permission-prompts <host|none>`, `--allowedTools`, `--disallowedTools`, `--dangerously-skip-permissions`, `--restricted`, and `claude auto-mode`.
- **[S5]** Google, *Gemini CLI Docs — Policy Engine & Approval Modes* (`https://geminicli.com/docs/core/policy-engine` and `https://geminicli.com/docs/cli/`): approval modes (`default`, `auto_edit`, `plan`, `yolo`), TOML `[[rule]]` schema (`toolName`, `commandPrefix`, `commandRegex`, `argsPattern`, `priority`, `modes`, `decision = "allow" | "deny" | "ask_user"`), multi-tier precedence, and `/policies list`.
- **[S6]** Google, *Gemini CLI Docs — Sandboxing* (`https://geminicli.com/docs/cli/sandbox`): `-s` / `--sandbox` / `GEMINI_SANDBOX` / `tools.sandbox`, macOS Seatbelt `sandbox-exec` profiles (`permissive-open` default, `permissive-proxied`, `restrictive-open`, `restrictive-proxied`, `strict-open`, `strict-proxied`), and Docker/Podman container sandboxing (`ghcr.io/google/gemini-cli:latest`).
- **[S7]** Google, *Gemini CLI Docs — Hooks Reference* (`https://geminicli.com/docs/hooks/`): `BeforeTool` JSON stdin/stdout contract, `decision: "allow" | "deny"` (`"block"` alias), strict JSON rule (fallback to `"allow"` = proceed normally), and exit code `2` system block.
- **[S8]** Google, `google-gemini/gemini-cli` (`https://github.com/google-gemini/gemini-cli`): `packages/core/src/policy/policy-engine.ts`, `packages/core/src/scheduler/coreToolScheduler.ts` (`BeforeTool` `decision: "ask"` forcing confirmation), `shell-utils.ts` / `splitCommands` compound shell decomposition, `allow_redirection` checks, tainted-flag checks, `~/.gemini/policies/auto-saved.toml` "Always allow" persistence, and ACP mode (`--acp` / `--experimental-acp` `session/request_permission`).
- **[S9]** Google, *Antigravity Docs — Agent Permissions & Security* (`https://antigravity.google/docs/permissions` / `.md`): `action(target)` permission engine (`command(...)`, `execute_url(...)`, `mcp(...)`), strict `Deny > Ask > Allow` precedence, permission presets (`Request Review` / `proceed-in-sandbox`, `Auto`, `Turbo`), and shell constructs that disable prefix-matching (`$(...)`, backticks, `<(...)`, `$((...))`, `{a,b}`, wrappers, redirections, execution-hijacking env vars, Windows shells).
- **[S10]** Google, *Antigravity Docs — Terminal Sandbox* (`https://antigravity.google/docs/sandbox` / `.md`): OS-level terminal isolation via macOS `sandbox-exec` (SBPL), Linux kernel namespaces, and Windows 11 AppContainer; default workspace/temp read-write mounts, network cutoff, sensitive-file blocks (`~/.ssh`, `.env`, `~/.git-credentials`, `~/.config`), and `BypassSandbox` parameter semantics on `run_command`.
- **[S11]** Local Google Antigravity CLI binary **`1.6.1`** (`/opt/homebrew/bin/agy --version`, `/opt/homebrew/bin/agy --help`, `/opt/homebrew/bin/agy acp --help`, `/opt/homebrew/bin/agy changelog`), checked 2026-12-21. Key `agy changelog` entries: **1.6.0** (Auto mode skips review call when grants/rules/sandbox decide; auto-approves `readOnlyHint` non-destructive MCP tools; blocks OAuth/Remote Control credentials unconditionally), **1.5.30** (exact full-command match required when setting hijacking env vars `PATH`, `HOME`, `LD_*`, `DYLD_*`, `BASH_ENV`, `GIT_CONFIG*`, `GIT_SSH_COMMAND`, `GIT_EXTERNAL_DIFF`, `NODE_OPTIONS`, `PYTHONPATH`, `LESSOPEN`; decision-less `PreToolUse` previously denied), **1.5.28** (`force_ask` disables session/global "always allow" options), **1.5.26** (`agy acp` `_meta.antigravity.autoReview`; `proceed-in-sandbox` consolidation), **1.5.24** & **1.5.17** (sensitive path protections on `.env`, `.git`, `.vscode`, `~/.gemini`, `config.json`, `hooks.json`, `mcp_config.json` across `default`, `accept-edits`, and `auto`), **1.5.23** & **1.3.4** (shared rules saved to `~/.gemini/config/config.json`), **1.5.15** (`agy acp` subagent permission forwarding), **1.5.14** (`auto` mode allows outside-workspace reads, prompts on outside writes), **1.5.10** (sandbox blocks `~/.config`, `AppData\Roaming`, `~/.git-credentials`), **1.5.7** (`auto` becomes default `agentMode` including `-p`; `toolPermission: "strict"` overrides `auto`/`accept-edits`; `PreToolUse` `auto_approve` cannot bypass admin-enforced review), **1.5.0** (`agy acp` stdio server), **1.2.9** (`jj config`/`jj op` subcommand allowlist suggestions), **1.1.11** (zero-word `command(time)` / `()` matches nothing), **1.1.2** (nested `$(...)` allowlist evaluation), **1.0.1** (`proceed-in-sandbox` mode).
- **[S12]** Google Antigravity bundled customization reference, `~/.gemini/antigravity/builtin/skills/agy-customizations/docs/hooks.md` (shipped with Antigravity, read locally 2026-12-21): `hooks.json` schema, `PreToolUse` input fields (`workspacePaths`, `cwd`, `toolCall.{id,name,args}`) and output schema (`decision: "allow" | "deny" | "ask" | "force_ask"`, `permissionOverrides`, `overwrite`), fail-open vs fail-closed rules.
- **[S13]** Google, *Antigravity Docs — CLI Reference* (`https://antigravity.google/docs/cli/reference` / `.md`): `~/.gemini/antigravity-cli/settings.json` keys (`agentMode`: `""`, `"accept-edits"`, `"auto"`, `"plan"`; `enableTerminalSandbox`; `toolPermission`: `"proceed-in-sandbox"`, `"strict"`, `"always-proceed"`), `permissions.{allow,ask,deny}`, and `--mode` / `--sandbox` flags.
- **[S14]** This repository (`planktonsoft/hakoniwa` at **`98e6e9d`**): `src/hook.rs`, `src/gate.rs`, `src/app.rs`, `src/connect.rs`, `src/dispatch.rs`, `src/events.rs`, `src/main.rs`, `src/opencode_plugin.js`, `src/pipeline.rs`, `hakoniwa.toml`, and `docs/research/antigravity-hooks.md`.
