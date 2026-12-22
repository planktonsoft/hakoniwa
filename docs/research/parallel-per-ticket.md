# Parallel `per_ticket` stages: one worktree, one env and one slot per ticket

> **Status:** built, in the order of section 7 (pull requests #97, #100, #101, #108, #109, #111 and #113). The README's *Pipeline* section says how it works now; this page keeps the design and its reasons, and section 8 says where the answers changed it. Sections 1 to 5 describe the code before the work and the proposal, so their file and line references are to `c514366`. It folds in the owner's reply on #70: a recorded `setup_completed` per ticket, a separate ordered integration step, per-ticket env and port allocation, and a machine-level concurrency cap.

Research date: 2026-12-20. Code checked: `planktonsoft/hakoniwa` at **`c514366`** (merge of #90, `main`). Tools checked: git **2.43.0** (local experiments), rustc **1.97.0** (std source read at tag `1.97.0`), git docs at `git/git@2b8f67cf`, Docker docs at `docker/docs@093ee5b6`.

**Network note.** `git-scm.com` was refused by this sandbox's proxy, so the git manual pages were read from git's own sources on GitHub (`Documentation/git-worktree.adoc`, `git-switch.adoc`, `git-merge.adoc` at `git/git@2b8f67cf026274450a444a363100d33b45040298`). The local Rust toolchain has no `rust-src`, so std was read from `rust-lang/rust` at tag `1.97.0` on GitHub. The Docker Compose docs were read from `docker/docs` on GitHub, not `docs.docker.com`. Claude Code's docs were read from `code.claude.com`. The GitHub GraphQL API was refused, so issue #70 and its comments were read through the REST API (`gh api repos/planktonsoft/hakoniwa/issues/70[/comments]`). Nothing downloaded was executed. The git behaviour marked "local test" was checked with throwaway repos in a scratch folder.

Labels used below:

- **VERIFIED**: seen in a primary source, cited next to the claim (`file:line` is this repo at `c514366`).
- **VERIFIED (local test)**: reproduced with git 2.43.0 here.
- **UNVERIFIED**: inference, or a source that could not be read.
- **PROPOSAL**: a design choice this spec makes. It needs the owner's OK, not a source.

## TL;DR

- **Who:** a stage's `role` may name several agents (`role = ["mina", "kai"]`). Each named agent works **one ticket at a time**, so the agents are the stage's pool. A new stage key, `max_parallel`, can make the pool smaller. Copies of one agent (`parallel = 3`) are rejected for now, because the dispatcher, the hooks and the avatars are all keyed by agent id. (PROPOSAL)
- **Where:** each ticket gets its own linked worktree, `.worktrees/issue-<n>`, on branch `hakoniwa/issue-<n>`. That is `ship.rs`'s existing branch name. The worktree is made from `origin/<default>`. The ticket's work run, its reviews and its fix rounds all run there, whichever agent does them. (PROPOSAL; naming VERIFIED in `src/ship.rs:26-28`)
- **Setup:** an optional `setup` command runs once in each new worktree, with the ticket's env. `pipeline.json` records `setup_completed = true` only after it exits 0. On restart, a worktree with `setup_completed = false` is removed and recreated, then set up again. No agent has run in it yet, so nothing is lost. (PROPOSAL)
- **Isolation:** each in-flight ticket gets a **slot**. The slot fixes a block of ports (`HAKONIWA_PORT_BASE`, `HAKONIWA_PORT_COUNT`), a `COMPOSE_PROJECT_NAME`, a DB name (`HAKONIWA_DB_NAME`) and `HAKONIWA_TICKET`. Every run, setup, test and reviewer for that ticket gets the same values, and they are saved in `pipeline.json`. (PROPOSAL)
- **Limits:** `[studio] max_parallel_runs` caps every process Hakoniwa starts at once (agent runs, setup commands, the integration suite). By default it is `max(1, available_parallelism / 2)`. The tickets in flight are the smallest of the pool size, the stage's `max_parallel` and the free machine slots. Once `budget_usd` is spent, no new ticket starts. (PROPOSAL)
- **Merging:** an ordered **integration step** comes after every ticket has settled. It merges the ticket branches in ticket order onto `hakoniwa/integration` and runs the full `test` command. A conflict or a failed suite **holds at the gate**, naming the ticket. Only after it passes does `ship = true` open one pull request per ticket into the default branch, in order. Parallel tickets don't stack. (PROPOSAL)

## 1. How it works today

All VERIFIED at `c514366`.

### 1.1 The per_ticket loop and its single agent

- A stage has one `role: Option<String>` (`src/config.rs:259-260`), parsed as one string (`src/config.rs:724`). `stage_agent` resolves it to exactly one agent index, and a role shared by several agents is an error (`src/app.rs:1414-1430`, `src/app.rs:533-557`).
- `per_ticket = true` makes `begin_stage` ask for the ticket list (`RunAction::ListTickets`) instead of starting a run (`src/app.rs:1561-1575`). The list is `gh issue list --state open --label ready-for-agent --json number,title --limit 200` (`src/tickets.rs:19`, `src/tickets.rs:30-42`). It is sorted by number and de-duplicated (`src/app.rs:1607-1608`).
- **Without `ship`**, every ticket's work run is dispatched at once, all to the same agent (`src/app.rs:1645-1660`). The dispatcher holds **one active run per agent id** (`active: HashMap<String, Active>`, `src/dispatch.rs:1052`) and queues the rest (`submit`, `src/dispatch.rs:1081-1091`; module doc `src/dispatch.rs:18-19`). So the tickets run one after another.
- **With `ship = true`** (#90), the tickets go strictly one at a time. `continue_tickets` starts the first ticket without a PR (`src/app.rs:1958-1999`, `current_ticket` at `src/pipeline.rs:292-294`). It waits for that ticket's review to settle, ships it, and only then starts the next one.
- One failed run fails the whole stage. `fail_stage` cancels every run the chain has out (`src/app.rs:2248-2257`, `cancel_chain_runs` at `src/app.rs:2321-2327`). Cancelling works per agent, and it also drops that agent's whole queue (`src/dispatch.rs:1094-1106`).

### 1.2 Where runs work

- A run's folder comes from the **agent's** config. `spec_for` copies `[[agents]] worktree` into `RunSpec.worktree` (`src/dispatch.rs:85-100`). The shell builds every `RunAction::Run` with `spec_for` (`src/main.rs:239-252`). There is no per-run folder override.
- A missing worktree is made by `ensure_worktree` on branch `hakoniwa/<agent>` (`src/dispatch.rs:885-932`; branch at `:914`; `worktree add` at `:927`/`:929`).
- The shipped `hakoniwa.toml` puts Sora, Mina and Ren in **one** worktree, `.worktrees/team` (`hakoniwa.toml:34`, `:51`, `:67`).
- Each run gets `HAKONIWA_AGENT_ID` and `HAKONIWA_RUN_ID` and no other Hakoniwa env (`src/dispatch.rs:1347-1351`). Claude runs also get hooks that report as `--agent <id>` (`src/dispatch.rs:167-190`).
- `.worktrees/` is not in `.gitignore` (`.gitignore:1-6`). A linked worktree inside the repo shows up as `?? .worktrees/` in the main checkout's `git status --porcelain` (VERIFIED (local test)).

### 1.3 The review loop (#52)

- As each ticket's work run ends, `start_review` dispatches one run per reviewer for that ticket (`src/app.rs:1813-1853`). A block sends a `Fix` run back to the stage's agent, up to `max_fix_rounds` times (`src/app.rs:1856-1921`). After that, or when a reviewer gives no verdict, the work is held: `Phase::Hold` asks Y/N (`src/app.rs:2115-2147`, `src/pipeline.rs:21-32`).
- **Reviewers run in their own agent's worktree**, not the implementer's, because every run uses `spec_for` (above). Reviews see the changes today only because the shipped config shares `.worktrees/team`. Two agents with different `worktree`s would review a folder without the changes.
- Fix runs and review runs start fresh sessions (`resume = false`, `src/app.rs:1680`).

### 1.4 Shipping (#90, `src/ship.rs`)

- `ship` needs `per_ticket` (`src/config.rs:714-719`). It is opt-in, and the shipped `hakoniwa.toml` turns it on (`hakoniwa.toml:97`).
- **Prepare** runs once, in the stage agent's folder. It refuses a dirty folder ("has uncommitted changes", `src/ship.rs:105-110`). It then fetches and detaches at `origin/<default>` (`src/ship.rs:103-126`).
- **Ship** runs `git switch -C hakoniwa/issue-<n>` (`src/ship.rs:135`), commits everything, pushes, and detaches so the next ticket can't move a shipped branch (`src/ship.rs:159`). It opens or reuses a PR (`src/ship.rs:160-190`) and removes the `ready-for-agent` label (`src/ship.rs:191-193`).
- **The PRs stack.** Each PR's base is the previous ticket's branch (`ship_current`, `src/app.rs:2001-2034`; `last_shipped`, `src/pipeline.rs:297-299`; `pr_body` "Stacked on…", `src/pipeline.rs:355-372`). Reviewers are told to diff against that base (`src/app.rs:1827-1848`, `src/pipeline.rs:346-351`).
- A held ticket on a ship stage asks at once: Y ships it anyway (`src/app.rs:2199-2210`).

### 1.5 Saved state

- `.hakoniwa/pipeline.json` sits next to the events file (`src/pipeline.rs:474-479`). It is written whole, then renamed into place (`src/pipeline.rs:483-499`). It is written after every change (`src/main.rs:299-300`) and loaded at start (`src/main.rs:194-201`). Any other `v` is refused (`src/pipeline.rs:502-518`; `STATE_VERSION = 1`, `:15`). Unknown fields are ignored, because no struct uses `deny_unknown_fields`.
- Per ticket, the file saves the number, title, run `tag`, `result`, the flattened review (`findings`, `rounds`, `held`, `passed`), `branch` and `pr` (`TicketRun`, `src/pipeline.rs:175-193`). The chain saves `waiting` (runs out, with `agent`, `kind` and `ticket`), `shipping` and `default_branch` (`src/pipeline.rs:209-243`, `Pending` at `:47-58`).
- On restart, the runs that were out are dispatched again from scratch (`src/app.rs:1520-1535`). Quitting kills them (`Drop for Dispatcher`, `src/dispatch.rs:1505-1509`). A ship step that was under way is asked for again (`src/app.rs:1503-1517`).

### 1.6 Budget and usage

- `[studio] budget_usd` (`src/config.rs:426`, parsed at `:614-625`) only colours the header's usage summary: yellow at 80%, red at 100% (`src/ui.rs:324-328`). Usage is summed from what the run streams report (`App::total_usage`, `src/app.rs:343-349`; `UsageStats`, `src/dispatch.rs:285-312`). **Nothing stops or holds runs** when the budget is spent. Hakoniwa has no rate-limit handling: a run the harness fails is just a failed run.

## 2. The design

### 2.1 Who works a ticket (question 1)

**Recommendation (PROPOSAL):** `role` takes a string or a list. A list names the stage's **pool** of agents. Each agent in the pool works one ticket at a time, which keeps the dispatcher's one-run-per-agent invariant (`src/dispatch.rs:1052`). Tickets are handed out oldest first, to whichever pool agent is free. New stage key: `max_parallel` (default: the pool size). A stage with a single `role` and `max_parallel` unset behaves exactly as today.

The stage's **reviewers** stay single agents. Their review runs queue per agent in the dispatcher, but each one runs in its ticket's worktree (2.2). So Ren reviewing #12 and then #15 is correct, if serial. To make reviews parallel, list more reviewers, or (later) allow a reviewer pool. Fix rounds go back to **the agent that did the ticket**, which is recorded per ticket. They don't go to whoever is free.

**Rejected: a pool of copies of one agent (`parallel = 3`).** Everything is keyed by agent id: the dispatcher's active run and queue (`src/dispatch.rs:1052-1054`), `/cancel` (`:1094`), the Claude hooks' `--agent` (`:167-190`), `HAKONIWA_AGENT_ID` (`:1350`), the last-session map, and one avatar per agent in the office. Copies would need synthetic ids (`mina#2`) all through that code, plus avatars that appear and disappear. Named agents need none of that, and they fit the "virtual office" picture. Copies can come later as sugar that expands to named agents.

### 2.2 Where: worktree and branch per ticket (question 2)

**Recommendation (PROPOSAL):**

| | Value | Why |
|---|---|---|
| Path | `<worktrees.dir>/issue-<n>`, default `.worktrees/issue-<n>` | Keyed by ticket, not agent. The reviewers and fix rounds use the same folder, and the agent can change on a restart if the pool changed. The issue's `.worktrees/<agent>-<ticket>` would rename the folder in that case. |
| Branch | `hakoniwa/issue-<n>` | Already `ship.rs`'s name (`src/ship.rs:26-28`). The issue's `hakoniwa/<ticket>` is dropped so there is one name. |
| Base | `origin/<default>` after `git fetch origin <default>` | The same base `prepare` uses (`src/ship.rs:112-124`), but **not stacked**: parallel tickets can't build on each other. |
| Create | `git worktree add -b hakoniwa/issue-<n> <path> origin/<default>`. If the branch already exists: `git worktree add <path> hakoniwa/issue-<n>` | `-b` refuses an existing branch; `-B` would reset it, and that could throw away a branch with an open PR (git-worktree.adoc:196-202). The existing-branch case follows `ensure_worktree`'s pattern (`src/dispatch.rs:915-930`). |
| Lock | `--lock --reason "hakoniwa #<n>"` while in flight | Locked worktrees are not pruned, moved or removed by accident. `--lock` does it "without a race condition" (git-worktree.adoc:118-123, :245-248). |

New pieces: `RunSpec` gets an explicit `folder` (used as-is, never made by `ensure_worktree`) and an `env: Vec<(String, String)>`. `RunAction::Run` carries both, so the shell's `spec_for` call (`src/main.rs:250`) can override the agent's own `worktree` for pipeline runs. Ticket worktree creation and setup move into a worker beside `Shipper` (`src/ship.rs:202-236`). The app core keeps doing no I/O.

Hakoniwa adds `/.worktrees/` (or the configured `dir`) to the main checkout's `.git/info/exclude`, with the existing `exclude_from_git` (`src/dispatch.rs:935-966`). Then `?? .worktrees/` no longer makes the main checkout look dirty.

**The shared team worktree stays** for non-parallel stages (spec, tickets, QA). A parallel stage doesn't touch it, so `prepare`'s "uncommitted changes" refusal (`src/ship.rs:105-110`) doesn't apply. What a parallel stage needs instead is a clean ticket worktree, which a fresh one always is.

### 2.3 Setup step and `setup_completed` (owner's point 1)

A fresh worktree has no dependencies and no gitignored files such as `.env`. Claude Code's own docs say this about their worktrees: "A worktree is a fresh checkout, so initialize your development environment there" (code.claude.com worktrees page, line 48; `.env` at line 235, VERIFIED).

**Recommendation (PROPOSAL):**

1. `[worktrees] setup = "<shell command>"` runs as `sh -c` in the ticket worktree, with the ticket env (2.4), before the work run. It counts against `max_parallel_runs`. Its output goes to the log under the ticket.
2. `[worktrees] copy = [".env", ".env.local"]` copies these gitignored files from the main checkout first, like Claude Code's `.worktreeinclude`. This is optional.
3. The ticket state moves through `creating → setting_up → ready`. `setup_completed: true` is saved (and `pipeline.json` written) only after setup exits 0. With no `setup` configured, it is `true` as soon as the worktree exists.
4. If setup fails, that ticket is held (2.7). The other tickets carry on.

**On restart, by recorded state:**

| Recorded | Folder on disk | Action |
|---|---|---|
| no worktree yet | — | Create it as new. |
| `setup_completed: false` | any | `git worktree remove --force <path>` (if present), `git worktree prune`, recreate from the **recorded base commit**, run setup again. This is safe because no agent run has started: work only starts after `setup_completed` is `true`. |
| `setup_completed: true` | present, on the recorded branch | Reuse it. Rerun the ticket's pending run there. |
| `setup_completed: true` | missing | `git worktree prune`, then `git worktree add <path> hakoniwa/issue-<n>` (the branch still has any commits), set `setup_completed: false`, run setup. Uncommitted work is gone; log a warning. |

Rejected: re-running setup in place when `setup_completed` is false. That needs every project's setup to be idempotent after any interruption, and a half-written `node_modules` or `target/` isn't. Rebuilding the worktree is the only option that is always safe.

### 2.4 Per-ticket env, ports, dev DB and compose project (owner's point 3)

**Slots (PROPOSAL).** Each ticket in flight takes the lowest free **slot** `s` in `0..max_parallel_runs`. The slot is saved, so a restart gets the same ports and names back. The ticket's env, given to its setup command, work run, reviews, fix rounds and integration (2.6):

| Variable | Value |
|---|---|
| `HAKONIWA_TICKET` | `12` |
| `HAKONIWA_BRANCH` | `hakoniwa/issue-12` |
| `HAKONIWA_WORKTREE` | absolute path of the ticket worktree |
| `HAKONIWA_SLOT` | `s` |
| `HAKONIWA_PORT_BASE` | `port_base + s * port_block` (defaults `20000`, `10`) |
| `HAKONIWA_PORT_COUNT` | `port_block` |
| `COMPOSE_PROJECT_NAME` | `<project>-issue-12`, lower-cased, with anything outside `[a-z0-9_-]` replaced by `-` |
| `HAKONIWA_DB_NAME` | `<project>_issue_12` (same rules, `_` separator) |
| user extras | `[worktrees.env]`, with `{ticket}`, `{slot}`, `{port_base}`, `{db_name}`, `{compose_project}` expanded by Hakoniwa (not by a shell) |

The same values are also written to `<worktree>/.hakoniwa/ticket.env` (git-excluded). A human, a script, or a tool whose shell doesn't inherit the harness's env can then `source` it. Whether each harness's shell tool passes on the env its process got is **UNVERIFIED** for Claude Code, Gemini CLI, `agy`, Codex and OpenCode. The file is the fallback.

**Why a compose project name.** Compose "uses a project name to isolate environments from each other", including "multiple copies of a single environment … for each feature branch" (docker/docs `content/manuals/compose/how-tos/project-name.md:21-23`, VERIFIED). Containers are named `<project>-<service>-1` (`…/environment-variables/envvars.md:52`, VERIFIED). `COMPOSE_PROJECT_NAME` outranks a top-level `name:` in the compose file, but not `-p` (`project-name.md:34-39`, VERIFIED). So setting it beats a hard-coded `name:`, which the worktree's folder name alone would not. Names may hold only lowercase letters, digits, `-` and `_` (`project-name.md:29-31`, VERIFIED), hence the sanitising. A project name does **not** change *published host* ports: two projects that publish the same host port still collide. (UNVERIFIED in the docs read; it follows from one listener per address and port.) The compose file has to use `${HAKONIWA_PORT_BASE}` for those. Compose interpolates `${VAR}` and `${VAR:-default}` from the environment (`content/reference/compose-file/interpolation.md:12-20`, VERIFIED).

**Why fixed port blocks, not "bind port 0".** `TcpListener::bind` on port 0 asks the OS for a free port, and `local_addr` reports it (rust-lang/rust@1.97.0 `library/std/src/net/tcp.rs:790-792`, VERIFIED). But the port is only held while the listener lives. Hakoniwa would have to drop it before the ticket's server binds, and in that gap anything else can take it. (UNVERIFIED as a std statement; it follows from the API.) An OS-chosen port is also one port, not a contiguous block, and it changes on every restart. **Recommendation:** use deterministic blocks per slot, and when a slot is taken, probe each port in its block with `TcpListener::bind(("127.0.0.1", p))`. A slot with a busy port is skipped and the next slot is used. The probe has the same gap, but blocks owned by Hakoniwa can't collide with each other. They can only collide with outside programs, and the probe catches those that are already running.

**Dev databases.** Hakoniwa only hands out names. The project's `setup` creates the DB (for example `createdb "$HAKONIWA_DB_NAME"` or `docker compose up -d`). An optional `[worktrees] teardown` runs before the worktree is removed (for example `docker compose down -v`). (PROPOSAL)

**Reviewers and QA get the same env.** Reviews and fix runs for ticket N are built from ticket N's record (folder + env), not from the reviewer's `[[agents]] worktree`. This also fixes the latent problem in 1.3. A later non-parallel QA stage runs in the integration worktree with the integration slot's env (2.6).

### 2.5 Limits: machine cap, pool, budget (question 4, owner's point 4)

**Keys (PROPOSAL):**

- `[studio] max_parallel_runs`: the most processes Hakoniwa runs at once, of any kind: agent runs (pipeline and `/run`), setup and teardown commands, the integration suite. Default: `max(1, available_parallelism / 2)`. Each ticket usually starts its own build and test processes, so one slot per core over-commits. Agent runs over the cap wait in a global FIFO, in front of the per-agent queues.
- `[[pipeline]] max_parallel`: how many of this stage's tickets may be in flight. Default: the pool size.
- Tickets in flight = `min(pool agents free, max_parallel, free machine slots)`. A ticket holds its **port slot** from creation until its worktree is removed. It holds a **run slot** only while something of its own is running, so a ticket waiting for a reviewer doesn't block a new ticket from starting.

`std::thread::available_parallelism` is "a simplified approximation". On Linux it "may overcount … when limited by a process-wide affinity mask or cgroup quotas" if those can't be read, and on any target it "may overcount … in a VM with CPU usage limits". It can also return an error (rust-lang/rust@1.97.0 `library/std/src/thread/functions.rs:619-694`, the doc comment of `available_parallelism`, VERIFIED). On error, fall back to `1` and log it. **std has no API for free memory**, so the default can't count RAM. Memory-heavy projects must set `max_parallel_runs` by hand. A Linux-only `/proc/meminfo` check is an open question.

**Budget (PROPOSAL).** Today `budget_usd` only changes a colour (1.6). With parallel tickets, spending grows N times faster, so: once `total_usage().cost_usd >= budget_usd`, no new ticket and no new fix round starts. Runs already going finish. The stage then holds at the gate with "budget spent: N tickets not started". Cost only counts what harnesses report in their streams. Hakoniwa has no vendor rate-limit data, so none is assumed. A rate-limited run fails like any failed run (2.7).

**Harness concurrency.** Claude Code documents running parallel sessions in separate worktrees (code.claude.com `common-workflows` "Run parallel sessions with worktrees", line 467; worktrees page, VERIFIED). Whether Gemini CLI, `agy`, Codex and OpenCode handle several headless sessions at once on one account without sharing state is **UNVERIFIED**. Hakoniwa never runs two sessions of the *same agent* at once anyway (2.1).

### 2.6 Merging: the ordered integration step (question 3, owner's point 2)

**Recommendation (PROPOSAL):** each ticket ends on its own branch. Nothing is merged while tickets are still in flight. Once every ticket has settled (passed, or held and answered), the stage enters a new `Phase::Integrate`:

1. Create (or reset) worktree `.worktrees/integration` on branch `hakoniwa/integration`, from the same `origin/<default>` commit the tickets started from. It takes its own slot and env (`HAKONIWA_TICKET=integration`).
2. Commit whatever a ticket left uncommitted, in its own worktree, as `ship` does today (`src/ship.rs:136-146`).
3. Merge the passed ticket branches **in ticket-number order** (the order they were listed, `src/app.rs:1607`) with `git merge --no-ff hakoniwa/issue-<n>`. A branch can't be checked out in two worktrees: `worktree add` refuses one that is "checked out anywhere else" (git-worktree.adoc:95-97), and so do `git switch` (git-switch.adoc:181-185) and `git branch -f` (VERIFIED (local test)). That is why the integration worktree **merges** the ticket branches and never checks them out.
4. Run `[worktrees] test` (the full suite) in the integration worktree, after `setup`, with the integration env.
5. Outcomes:
   - **All merge and the suite passes.** The stage's result lists the tickets, their branches and "integration passed at `<sha>`". With `ship = true`, Hakoniwa pushes each ticket branch and opens **one PR per ticket into the default branch**, in order. Each body says "merge in this order: #12, #15, #17; integration of all of them passed at `<sha>`". Then the stage's gate.
   - **Merge conflict at ticket k.** A conflict stops the merge with the conflict left in place (git-merge.adoc:49-53). Hakoniwa runs `git merge --abort` and records `conflict: k` with the conflicting paths from `git diff --name-only --diff-filter=U`, collected before the abort. Then it **holds at the gate**: "#17 conflicts with #12 in src/app.rs". **Y** goes on without #k: the tickets before it are integrated and shipped, and #k keeps its `ready-for-agent` label, so the next `/pipeline` picks it up on top of the merged work. **N** stops the chain. Worktrees and branches stay.
   - **Suite fails.** Hold, with the test output's tail. Y goes on anyway, and the PR bodies say the integration suite failed. N stops.
6. Later (not v1): send a conflicting ticket back to its agent as a "rebase round" in its own worktree, on top of `hakoniwa/integration`.

**How this relates to `ship.rs`.** Serial `ship` (one ticket at a time, stacked PRs) stays exactly as it is when `max_parallel = 1` and the stage has one agent. With parallelism, ship changes in four ways:

- `prepare` is replaced by per-ticket worktree creation.
- `ship()` runs in the ticket's worktree with `base_branch = <default>`. `git switch -C hakoniwa/issue-<n>` while already on that branch in that worktree works (VERIFIED (local test)), so `ship()` can be reused as is.
- The PRs aren't stacked.
- Shipping happens after integration, not per ticket. A ticket is never shipped before the set it belongs to is known to merge and pass.

**Rejected:**

- Merging inside the stage as tickets finish. That hides conflicts in whichever run merges second, and it serialises the stage again.
- Stacked PRs for parallel tickets. A ticket can't stack on one that started at the same time.
- Handing on only the list of branches with no integration. The conflict and the full-suite failure would only surface at merge time on GitHub.

### 2.7 Failure policy under parallelism (PROPOSAL)

Today one failed run fails the stage and cancels everything (1.1). With N tickets in flight, that throws away N−1 good runs. Instead:

- A failed work, fix or setup run for ticket k marks **that ticket** `failed` (with the reason) and frees its slot. The others carry on.
- When everything has settled, failed tickets are listed at the hold gate, as held reviews are today (`chain.held()`, `src/pipeline.rs:323-337`). Y goes on without them. N stops.
- A failed review run still counts as "no verdict", which means "you decide", as today.
- `/pipeline stop` cancels every chain run. Cancel needs to become per run tag, not per agent (`src/dispatch.rs:1094`), so it doesn't drop an agent's unrelated `/run` prompts.

## 3. Proposed `hakoniwa.toml`

```toml
[studio]
budget_usd = 20.0
max_parallel_runs = 4          # machine cap: every agent run, setup and test at once (default: cores / 2)

[worktrees]                    # used by per_ticket stages with more than one ticket in flight
dir = ".worktrees"             # ticket worktrees go to <dir>/issue-<n>; the integration one to <dir>/integration
copy = [".env"]                # gitignored files copied from the main checkout before setup
setup = "cargo fetch"          # once per new worktree, with the ticket env; setup_completed after exit 0
teardown = "docker compose down -v --remove-orphans"   # before a worktree is removed
test = "cargo test --all"      # the integration step's full suite
port_base = 20000              # slot s gets ports port_base + s*port_block ..
port_block = 10

[worktrees.env]                # extra per-ticket env; {…} expanded by Hakoniwa
DATABASE_URL = "postgres://localhost:5432/{db_name}"
APP_PORT = "{port_base}"

[[agents]]
id = "kai"
name = "Kai"
role = "/tdd"
harness = "codex"
worktree = ".worktrees/kai"    # only for /run; pipeline ticket runs use the ticket's worktree

[[pipeline]]
name = "tdd"
role = ["mina", "kai"]         # the pool: each works one ticket at a time
skill = "tdd"
per_ticket = true
max_parallel = 2               # tickets in flight (default: pool size), also capped by max_parallel_runs
reviewers = ["ren"]            # runs in each ticket's worktree, with its env
max_fix_rounds = 2
ship = true                    # after integration passes: one PR per ticket into the default branch
```

Validation (PROPOSAL): `max_parallel >= 1`. A list `role` needs `per_ticket`. `max_parallel > 1` or a list `role` needs `[worktrees]` (for `dir` at least). Each pool agent needs a harness. `ship` with parallelism needs `[worktrees] test`, or an explicit `test = ""` to skip the suite.

## 4. Proposed `pipeline.json` per-ticket state

`STATE_VERSION` goes to `2`. A v2 binary reads v1 files: every new field is `#[serde(default)]`. An old binary refuses a v2 file (`src/pipeline.rs:510-516`) instead of ignoring the unknown fields and resuming wrongly.

```jsonc
{
  "v": 2,
  "input": "fix the login timeout",
  "stage": 2,
  "phase": "main",                    // + "integrate"
  "base": { "branch": "main", "commit": "0f3c…" },   // origin/<default> when the stage listed its tickets
  "tickets": [
    {
      "number": 12, "title": "Add a parser",
      "agent": "mina",                // who works it; fix rounds go back here
      "worktree": "/abs/project/.worktrees/issue-12",
      "branch": "hakoniwa/issue-12",
      "setup_completed": true,
      "slot": 0,
      "env": {                        // exactly what every run for this ticket got
        "HAKONIWA_TICKET": "12", "HAKONIWA_SLOT": "0",
        "HAKONIWA_PORT_BASE": "20000", "HAKONIWA_PORT_COUNT": "10",
        "COMPOSE_PROJECT_NAME": "hakoniwa-issue-12", "HAKONIWA_DB_NAME": "hakoniwa_issue_12"
      },
      "state": "review",              // queued | creating | setting_up | work | review | fix | passed | held | failed | integrated | shipped
      "tag": null,                    // the work/fix run's tag while it is out (as today)
      "result": "…",
      "rounds": 1,                    // fix rounds done (as today, flattened Review)
      "findings": [["ren", "… Verdict: block"]],
      "held": null, "passed": false,
      "failed": null,                 // why, when state = failed
      "pr": null                      // PR URL once shipped (as today)
    }
  ],
  "integration": {
    "worktree": "/abs/project/.worktrees/integration",
    "branch": "hakoniwa/integration",
    "setup_completed": true,
    "slot": 2,
    "merged": [12, 15],
    "conflict": { "ticket": 17, "paths": ["src/app.rs"] },
    "test": null,                     // "passed" | "failed: <tail>"
    "tag": null
  },
  "waiting": [ { "tag": "pipeline:2:31", "agent": "ren", "kind": "review", "ticket": 15, "prompt": "…" } ],
  "serial": 31
}
```

`waiting[].ticket` (it exists today, `src/pipeline.rs:55-57`) is enough to find a run's folder and env, because they live on the ticket. Nothing per-run needs saving beyond what is there now.

## 5. Restart, cleanup and failure modes

**Restart (PROPOSAL)**, extending `resume_pipeline` (`src/app.rs:1482-1537`):

1. `git worktree prune` once, to drop entries whose folders were deleted (git-worktree.adoc:51-56, :132-140).
2. For each ticket not `passed`, `held`, `failed` or later: repair its worktree by the table in 2.3. Re-take its recorded slot. If a port in the block is now busy, log a warning and keep the slot anyway, since the ticket's own service from before the restart may still hold it.
3. Rerun its `waiting` runs in its folder with its env, as `resume_pipeline` does today (fresh sessions, like every pipeline run, `src/app.rs:1680`). An interrupted work run leaves partial edits in the worktree, and the rerun starts on top of them. That is the same as today in the shared folder.
4. Start new tickets up to the caps.
5. In `integrate`: recreate the integration worktree from `base.commit` and replay the merges. Merges are deterministic, so a restart mid-merge is safe.

**Cleanup (PROPOSAL).**

- After a ticket ships, or after integration if not shipping: run `teardown`, unlock, then `git worktree remove <path>`. This refuses a worktree with modified or untracked files, which is a useful guard (git-worktree.adoc:142-147, :192-193). Files excluded through `info/exclude`, such as Hakoniwa's skill copies and `ticket.env`, don't block it (VERIFIED (local test)).
- Held, failed and conflicting tickets keep their worktree and branch for you to inspect.
- `/pipeline clean` removes the worktrees of the chain that ended, with `--force` only when you ask for it. The branches stay. Deleting `hakoniwa/issue-<n>` is up to you or GitHub, after the merge.

**Built (step 7):**
- A shipped ticket's worktree is torn down and removed once its pull request is open. A non-shipping parallel stage removes each integrated ticket's worktree once its integration is done (or once you go on past a failed suite). The integration worktree stays for the stages after it.
- `/pipeline clean` runs only when no chain is running. It removes every `issue-<n>` and `integration` worktree under `[worktrees] dir`, each after `teardown` with the env from its own `ticket.env`. Other worktrees are left alone. One with changes, or whose teardown failed, is kept and named. `--force` removes it anyway (`git worktree remove --force`, past a failed teardown).

**Failure modes:**

| Failure | Handling |
|---|---|
| Half-ready worktree (restart during setup) | `setup_completed: false` leads to remove, prune, recreate and set up again (2.3). |
| Worktree folder deleted by hand | `prune`, then re-add on the existing branch; committed work survives (2.3). |
| `hakoniwa/issue-<n>` checked out elsewhere (in your main checkout, say) | `worktree add` refuses (git-worktree.adoc:95-97, :179-185). Fail **that ticket**, naming the other worktree from `git worktree list --porcelain`. Never use `--force`, which would let two checkouts move one branch. |
| Branch exists from an earlier run | Reuse it (`worktree add <path> <branch>`), never `-B`. The ticket's prompt says the branch already has commits. |
| Port collision with an outside program | The block probe skips that slot. One found after start shows up in the ticket's own run output, and the ticket env makes it easy to trace. |
| Two tickets edit the same files | They can't interfere in flight (separate worktrees). The ordered integration step catches the conflict and holds with the paths (2.6). |
| Several worktrees each run a full build | Bounded by `max_parallel_runs`. Shared caches (cargo's registry, npm's cache) are per user, not per worktree, so only the build output is duplicated. (UNVERIFIED for each tool.) |
| A run fails or is rate-limited | That ticket fails, the others go on, and you decide at the hold gate (2.7). |
| Budget spent | No new tickets or fix rounds; hold with the count left (2.5). |
| A reviewer's own `worktree` differs from the implementer's | Can't happen for ticket reviews any more: reviews run in the ticket's folder (2.4). |

## 6. Acceptance criteria

From #70, plus the owner's reply:

- [x] With a pool of N agents and `max_parallel = N`, N tickets run at once, up to `[studio] max_parallel_runs`. Each runs in `.worktrees/issue-<n>` on `hakoniwa/issue-<n>`.
- [x] Reviews and fix rounds for ticket N run in ticket N's worktree with ticket N's env, whatever the reviewer's own `worktree` is. Fix rounds go back to the agent that did the ticket.
- [x] Each ticket's setup command runs once, with its env, before its work run. `setup_completed` is saved only after it succeeds.
- [x] Each in-flight ticket has distinct `HAKONIWA_PORT_BASE`, `COMPOSE_PROJECT_NAME` and `HAKONIWA_DB_NAME`, and they stay the same across a restart.
- [x] `max_parallel_runs` defaults from `available_parallelism` and caps agent runs, setup commands and the integration suite together.
- [x] After all tickets settle, the integration step merges their branches in ticket order and runs the full suite. A conflict or failure holds at the gate, naming the ticket (and the paths, for a conflict).
- [x] With `ship = true`, PRs open only after integration passes or you answer Y: one per ticket, into the default branch, not stacked.
- [x] A restart resumes every ticket still out. A ticket with `setup_completed = false` gets a rebuilt worktree. A ticket with `true` keeps its worktree and reruns its pending run there.
- [x] One ticket's failed run fails only that ticket. The stage holds at the end with the failures listed.
- [x] A single-agent `per_ticket` stage without `max_parallel` behaves exactly as today, including serial `ship` with stacked PRs.

**Added after step 8:** a new chain doesn't know that an earlier one set a kept worktree up, and used to remove it with its uncommitted work. A marker in the worktree's git folder now says that its setup finished. What such a worktree holds is committed to the ticket's branch before it is made again, or it is kept and the ticket fails when that isn't safe.

## 7. Implementation order (PR-sized)

1. **Run folder and env override.** `RunSpec.folder` and `RunSpec.env`, carried on `RunAction::Run`, plus per-tag cancel in the dispatcher. No behaviour change. Tests: a run with an override folder doesn't call `ensure_worktree`, and the env reaches the fake harness (the existing fake scripts print `$(pwd)` and env, `src/dispatch.rs:1743-1767`).
2. **Reviews in the worker's folder.** Ticket reviews and fixes use the ticket's recorded folder. Until step 3, that is the stage agent's folder. This fixes the latent reviewer-worktree problem (1.3) on its own.
3. **Ticket worktrees and setup.** `[worktrees]` config, a `Worktrees` worker beside `Shipper` (create from `origin/<default>`, copy, setup, lock, remove), the per-ticket `worktree`/`branch`/`setup_completed` fields, `STATE_VERSION = 2`, the restart table in 2.3. Still one ticket at a time.
4. **Slots and env.** Slot allocation with the port-block probe, the env table, `ticket.env`, `[worktrees.env]` expansion, and teardown.
5. **The pool and the caps.** `role` as a list, `max_parallel`, `[studio] max_parallel_runs` with a global FIFO in the dispatcher, the budget stop, and the per-ticket failure policy (2.7).
6. **The integration step.** `Phase::Integrate`, ordered merges, the `test` command, holds on conflict or failure.
7. **Parallel ship.** Reuse `ship()` per ticket worktree into the default branch after integration, with the "merge in this order" PR body. Then cleanup and `/pipeline clean`. **Built:**
   - pull requests open one at a time, in merge order, each into the default branch (not stacked);
   - each body names the merge order, the integration commit and how the suite went;
   - a restart while they open goes on with those not yet open, without integrating again;
   - a parallel `ship` stage needs `[worktrees] test` (or `test = ""`) at load.
8. **Docs.** README pipeline section, `docs/cookbook.md`, and the `hakoniwa.toml` comments. **Built.**

## 8. Open questions for the owner

1. Pool only (`role = [..]`), or do you also want `parallel = 3` copies of one agent soon? Copies need synthetic agent ids and avatars (2.1).
   **Answered (step 5):** a named pool only. Copies may come later as sugar over named agents.
2. Integration *inside* the per_ticket stage (`Phase::Integrate`, as proposed), or as its own `[[pipeline]]` stage kind with no agent? A separate stage reuses the gate code, but it needs a stage with no `role`.
   **Answered (step 6):** inside the stage. A parallel stage always integrates once its tickets settle (after you answer any held or failed tickets). Built:
   - `Phase::Integrate`;
   - `.worktrees/integration` on `hakoniwa/integration`, with its own slot and env (`HAKONIWA_TICKET=integration`) and `setup`;
   - each ticket's leftovers committed, then merges in ticket order;
   - `[worktrees] test` (unset or `""`: no suite), under `max_parallel_runs`.

   Each integration starts again from the up-to-date default branch, so a restart or a Y after a conflict replays it.
3. On conflict, is "Y = go on without the conflicting ticket, which keeps `ready-for-agent`" right? Or should a conflict always send the ticket back to its agent for a rebase round on top of the integration branch?
   **Answered (step 6):** go on without it. The conflicting ticket's issue stays open, and its worktree and branch stay. Its branch still starts from the old default branch, which the hold, the stage's result and the docs say. The rebase round is #110.
4. Should a non-parallel QA stage after a parallel stage run in the integration worktree automatically? Proposed: yes, when the previous stage integrated.
   **Answered (step 6):** yes. Every later stage that doesn't work tickets runs there (work, reviews and fixes), with the integration's env, until a later `per_ticket` stage.
5. Default `max_parallel_runs`: `cores / 2`, or a fixed small number (2)? Should a Linux-only free-memory check exist, given that std can't see memory?
   **Answered (step 5):** `max(1, available_parallelism / 2)`, falling back to 1. No memory check; memory-heavy projects set it by hand.
6. Should spending the budget stop new work (proposed), or stay a warning as today?
   **Answered (step 5):** stop new work. Built in step 5 with the pool (`role` as a list, `max_parallel`), `[studio] max_parallel_runs` (one cap shared by the dispatcher's FIFO and the worktree worker's setup and teardown), the budget stop (no new ticket in a parallel stage, no fix round in any stage), the per-ticket failure policy (2.7) and per-tag cancel for `/pipeline stop`. Not yet: the budget stop for a serial `ship` stage's next ticket. (`ship` with parallelism came in step 7.)
7. Should the per-ticket env also set a conventional `PORT`? It helps simple apps, but it could override a `PORT` the project sets on purpose.
   **Answered (step 4):** no. Hakoniwa sets only `HAKONIWA_PORT_BASE` and `HAKONIWA_PORT_COUNT`. A project that wants `PORT` maps it with `[worktrees.env] PORT = "{port_base}"`. Built in step 4: the env table in 2.4, `ticket.env`, `[worktrees.env]`, the port-block probe (a busy slot is skipped and remembered), `port_base`/`port_block`, and `teardown` (before a worktree is removed or made again; a failed one keeps the worktree). Slots are not yet capped by `max_parallel_runs`, which comes with the parallel scheduler.
8. Keep ticket worktrees under the repo (`.worktrees/`, excluded via `info/exclude`) or outside it (`../<repo>.worktrees/`)? Outside avoids tools that scan the repo tree picking up N copies of it.
   **Answered (step 3):** under the repo, `<dir>/issue-<n>` with `dir = ".worktrees"` by default, excluded via `info/exclude`. Ticket worktrees are opt-in: only a `[worktrees]` section turns them on, so a config without one behaves as before. With `ship`, each ticket's worktree starts from the ticket before's branch, so the pull requests still stack.

## Sources

Repo (all at `c514366`, `planktonsoft/hakoniwa`):

- `src/pipeline.rs`: `Phase` 21-32, `Pending` 47-58, `Review` 105-119, `TicketRun` 175-193, `PipelineState` 209-243, `current_ticket`/`last_shipped` 292-299, `held` 323-337, `SHIP_NOTE`/`ship_review_note`/`pr_body` 341-372, `state_file`/`save`/`load` 474-518, `STATE_VERSION` 15.
- `src/dispatch.rs`: module doc 1-19, `RunSpec` 67-81, `spec_for` 85-100, `hook_settings` 167-190, `UsageStats` 285-312, `agent_folder` 875-880, `ensure_worktree` 885-932, `exclude_from_git` 935-966, `Dispatcher` 1047-1060, `submit` 1081-1091, `cancel` 1094-1106, `spawn` env 1347-1351, `Drop` 1505-1509.
- `src/app.rs`: `RunAction` 78-103, `total_usage` 343-349, `resolve_agent` 533-557, `stage_agent` 1414-1430, `resume_pipeline` 1482-1537, `begin_stage` 1540-1577, `apply_ticket_list` 1596-1660, `dispatch_stage_run` 1663-1683, `stage_run_ended` 1746-1801, `start_review` 1813-1853, `review_done` 1856-1921, `check_settled` 1924-1953, `continue_tickets` 1958-1999, `ship_current` 2001-2034, `apply_ship_answer` 2037-2091, `open_hold` 2115-2147, `gate_answered` 2192-2229, `fail_stage` 2248-2257, `cancel_chain_runs` 2321-2327.
- `src/ship.rs` 1-236 (module doc 7-14, `branch_name` 26-28, `prepare` 103-126, `ship` 129-199, `Shipper` 202-236). `src/tickets.rs` 19, 30-42. `src/config.rs` 255-280, 328-329, 426, 614-625, 714-724. `src/main.rs` 194-201, 239-267, 299-300. `src/ui.rs` 324-328. `hakoniwa.toml` 34, 51, 67, 92-99. `.gitignore`. `README.md` "Pipeline" and "Shipping tickets" (lines 311-366). `docs/cookbook.md` 145-147.
- History: #51 (`e75e764`, team lifecycle in `hakoniwa.toml`), #52 (`985cc62`, review loop), #62 (`a81eb2f`, skills at run start), #90 (`c514366`, ship tickets).
- Issue #70 and its two comments, read through `gh api repos/planktonsoft/hakoniwa/issues/70` and `/comments` on 2026-12-20.

git (`git/git@2b8f67cf026274450a444a363100d33b45040298`, fetched from raw.githubusercontent.com because git-scm.com was refused):

- `Documentation/git-worktree.adoc`: intro and auto-prune 25-61, `add` and "checked out anywhere else" 66-107, `lock` 118-123, `prune` 132-140, `remove` 142-147, `--force` 179-193, `-b`/`-B` 196-202, `--lock` 245-248. https://github.com/git/git/blob/2b8f67cf026274450a444a363100d33b45040298/Documentation/git-worktree.adoc
- `Documentation/git-switch.adoc`: `-C`/`--force-create` 73-80, `--ignore-other-worktrees` 181-185.
- `Documentation/git-merge.adoc`: a merge stops on conflict, and `--abort`, 49-60.
- Local tests with git 2.43.0: `switch -C` on the branch a worktree already has; `switch`, `worktree add` and `branch -f` refusing a branch used by another worktree; `?? .worktrees/` in the main checkout; `worktree remove` with excluded vs untracked files; `prune` of a deleted worktree.

Docker Compose (`docker/docs@093ee5b6fdaa0b986c53d67fcd24ba254d6459cb`, fetched from raw.githubusercontent.com):

- `content/manuals/compose/how-tos/project-name.md` 21-39. https://github.com/docker/docs/blob/093ee5b6fdaa0b986c53d67fcd24ba254d6459cb/content/manuals/compose/how-tos/project-name.md
- `content/manuals/compose/how-tos/environment-variables/envvars.md` 50-67 (container naming, precedence, allowed characters).
- `content/reference/compose-file/interpolation.md` 12-20, and `content/includes/compose/interpolation.md`.

Rust std (`rust-lang/rust` tag `1.97.0`, fetched from raw.githubusercontent.com, because the local toolchain has no `rust-src`):

- `library/std/src/net/tcp.rs` 785-834 (`TcpListener::bind`, port 0). https://github.com/rust-lang/rust/blob/1.97.0/library/std/src/net/tcp.rs
- `library/std/src/thread/functions.rs` 619-694 (`available_parallelism` docs and limits). https://github.com/rust-lang/rust/blob/1.97.0/library/std/src/thread/functions.rs

Claude Code docs (fetched 2026-12-20):

- https://code.claude.com/docs/en/common-workflows.md, "Run parallel sessions with worktrees" (line 467).
- https://code.claude.com/docs/en/worktrees.md: fresh checkout needs setup (line 48), `.worktreeinclude` for gitignored files (lines 233-237).

Not read / not relied on: git-scm.com (refused); docs.docker.com (the GitHub source was used instead); the official docs of Gemini CLI, Antigravity, Codex and OpenCode on running concurrent sessions (not looked up, so marked UNVERIFIED above).
