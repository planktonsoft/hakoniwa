# Hakoniwa cookbook

Short recipes for getting agents into the office. Each one says what to run and what you should see. Start with recipe 1, then pick the ones you need. The [README](../README.md) has the full reference.

You run Hakoniwa in one terminal and your agents in others, all from the same project folder: Hakoniwa watches the files in `.hakoniwa/` there.

## 1. Install and look around

```bash
brew install planktonsoft/tap/hakoniwa
```

Or, from a clone of this repository: `cargo install --path .`

Then try the demo, from any folder:

```bash
hakoniwa --demo
```

**You should see:** Sora, Mina and Ren working through a story: a spec, an approval, TDD, a review and QA, then a coffee break. When the approval bar shows up, press `Y` or `N`. Press `q` to quit. The demo reads no config and writes nothing.

## 2. Watch Claude Code work

From your project folder:

```bash
hakoniwa connect claude
```

This adds Hakoniwa's hooks to `.claude/settings.json` and creates `hakoniwa.toml` with one agent, `claude`. Then:

```bash
# terminal 1
hakoniwa

# terminal 2, same folder
claude
```

**You should see:** Claude in the Lounge at first. As soon as you give Claude a task, it walks to the whiteboard while it reads, the desk while it edits and the server rack while it runs commands. Each step is logged under ACTIVITY. When Claude finishes, it goes back to the Lounge.

To keep the hooks out of git, use `hakoniwa connect claude --local` (it writes `.claude/settings.local.json`). To connect every project at once, use `--global`. `hakoniwa disconnect claude` takes the hooks out again.

## 3. Answer Claude's permission prompts in Hakoniwa

```bash
hakoniwa connect claude --gate
```

**You should see:** when Claude asks to run a tool, it walks to the torii gate and the approval bar shows what it wants to do. `Y` allows it, `N` rejects it, and Claude carries on. If Hakoniwa is closed, or you don't answer within 120 seconds, Claude asks in its own terminal as usual.

`hakoniwa connect gemini --gate` and `hakoniwa connect antigravity --gate` work too. They ask about every edit and shell command except ones that only read, like `git status`, because neither tool tells Hakoniwa when it would ask you itself. To stop being asked about ordinary edits inside the project, set `edits = "allow"` under `[permissions]` in `hakoniwa.toml`. For Gemini, `N` blocks the call, but `Y` only lets it go on to Gemini's own rules. Start `gemini --yolo` so Hakoniwa is the only place it asks; `N` still blocks the call. With `--approval-mode auto_edit`, Gemini still asks again in its terminal before shell commands.

## 4. Watch Gemini CLI or Antigravity

```bash
hakoniwa connect gemini
hakoniwa connect antigravity
hakoniwa connect all              # Claude, Gemini and Antigravity together
```

- **Gemini CLI:** the hooks go into `.gemini/settings.json`. Run `gemini` in the folder as usual.
- **Antigravity** (the app or the `agy` CLI): the hooks go into `.agents/hooks.json`. **Trust the folder in Antigravity**, or it won't load them. Antigravity has no permission hook, so its agent never walks to the gate.

## 5. Two agents of the same kind

Name each one. The name you give becomes the character's id:

```bash
hakoniwa connect claude --agent dev
```

For a second Claude in the same project, set its id when you start it:

```bash
HAKONIWA_AGENT_ID=qa claude
```

**You should see:** two characters, `dev` and `qa`. A new id gets its own character automatically, with colours that stay the same every time. To choose its name, colours, station or hotkey yourself, add it to `hakoniwa.toml`:

```toml
[[agents]]
id = "qa"
name = "QA"
role = "qa"
station = "ServerRack"     # Whiteboard | DevDesk | ServerRack | ApprovalGate | Lounge
hotkey = "2"
outfit = "#8AE8A8"
```

## 6. Give an agent work from Hakoniwa

Hakoniwa can start Claude Code, Gemini CLI and Antigravity (`agy`) for you. An agent added by `hakoniwa connect claude`, `gemini` or `antigravity` is ready as it is: it has a `harness` line, so try `/run @claude …`, `/run @gemini …` or `/run @antigravity …`. For an agent you write yourself, give it that line (`"claude"`, `"gemini"` or `"antigravity"`):

```toml
[[agents]]
id = "dev"
name = "Dev"
role = "dev"
station = "DevDesk"
harness = "claude"
# worktree = ".worktrees/dev"   # optional: work on a branch of its own
```

Start `hakoniwa` and type into the prompt bar at the bottom:

```text
/run @dev fix the failing test in src/auth.rs
/resume @dev now add a regression test
/cancel @dev
```

**You should see:** `▶` next to Dev in TEAM while it works, and a line in ACTIVITY when it starts and when it finishes, with its answer. Claude's permission requests come to the approval bar. Answer with `Y`/`N`; a request nobody answers in 120 seconds is denied. You don't need `connect` for this.

Gemini doesn't ask: run headless, it denies every tool call that would need your approval (writing files and running shell commands, by default). Set `permission_mode = "accept-edits"` on the agent to let it edit files, and allow other tools in Gemini's own settings or policies. It also won't run in a folder it doesn't trust, so open `gemini` there once and trust it.

Antigravity doesn't ask either, the other way round: run headless, it uses its tools as its own permission settings allow, shell commands included, and nothing comes to the approval bar. Only give it work you'd let it do unattended.

From a script instead: `hakoniwa run --agent @dev "fix the failing test"`. It waits for the run and exits with 0 when the run succeeded.

## 7. Hand work from agent to agent

Add stages to `hakoniwa.toml`; a file made by `connect` ends with a commented-out example to start from. Each stage's `role` must be an agent with a `harness` Hakoniwa can start: `claude`, `gemini` or `antigravity` (recipe 6):

```toml
[[pipeline]]
name = "build"
role = "dev"
# skill = "tdd"            # optional: run a skill on the input

[[pipeline]]
name = "check"
role = "qa"
prompt = "Run the tests and try it out. Don't change the code; report what fails."
gate = true                # ask before finishing
```

Then, in the prompt bar:

```text
/pipeline fix the login timeout
```

For complete local configurations without GitHub (`per_ticket` or `ship`), see [`examples/`](../examples/README.md) — you can try one directly with `hakoniwa --config examples/local-team.toml` or copy it into your project as `hakoniwa.toml`.

To work through your GitHub backlog (for GitLab, see [below](#work-a-gitlab-projects-issues)), add `per_ticket = true` to a stage. It then runs once for each open issue labelled `ready-for-agent`, oldest first, and is done when they all are. An issue that another open issue blocks isn't started, unless the stage works the blocker first and the tickets build on each other; the log says so. It needs the GitHub CLI (`gh`), logged in, in the project folder. To work a single issue and the tickets filed under it, name it: `/pipeline start issue 67`. If a named issue has no `ready-for-agent` ticket, the log says why it can't be worked: it's closed or a pull request, it has sub-issues, it's labelled `wontfix`, `needs-info` or `ready-for-human`, it's blocked, or `gh` couldn't say. Those reasons are in the approval bar too when nothing named can be worked. A named issue that only lacks the label is asked about first: `Y` works it anyway, `N` works only the labelled ones (and fails the stage when there are none). Auto mode and `[A]` don't answer it for you, so label the issues first for an unattended run. Shipped, it keeps its labels. A closed ticket linked to its spec only in text isn't seen, so a finished spec whose tickets were linked that way reads as having no sub-issues.

To keep specs and tickets as files in your project instead of issues, set the source:

```toml
[studio]
tickets = "local"      # default: the issues of the project's forge
plans_dir = ".scratch" # the default
```

Run `/setup-matt-pocock-skills` once and pick local Markdown files as the issue tracker, so `to-spec` and `to-tickets` write `.scratch/<feature>/spec.md` and `.scratch/<feature>/issues/01-….md`. The `per_ticket` stage then works the tickets with `Status: ready-for-agent`, blockers first. Name the feature when several have such tickets: `/pipeline --from tdd auth`. When a ticket's work is merged, set its file to `Status: done`: until then, tickets it blocks may not start, and the next `/pipeline` works it again. The folder is kept out of git, so these files have no history, no backup, and nobody else sees them. The README's *Local tickets* section has every rule, and which harnesses can write there from a worktree. To work without tickets, use the configurations in [`examples/`](../examples/README.md).

To have each local ticket opened as a pull request (a merge request on GitLab, see below), add `ship = true` to the stage. A full `hakoniwa.toml`:

```toml
[studio]
tickets = "local"

[[agents]]
id = "mina"
name = "Mina"
role = "dev"
harness = "claude"
permission_mode = "auto"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"
permission_mode = "auto"

[worktrees]                # each ticket in its own folder; yours isn't touched

[[pipeline]]
name = "spec"
role = "dev"
skill = "to-spec"
gate = true                # read the spec before tickets are made from it

[[pipeline]]
name = "tickets"
role = "dev"
skill = "to-tickets"

[[pipeline]]
name = "tdd"
role = "dev"
skill = "tdd"
per_ticket = true
ship = true
reviewers = ["qa"]
```

1. `/pipeline let people reset their password` writes the spec and the tickets, then works each ticket, reviews it and opens its pull request. For tickets you already have, start at the last stage: `/pipeline --from tdd auth`.
2. Ticket 2 of `auth` arrives on branch `hakoniwa/plan-auth-2`, and its pull request holds the ticket's text. It closes no issue, even if the ticket says `Closes #5`.
3. Its file now says `shipped`, with `PR:` and `Branch:` lines under it:

   ```markdown
   **Status:** shipped
   PR: https://github.com/you/app/pull/7
   Branch: hakoniwa/plan-auth-2
   ```

4. Merge the pull requests in order, then change each merged ticket's `shipped` to `done`. Until you do, later pipelines skip it and the tickets that wait for it.

If the log warns that a ticket's file doesn't say it is shipped, set the three lines it gives in the file it names. Otherwise the next `/pipeline` works that ticket again.

On GitLab the same `hakoniwa.toml` opens merge requests, with `glab` instead of `gh`. For a full team to copy, see [`examples/gitlab-local-tickets.toml`](../examples/gitlab-local-tickets.toml).

1. Install [`glab`](https://gitlab.com/gitlab-org/cli) and log in: `glab auth login`. For a GitLab of your own, add its host: `glab auth login --hostname gitlab.example.org`. If `glab` isn't on your `PATH`, set `HAKONIWA_GLAB_BIN` to it.
2. A project whose `origin` is on `gitlab.com` or a host that starts with `gitlab.` is known to be on GitLab. For any other host, say so:

   ```toml
   [studio]
   tickets = "local"
   forge = "gitlab"
   ```

3. Merge the merge requests in order, and leave "Delete source branch" on: GitLab moves the next one onto the default branch only when the merge deletes the branch.

To finish each issue before the next one starts, add `ship = true` next to `per_ticket = true`. Each ticket is then worked on, reviewed and fixed, and then Hakoniwa commits it to its own branch, pushes it and opens a pull request that closes the issue. Only then does the next ticket start, on top of that work. The pull requests stack (each goes into the one before), so merge them in order. Anything uncommitted in the agent's folder when the stage starts is stashed first, and the log says how to get it back. If the commit, the push or `gh` fails once a ticket is done, the approval bar gives the reason and asks: `Y` tries only that step again, without running an agent, and `N` fails the stage.

To keep each issue's work apart, add a `[worktrees]` section. Each ticket then gets its own git worktree, `.worktrees/issue-<n>`, on branch `hakoniwa/issue-<n>`, and its work, reviews and fixes all run there. A fresh worktree has no dependencies and none of your gitignored files, so tell Hakoniwa what to copy in and how to set it up:

```toml
[worktrees]
copy = [".env"]
setup = "npm ci"
```

The setup runs once per new worktree, before the agent starts. If Hakoniwa stops during setup, the worktree is made again from scratch on the next start. With `ship = true` the pull requests still stack, and each worktree is removed once its pull request is open.

Each ticket also gets its own ports and names, so two tickets' dev servers, containers and databases don't clash. Its runs and setup get `HAKONIWA_PORT_BASE` (the first of 10 ports kept for it), `COMPOSE_PROJECT_NAME` and `HAKONIWA_DB_NAME`, among others, and the same values are in `.hakoniwa/ticket.env` in the worktree. Use them in your compose file (`"${HAKONIWA_PORT_BASE}:3000"`), or map them to the names your app reads, and clean up with `teardown`:

```toml
[worktrees]
setup = "npm ci && docker compose up -d"
teardown = "docker compose down -v"

[worktrees.env]
PORT = "{port_base}"
DATABASE_URL = "postgres://localhost:5432/{db_name}"
```

To work several tickets at once, give the stage a list of agents. Each takes the next ticket as soon as it is free, in its own worktree, so the `[worktrees]` section is needed:

```toml
[[pipeline]]
name = "tdd"
role = ["mina", "kai"]
skill = "tdd"
per_ticket = true
reviewers = ["ren"]
```

The list can also name a role: `role = ["dev"]` is every agent with the role `dev` and a harness, so a new dev joins without a change to the stage.

A ticket whose run fails doesn't stop the others: when they are all in, the approval bar lists what failed, and `Y` goes on without it. `[studio] max_parallel_runs` caps how many runs go at once across the whole office (half your cores unless you set it), and `[studio] budget_usd` stops new tickets and fix rounds once it is spent.

Then the stage merges the tickets' branches, in ticket order, in `.worktrees/integration`, and runs your full suite there. A QA stage after it runs in that worktree too, so it checks all the tickets together:

```toml
[worktrees]
setup = "npm ci"
test = "npm test"
```

If a ticket conflicts with the ones before it, or the suite fails, the approval bar asks. `Y` on a conflict integrates again without that ticket. Its issue stays open for a later `/pipeline`; bring its branch up to date with the default branch first. `Y` on a failed suite goes on anyway.

Without `ship`, the merged result is the branch `hakoniwa/integration`. Merge it yourself, and close the issues or take off their `ready-for-agent` label, before the next `/pipeline`: that one starts the branch over, and works every issue that still has the label.

Add `ship = true` to the pool stage and each integrated ticket gets its own pull request into the default branch. Each body says what order to merge them in. A shipping pool needs `test` (`test = ""` opens them without a suite). Each ticket's worktree goes once it's done with. When a chain has ended, `/pipeline clean` removes what is left (`--force` for worktrees with uncommitted changes); branches stay.

To have another agent review a stage's work and send it back until it is right, add `reviewers = ["qa"]` to the stage. Each reviewer ends its reply with `Verdict: block` or `Verdict: pass`. A block sends the work back to the stage's agent with the review, up to `max_fix_rounds` times (2 unless you set it). If it is still blocked after that, or a review has no verdict, the approval bar asks you whether to go on. Press `r` to read what the reviewers said and what the agent answered, round by round (`/reviews @agent` shows one agent's part). Reviews and fixes run where the work was done (the stage agent's folder, or the ticket's worktree), so a reviewer sees the changes even if it has a `worktree` of its own. A reviewer on a different harness from the stage's agent gives the most independent check.

To have a reviewer picked for you, name a role in a table: `reviewers = [{ role = "dev" }]` asks a dev other than the one who did the work. Add a `prompt` to say what that reviewer should look at; [A cross-functional team](#a-cross-functional-team) below has an example. The README's *Reviewers picked by role* has the rules.

Nits on a passing review are only handed on with the work, unless you add `nit_round = true` to the stage. Then a reviewer can end with `Verdict: pass with nits`, and the stage's agent gets those reviews once, to fix each nit or say why not, before the reviewers look again. The REVIEWS window (`r`) shows the answers under `Nit round`, and with `ship = true` the ticket's pull request shows them next to the nits, so nobody raises the same nit again. A second `pass with nits` passes, and the nit round takes no fix round. It costs up to two more rounds of runs for each piece of work, which is why it is off by default.

To see why a ticket was built the way it was, add `why = true` to a stage with `ship = true`. Its agent ends each reply with a short `## Why`: the goal, and up to three decisions with what was rejected. The pull request shows the newest one above "What was done", the message of the ticket's last commit keeps it for `git log`, and reviewers check that it is true of the work. It costs a slightly longer reply for each run of the stage's agent and a slightly longer review prompt, but no extra runs. A ticket whose agent gave none ships without it, and the log says `#42 Fix the login: no Why given`.

Every stage gets your input as the chain's goal. Give a stage a `skill` or a `prompt` that says what its part is; otherwise the `check` agent above might do the whole job again.

**You should see:** the PIPELINE panel step through `▶ build`, then `▶ check`. Each stage hands its result to the next. At a `gate` stage the approval bar asks whether to go on: `Y` continues, `N` stops. `/pipeline` on its own shows where it is, and `/pipeline stop` stops it. If you quit, it picks up at the same stage next time.

When the earlier stages have nothing left to do, such as for a ticket that is already written, start at a later one: `/pipeline --from tdd #153`. The stages before `tdd` are skipped.

To see where a pipeline's time went, run this in the project folder, also while it is still going:

```bash
hakoniwa metrics
```

It shows how long the last pipeline took, how long its agents spent on work, reviews, fixes and nit rounds, how long runs queued, how long it waited for your `Y` or `N`, and how many reviews blocked. That helps you choose `max_fix_rounds`, `nit_round` and `max_parallel_runs`. For an earlier pipeline, find its id with `hakoniwa metrics --list`, which shows every pipeline, newest first, and add it: `hakoniwa metrics 1798270200000`. To plot the figures or compare pipelines in a script, add `--json`, also with `--list`: `hakoniwa metrics --list --json | jq '.[] | [.input, .took_ms]'`. The README explains [each figure](../README.md#where-a-pipelines-time-went-hakoniwa-metrics).

Until you add stages, there is no PIPELINE panel, and `/pipeline` tells you to add some.

### Work a GitLab project's issues

Leave `tickets` out, and a `per_ticket` stage on a GitLab project works its open issues labelled `ready-for-agent`, lowest number first. With `ship = true`, each becomes a merge request that closes its issue.

1. Install [`glab`](https://gitlab.com/gitlab-org/cli) and log in with `glab auth login` (`--hostname gitlab.example.org` for a GitLab of your own). Check that `glab issue list --label ready-for-agent` works in the project folder.
2. Create the label `ready-for-agent` in the project (*Manage > Labels*).
3. Check that merging closes issues: *Settings > Repository > Branch defaults > Auto-close referenced issues on default branch*. GitLab does so only on a merge into the default branch, so merge stacked merge requests in order.
4. For `spec` and `tickets` stages that create the issues, tell the skills how. Save this in your project as `docs/agents/issue-tracker.md`, then commit and push it, so agents in worktrees have it too. (`/setup-matt-pocock-skills` can write a longer one: pick GitLab, then add the *For Hakoniwa* part.)

   ````markdown
   # Issue tracker: GitLab

   Issues and specs for this project are GitLab issues. Use the `glab` CLI for all of them. It
   finds the project from `git remote -v`.

   - **Create an issue**: `glab issue create --title "..." --description "..." --yes`, with
     `--label "..."` for a label. Use a heredoc for a description of several lines.
   - **Read an issue**: `glab issue view <number> --comments`, or `-F json`.
   - **List issues**: `glab issue list -O json --per-page 100`, with `--label "..."` to filter.
   - **Comment on an issue**: `glab issue note <number> --message "..."`.
   - **Add or remove a label**: `glab issue update <number> --label "..."` or `--unlabel "..."`.
   - **Close an issue**: `glab issue close <number>`.

   When a skill says "publish to the issue tracker", create a GitLab issue. When it says "fetch
   the relevant ticket", read the issue with its comments.

   ## For Hakoniwa

   - A spec is one issue. Don't label it `ready-for-agent`: it would be worked as a ticket.
   - Each ticket is an issue of its own, labelled `ready-for-agent`. Its description has the
     spec's number under a `## Parent` heading, as `#67`. An epic isn't a parent.
   - Create the tickets blockers first: they are worked lowest number first. Name what blocks a
     ticket under a `## Blocked by` heading.
   - End with the spec's number and the list of tickets, so the next stage can read them.
   ````

5. Run it: `/pipeline let people reset their password`. For issues you already have, name them or paste a link: `/pipeline --from tdd https://gitlab.com/you/app/-/issues/67` works #67 and the labelled issues filed under it. `/work_items/67` links work too.

Name an issue that isn't labelled, and Hakoniwa asks whether to work it anyway, as on GitHub, or says why it can't be worked.

Two things differ from GitHub. Hakoniwa doesn't read what blocks a labelled issue, so it works every one and warns. And an issue belongs to a parent only if its description says so.

### A cross-functional team

Two devs build tickets at the same time. The other dev, a QA agent and a security agent review each one, and each looks at something else:

```toml
[[agents]]
id = "mina"
name = "Mina"
role = "dev"
harness = "claude"
permission_mode = "auto"

[[agents]]
id = "kai"
name = "Kai"
role = "dev"
harness = "claude"
permission_mode = "auto"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"
permission_mode = "auto"

[[agents]]
id = "tara"
name = "Tara"
role = "security"
harness = "claude"
permission_mode = "auto"

[worktrees]
setup = "npm ci"
test = "npm test"          # needed to ship tickets worked in parallel

[[pipeline]]
name = "tdd"
role = ["dev"]             # the pool: every dev
skill = "tdd"
per_ticket = true
ship = true
max_parallel = 3           # one more than the devs, so neither waits for the other's review
reviewers = [
  { role = "dev", prompt = "Read the code for correctness and clarity. Don't run the test suite." },
  { role = "qa", prompt = "Run the test suite and check each acceptance criterion." },
  { role = "security", prompt = "Check input handling, paths and permissions. Don't run the test suite." },
]
```

The log shows who looks at a ticket Mina built:

```text
#12 review (dev) → Kai
#12 review (qa) → Ren
#12 review (security) → Tara
```

Only the QA agent runs the test suite, as a ticket's reviewers share its folder. A `prompt` says where to look first, not what counts: each reviewer is also told that anything else that must be fixed still blocks.

## 8. Use skills

```bash
hakoniwa skills add https://github.com/<owner>/<repo>
hakoniwa skills list
```

This installs the skills for Claude Code, Gemini CLI and Antigravity. In the prompt bar, type `/` to see every skill, and add `@agent` to say who should do it:

```text
/tdd add a parser for the config file @dev
```

## 9. Show anything else: scripts, CI, git hooks

Anything that can run a command can move a character:

```bash
hakoniwa emit --agent ci --station ServerRack --log "Running the test suite"
hakoniwa emit --agent ci --log "All green" --station Lounge
```

A script can also wait for your OK:

```bash
if hakoniwa gate --agent ci --summary "Deploy to production"; then ./deploy.sh; fi
```

It exits 0 on `Y`, 2 on `N`, and 3 when nobody answered. Every event field is in [docs/events.md](events.md).

## When something doesn't show up

| What you see | Try |
| --- | --- |
| The agent never moves | Run `hakoniwa` and the agent in the **same folder**. Check that `hakoniwa` is on the `PATH` the agent sees (`which hakoniwa`). |
| A second, unexpected character appears | The hook's id doesn't match an `id` in `hakoniwa.toml`. Connect again with the id you want (`hakoniwa connect claude --agent <id>`), and remove the extra `[[agents]]` entry from `hakoniwa.toml`. |
| `has no harness` in the log | Add `harness = "claude"`, `"gemini"` or `"antigravity"` to that agent (recipe 6). |
| A run fails with `skill 'x' not found` | An agent's `skills` names a skill Hakoniwa can't find. Install it with `hakoniwa skills add <git-url or folder>` or Claude's `/plugin`, or check the name with `hakoniwa skills list`. |
| The log says `Stashed N uncommitted files left in the folder` | An earlier stage, or you, left changes in the ship stage's folder. They're in a git stash: run the command in the log line (`git -C <folder> stash apply <commit>`) to get them back. |
| A `ship` stage fails with `stashing them failed` | Git couldn't stash the folder's changes (for example, no `user.name` is set). Commit or stash them yourself, then start the pipeline again. |
| The approval bar asks `couldn't open its pull request: … Try again?` | The ticket is done and reviewed, but git or `gh` failed. Press `v` for the whole reason. Wait out a rate limit, or put the cause right, then press `Y`: only the ship step is repeated. You can also quit and answer after a restart. `N` ends the pipeline, and running it again works the ticket again. |
| The approval bar asks `… replied, but the program exited with code 1. Go on with the reply?` | The agent finished and its harness reported no error, but its program exited with a non-zero code. Read the reply in its output, and look at its changes. `Y` goes on with its reviews and shipping; `N` fails the run. |
| `couldn't open its merge request: couldn't find 'glab': …` | Install [`glab`](https://gitlab.com/gitlab-org/cli), or set `HAKONIWA_GLAB_BIN` and start Hakoniwa again. For `glab mr … failed: …`, check that `glab mr list` works in the project folder (`glab auth login` first, with `--hostname` for a GitLab of your own). Then press `Y`: only the ship step is repeated. |
| `couldn't look up #67: …` or `couldn't tell #67's …` on a GitLab project | Check that `glab api graphql -f query='{ currentUser { username } }'` works in the project folder. When it says `GitLab found no such project`, update `glab`: older ones can't fill in the project's path. Or label the issue `ready-for-agent`, which needs no look-up. Then press `Y` or run `/pipeline` again. |
| `studio.tickets = "github" can't be used, as the project is on GitLab` at startup | Leave `tickets` out to work its GitLab issues, or set `"local"`. If the project isn't on GitLab, set `forge = "github"`. |
| A `ship` stage fails with `couldn't tell origin's default branch` | Run `git remote set-head origin --auto` in the agent's folder. |
| The approval bar says `found nothing to work for #67: …` | Each reason says what to fix: label the issue `ready-for-agent`, name its tickets instead of a spec that has sub-issues, or unblock it. `… wasn't in the ready list; try again` means it was labelled meanwhile, or the ready list hit its limit of 200. Then press `Y` to list again. |
| The approval bar says `… isn't labelled ready-for-agent. Work it anyway?` | You named an issue that passed every check but lacks the label. `Y` works it, `N` works only the labelled ones. To skip the question, label it `ready-for-agent` before `/pipeline`. |
| The approval bar says `couldn't list tickets: …` | Check `gh issue list --label ready-for-agent` works in the project folder (`gh auth login` first), or wait until GitHub's rate limit resets (`gh api rate_limit` says when). On GitLab, check `glab issue list --label ready-for-agent` (`glab auth login` first). Then press `Y` to list again: the stages before it aren't run again. `N` stops the pipeline. |
| The log says `.env wasn't copied: git doesn't ignore it` | Add the file to `.gitignore`. Hakoniwa only copies files git ignores, so a secret can't end up in a commit. |
| The approval bar says `#17 … conflicts with #12 in src/app.rs` | Two tickets changed the same lines. `Y` goes on without #17: its issue stays open, and its worktree and branch `hakoniwa/issue-17` stay. Merge the default branch into that branch (in `.worktrees/issue-17`) and resolve the conflict before a later `/pipeline` picks it up. |
| A ticket fails with `couldn't get its worktree ready: it holds …` | An earlier run left work in `.worktrees/issue-<n>` that Hakoniwa couldn't save safely, so it left the worktree alone. Finish or abort any merge or rebase there, commit the work to `hakoniwa/issue-<n>` or discard it, then start the pipeline again. |
| `pipeline[N] ships tickets worked in parallel, which needs [worktrees] test` | A pool stage with `ship = true` opens pull requests only after the tickets were tested together. Set `[worktrees] test` to your full suite, or `test = ""` to open them without one. |
| `pipeline[N].why needs ship = true: stage '…' opens no pull request to show it in` | Only a ticket's pull request shows the Why. Add `ship = true` (with `per_ticket = true`) to the stage, or leave `why` out. |
| `/pipeline clean` says `kept …` | That worktree has uncommitted changes, or its teardown failed. Look at it, then run `/pipeline clean --force` to remove it anyway. |
| The approval bar says `The integration suite failed: …` | The tickets pass on their own but not together. Look in `.worktrees/integration`, where they are merged, and run the suite there. `Y` goes on anyway; the stage's result says the suite failed. |
| A stage fails with `couldn't get its worktree ready: setup '…' failed` | Run the setup command yourself in the worktree the log names (`.worktrees/issue-<n>`), fix it, and start the pipeline again: the worktree is made again from scratch. |
| The log says `port … of slot … is in use by another program; trying the next slot` | Another program listens on one of that ticket's ports. Nothing is wrong: the ticket uses the next block. To keep the usual ports, stop that program, or move every ticket's ports with `port_base`. |
| The log says `waiting: N runs already going (max_parallel_runs)` | That many runs already go at once; the run starts when one ends. Raise `[studio] max_parallel_runs` if your machine can take more. |
| A ticket says `not started: the budget ($…) is spent` | `[studio] budget_usd` was reached. With `excl. Codex` after the amount, Codex's usage is unpriced and comes on top of it. Answer `Y` to go on with what was done, raise the budget, and run `/pipeline` again for the rest: they keep their `ready-for-agent` label. |
| A stage fails with `no free block of ports` | The slots ran past port 65535. Lower `port_base` or `port_block` in `[worktrees]`. |
| The log says `kept .worktrees/issue-<n>: teardown '…' failed` | Fix what the teardown's output names, then run `/pipeline clean` once the chain has ended: it runs the teardown again and removes the worktree. |
| A Gemini run says the folder isn't trusted | Open `gemini` in that folder once and trust it, or set `GEMINI_CLI_TRUST_WORKSPACE=true`. |
| A Gemini run couldn't write or run a command | Headless Gemini denies tools that need approval. Allow them in Gemini's settings or policies. |
| Antigravity's agent never moves | Trust the folder in Antigravity, then start a new session. (Runs Hakoniwa starts move without this.) |
| `✓ ended without a reply` in the log, from an Antigravity agent | A tool needed a permission agy can't ask for headless, so agy ended the run. Its newest log in `~/.gemini/antigravity-cli/log/` names the tool (`soft-denying tool confirmation`). Allow it in agy's permission settings, then run the agent again. |
| An Antigravity run fails with `invalid model selection` | Set `model` to a name from `agy models`, or leave it out. |
| Config error: `effort is only for harness = "claude" or "codex"` | Only Claude Code and Codex take `effort`. Take it out of a Gemini, Antigravity or OpenCode agent; for Antigravity pick a model from `agy models` that carries the level you want. |
| Config error: `effort '…' isn't a codex level` | Use one of the levels the error lists. Codex passes the level to the model, so a level the model doesn't support can still fail once the run starts. |
| No notification while you're in another tmux window | Add `set -g allow-passthrough all` to `~/.tmux.conf` (tmux 3.3+) and reload it. See *Notifications* in the README. |
| You want to know why a hook skipped something | Add `--verbose` to the hook command in the settings file; it explains on stderr. |
| The room looks blurry or blocky | Press `p` to switch render mode, or `z` to give the office more room. |

To undo everything: `hakoniwa disconnect all` removes only Hakoniwa's hooks. Delete `hakoniwa.toml` and `.hakoniwa/` if you don't want them either.
