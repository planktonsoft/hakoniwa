# Changelog

All notable changes to Hakoniwa. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

Each release's section here becomes its notes on the GitHub release.

## [Unreleased]

### Added

- On a GitLab project, naming an issue without the `ready-for-agent` label works as on GitHub. Hakoniwa looks it up with `glab` and asks whether to work it anyway, or says why it can't be worked: it is closed, blocked, labelled `wontfix`, `needs-info` or `ready-for-human`, or has child items or issues filed under it. It was always refused before. When `glab` fails or GitLab's answer lacks a part, the issue is refused with that reason. Shipping such an issue leaves its labels alone (#169).

## [0.12.0] - 2027-01-02

Hakoniwa now works with GitLab. This is new, and was tested only with a stand-in for `glab`, not yet on a real GitLab project: try it on a small one first.

### Added

- Hakoniwa tells GitLab projects from GitHub ones. A project is on GitLab when the host of `origin` is `gitlab.com` or starts with `gitlab.`, and on GitHub otherwise; `[studio] forge = "github"` or `"gitlab"` overrides that, and any other value is an error at startup. Nothing changes for GitHub projects (#282).

- `ship = true` works on GitLab with `tickets = "local"`: each finished ticket is pushed and opened as a merge request with `glab`, stacked or integrated as on GitHub, and its file gets the status `shipped`, the link and the branch. An open merge request for the branch is reused. Merging deletes the ticket's branch, as GitLab only then moves the next stacked merge request on. Lines such as `/merge`, `/approve` or `/close` in a ticket's text, a result or a review are escaped in the description, so GitLab doesn't run them. Log in once with `glab auth login` (`--hostname` for your own GitLab), and set `HAKONIWA_GLAB_BIN` to use a `glab` that isn't on your `PATH`. On a GitLab project, the log, the approval bar, prompts, errors and `hakoniwa metrics` say "merge request". [`examples/gitlab-local-tickets.toml`](examples/gitlab-local-tickets.toml) is a three-agent team to copy (#168).

- A `per_ticket` stage works a GitLab project's open issues labelled `ready-for-agent`, listed with `glab`, when `tickets` isn't set. With `ship = true`, each gets a merge request that closes it, and then loses the label. GitLab closes an issue only when the work is merged into the default branch, and only if the project allows it. `/pipeline` takes links to GitLab issues (`/-/issues/67` and `/-/work_items/67`). A named issue without the label is refused with a reason, not looked up. Hakoniwa can't tell there what blocks an issue, and warns of it. An issue's parents are those its description names, never its epic. The [cookbook](docs/cookbook.md#work-a-gitlab-projects-issues) has a setup guide with an issue-tracker file to copy (#167).

- `runs.jsonl` keeps what the harness's result event said: `is_error`, and Claude Code's `subtype`. So a run that failed by its exit code alone can be told from one that reported an error. Older records still load.

### Changed

- `tickets = "github"` on a GitLab project is an error at startup. Without `tickets`, the issues are those of the project's own forge (#167).

- A pipeline run whose agent replied, but whose program then exited with a non-zero code, no longer fails the stage at once when the harness reported no error. The approval bar asks: `Y` goes on as if the run had succeeded, with its reviews and shipping, and `N` fails it as before. Twice, Claude Code exited with 1 after finished work, which was then never reviewed or shipped. Neither `permission_mode = "auto"` nor an Always Allow rule answers the question, and a restart asks it again. A reported error such as a usage limit, an empty reply, and a cancelled or killed run still fail. An older Hakoniwa that picks up a pipeline saved while it waits does that run again. In `metrics.jsonl` the question's `phase` is `exited`.

### Fixed

- On Linux, a ticket with a very long description in a script such as Thai or Japanese no longer fails to ship with "Argument list too long". Linux takes at most 128 KiB in one argument, so the description is cut there too, never inside a character. Shorter descriptions, and those on macOS, are sent as before (#286).

## [0.11.0] - 2026-12-30

### Added

- `roles = ["security"]` on `[[agents]]` gives an agent extra roles besides its `role`. Commands find it by them (`/run @security …`), after ids, names and every agent's `role`, so adding them never changes who a command already means. `@` completion offers an extra role that names just one agent, and the Agent Card shows them: `Kai · dev (+security) · claude`. An empty extra role, or one the agent already has (ignoring case and a leading `/`), is an error at startup. `hakoniwa emit --role` leaves them as they are (#236).

- A stage's pool can be given as a role: `role = ["dev"]` on a `per_ticket` stage is every agent with the role `dev` and a harness, in the order of `[[agents]]`, and works as many tickets at once unless `max_parallel` says otherwise. Extra roles count, an id or name wins over a role, and `hakoniwa emit --role` doesn't change the pool. An agent that several entries lead to counts once. When two agents share `role = "qa"`, the error on a `per_ticket` stage suggests `role = ["qa"]` (#237).

- A stage's `reviewers` can hold review slots next to names: `reviewers = ["ren", { role = "security" }]`. Hakoniwa picks who fills a slot, by id, name or role as in a pool: the least busy agent who isn't the work's author, a fixed reviewer of the stage or in another slot. It fills every slot whenever that is possible at all. The log says `#12 review (security) → Tara`. A pipeline doesn't start when some author would leave a slot empty (`when Mina does the work, nobody is left to review it as security`), and work that nobody can review after a config edit is held for you. The same agents look again after a fix or nit round and after a restart, and a slot is filled again only when its agent can't review any more. Slots edited before a restart are only for work not reviewed yet (#248). `hakoniwa emit --role` no longer changes which agents a stage's `role` and `reviewers` name: they go by the roles in `hakoniwa.toml`. The error for a fixed reviewer whose role two agents share now suggests a slot (#238).

- A review slot can say what its reviewer should look at: `{ role = "security", prompt = "Check input handling, paths and permissions." }`. Only that slot's reviewer is told, and also that anything else that must be fixed still blocks. They are told the same after a fix or nit round and after a restart, also when the config was edited meanwhile. A blank `prompt` is an error at startup. Fixed reviewers, and slots without a `prompt`, get the same text as before. The cookbook has a cross-functional team as an example (#239).

- `metrics.jsonl` says which role an agent picked for a review slot reviewed as: `review_role` on its `run`, and `review_roles` on a stage in `started`, the roles of its slots in order. Both are left out when there are no slots, and what `hakoniwa metrics` prints is as before (#248).

- `[pricing."<model>"]` in `hakoniwa.toml` gives a model's prices in USD per million tokens (`input`, `output` and an optional `cached_input`), and Hakoniwa estimates the cost of Codex and Gemini runs from them. An estimate has a `~` on the Agent Card and in the header (`~$3.40 · 310k tok`), counts towards `budget_usd`, and is kept in `runs.jsonl` with `cost_estimated: true`. A cost the harness reports is never replaced. Hakoniwa ships no prices, and the agent needs a `model` (#156).

- When `/pipeline` names an issue that passes every check but isn't labelled `ready-for-agent`, the approval bar asks before working it: `Pipeline: tdd: #42 Fix the login isn't labelled ready-for-agent. Work it anyway? N works only #67.` `Y` works it, and `[A]` does so once without saving a rule. `N` works only the labelled tickets, or fails the stage when there are none. Neither `permission_mode = "auto"` nor an Always Allow rule answers it, and a restart asks it again. Shipped, such an issue keeps its labels. A chain saved while it waits can't be read by an older Hakoniwa (#166).

- A reviewed stage can set `nit_round = true`. Its reviewers then have a third verdict, `Verdict: pass with nits`, and the stage's agent gets those nits once, to fix each one or say why not, before the reviewers look again. The log and the agent's bubble name the nit round (`#12 Add a parser: nits → Mina`, `nit round · …`), and a review's digest says `passed with nits`. It takes no fix round, a second `pass with nits` passes, and no nit round starts once the budget is spent. Off by default, and refused on a stage without reviewers. With it off, prompts, verdicts and saved state are as before. One full stop after `pass with nits` is ignored; with any other words or punctuation after it, the verdict is a plain pass. A pipeline saved during or after a nit round can't be read by an older Hakoniwa (#174, #175).

- After a nit round, the ticket's pull request shows the nits as the reviewers wrote them and the agent's answers next to them, before the latest reviews, also for tickets worked in parallel. The REVIEWS window shows the round under its own heading, `Nit round`, and says `ANSWERING NITS` while the agent works on it (#175).

- `/pipeline --from <stage> <what to do>` starts at the stage with that name and skips the ones before it, so a ticket that is already written needn't pay for the spec and tickets stages. Skipped stages don't run, get no review and don't ask at their gate, and PIPELINE doesn't show them as done.

- Each run in `.hakoniwa/runs.jsonl` says when it started (`started_at_ms`), how long it took (`duration_ms`) and how long it queued before that, behind its agent's current run or `max_parallel_runs` (`queued_ms`). Files from an older version still load (#191).

- What happens in each pipeline is kept in `.hakoniwa/metrics.jsonl`, one line an event: its start and end, each run, verdict and question, your answers, integrations and pull requests. The file stays when the pipeline ends, and is never trimmed. A pipeline's run tags now have its id in them (`pipeline:<id>:<stage>:<serial>`), so each run in `runs.jsonl` can be matched to its pipeline. A pipeline saved by an older version goes on, but isn't recorded (#192).

- `hakoniwa metrics [<id>]` shows where the last pipeline's time went, or that of the pipeline with that id: how long it took, agent time split into work, reviews, fixes and nit rounds, time queued, time spent waiting for you, how many reviews blocked, and how many fix and nit rounds ran. It also works for a pipeline that failed, was stopped or hasn't ended (#193).

- `hakoniwa metrics --list` shows every recorded pipeline, newest first: its id, start, outcome, how long it took and its input. `--json` prints the figures of a pipeline for a script, with times in milliseconds and a `v`; with `--list` it prints an array with those of every pipeline (#216).

- `[studio] tickets = "local"` makes a `per_ticket` stage work ticket files instead of GitHub issues: those in `.scratch/<feature>/issues/`, as the `to-spec` and `to-tickets` skills write them. `plans_dir` sets another folder. Name a feature with `/pipeline auth` or a path to it; otherwise the only one with `ready-for-agent` tickets is worked. Tickets run blockers first, and each one skipped is logged with its reason (`ticket 2 is blocked by ticket 1 (shipped, so mark it done once it is merged)`). Set a ticket to `Status: done` yourself once it is merged. The folder is kept out of git, so its files have no history, backup or sharing. Agents in a worktree may write to it, where their harness has a flag for that. The default is `"github"`, which changes nothing (#201). To work without tickets, see the configurations in [`examples/`](examples/README.md) (#188).

- `ship = true` works with `tickets = "local"`: each ticket file gets a GitHub pull request from `hakoniwa/plan-<feature>-<n>`, stacked or integrated as for issues. Its description opens with ``Plan: `auth` (ticket 2).`` and holds the ticket's text. It links to no issue and closes none: a `Closes #5` in the ticket is broken with an invisible character there. No issue is touched. The file's status becomes `shipped`, with `PR:` and `Branch:` lines below it. Set it to `done` once the pull request is merged. If the file can't be changed, the pipeline goes on, and a warning gives the lines to set by hand (#202).

- The prompt bar understands some plain phrases, each for a command that already exists: `@mina fix the flaky test` and `ask @mina to …` (`/run`), `resume @mina …` and `continue @mina …` (`/resume`), `show mina's diff` and `diff of mina` (`/diff`), the same with `output`, `logs` or `reviews`, and `pipeline status` or `show pipeline` (`/pipeline`). The log says which command ran: `> show mina's diff → /diff @mina`. The whole line must match, and only an `@` at its start, or right after `ask`, `resume` or `continue`, starts work. Lines that start with `/` work as before (#196).

- A plain line that isn't a phrase gets a hint in the log, and never runs anything. A small typo names the closest command: `shwo diff` gives `Did you mean /diff?`. `@mina` alone gives `What should Mina do? Add it after @mina`, and `ask @mina to stop` points to `/cancel @mina`. With nothing close, it says `Not understood. Start with @agent to give someone work, or press / for commands.` Such a line used to be only logged. The closed prompt bar now says `Press Enter to type, / for commands and skills`, or less in a narrow window (#198).

- Plain phrases that stop or delete something ask in the approval bar first, and name the exact command: `stop mina`, `cancel @mina`, `@mina stop` and `@mina cancel` ask `Run /cancel @mina?`, `stop pipeline` and `cancel pipeline` ask `Run /pipeline stop?`, and `clean worktrees` and `clean up worktrees` ask `Run /pipeline clean?`. `Y` runs the command as if you typed it then, and `N` runs nothing. No Always Allow rule answers, and the question waits behind older requests. A new question of this kind replaces the old one, and one about stopping the pipeline goes when that pipeline ends. A comma after a word now makes no difference in a phrase, so `@mina stop, please` asks, too (#197).

- Plain phrases start a pipeline on the issues they name, and ask first: `work on #67`, `implement #67 and #68` and `build issue 67` ask `Run /pipeline --from tdd #67?`, with the first `per_ticket` stage, or `Run /pipeline #67?` when no stage is `per_ticket`. Only issues may follow, by number or link: `work on the parser` and `work on #67 but skip the tests` run nothing (#233).

- What became of each plain line is saved next to the events file, to show how many are understood. `.hakoniwa/matched.jsonl` gets the phrase of each line that was understood, such as `show @agent diff`, without what you typed. `.hakoniwa/unmatched.jsonl` gets each other line as you typed it, with the `reason` (`no phrase` or `unknown agent`) and the commands its hint named. Nothing in Hakoniwa reads the files, they stay on this machine, and you can delete them. The demo and a replay save nothing (#235).

- `why = true` on a `ship` stage asks its agent to end each reply with a short `## Why`: the goal, and up to three decisions with what was rejected. The ticket's pull request shows the newest one above "What was done", with issue references, `@` names and trailer lines in it made harmless, and reviewers are told to block one that isn't true. Without one, the ticket ships as before and the log says `#42 Fix the login: no Why given`. It makes replies and review prompts slightly longer, and adds no runs. Off by default, and refused on a stage without `ship = true` (#199).

- With `why = true`, the Why is also kept in git, in the message of the ticket's last commit: between the title and `Refs #n` in a commit Hakoniwa makes, and otherwise added to the end of the last commit's message, above its trailers. That commit's own text, files and author stay, and one that is on `origin` already is never amended. With several commits only the last one holds the Why, and a squash merge keeps it only if GitHub is set to use the commit messages (#200).

- [`examples/shift-left-team.toml`](examples/shift-left-team.toml) is a five-agent team to copy: QA and security review the spec before any code is written, and two devs work tickets in parallel, each reviewed by the other dev, QA and security (#268).

### Changed

- In a pool, the next ticket goes to the agent with the fewest of the pipeline's runs under way or waiting, among those not working on a ticket, and to the first in the pool on a tie. It used to go to the first one, even when that agent was busy with a review and another was idle (#237).
- With a `dev` and a `/dev` agent, `role = ["dev"]` now means both: a leading `/` makes no difference in a pool. It used to mean only the first (#237).
- A pool that names one agent in two ways, such as by its id and its name, now starts and counts it once. It used to be refused. The same entry written twice is still an error (#237).
- A warning about an issue that kept its `ready-for-agent` label after shipping is logged in full. It used to be cut at 72 characters (#202).
- A pipeline stage without reviewers whose agent ends its run without a reply asks you, gate or not: `Pipeline: qa ended without a reply. Finish the pipeline anyway?` The log says `✓ ended without a reply` for such a run. It used to say `✓ done`, and the stage counted as done. Antigravity ends a run this way when a tool needs a permission it can't ask for.
- A `per_ticket` stage no longer starts a `ready-for-agent` ticket that an open issue blocks (GitHub's native issue dependencies). The log says `#216 is blocked by 1 open issue`, as it already did for a named issue without the label. It used to run such a ticket, which could build nothing. A blocker the same stage works first doesn't count where tickets build on each other (`per_ticket` alone, or `ship` one at a time); with a pool, or `[worktrees]` without `ship`, it does. The blockers come with the ticket list, so there are no extra `gh` calls. With a `gh` too old to list them (before 2.94), labelled tickets run as before, with a warning.
- When a git or `gh` step fails while a `ship` stage ships a finished ticket (GitHub's rate limit, no network, a rejected push), the approval bar gives the reason and asks whether to try again. `Y` repeats only the ship step, with no agent run and no review, and `N` fails the stage. It used to fail the stage at once, and running the pipeline again paid for the whole ticket twice. This covers tickets shipped one at a time and the pull requests opened after a parallel stage's integration. Neither `permission_mode = "auto"` nor an Always Allow rule answers it, and a restart asks it again. A ticket that left no changes still fails the stage. A chain saved while it waits can't be read by an older Hakoniwa; chains saved by an older one still load.
- Usage without a cost no longer looks free. The Agent Card of a Codex or Gemini agent says `unpriced` after its tokens, and an agent whose run reported nothing (Antigravity) says `usage not reported`. The header's dollar total names the harnesses it leaves out (`$0.40 excl. Codex · 310k tok`), and with `budget_usd` set it shows even at `$0.00`. A cost reported as $0 shows as `$0.00` on the card, and is kept in `runs.jsonl` (#153).
- When the budget stop fires while some usage is unpriced, its messages name the harnesses the budget leaves out: `not started: the budget ($5.00, excl. Codex) is spent`, `no fix round, the budget (excl. Codex) is spent` and `budget spent (excl. Codex): 3 tickets not started`. With nothing left out they read as before. The README and the `hakoniwa.toml` that `connect` creates say what `budget_usd` counts (#155).
- `/pipeline` followed by an unknown `--flag` shows the usage. It used to start a chain with the flag as part of what to do.
- When the open-issue list is cut short, each reason names its issue: `couldn't check #n: couldn't see every open issue (1000 or more)` (#166).
- When `/pipeline` names an issue with no `ready-for-agent` ticket, the log says why it can't be worked: closed or a pull request, has or had sub-issues, labelled `wontfix`, `needs-info` or `ready-for-human`, blocked, or `gh` couldn't tell. It used to say only that it found no ticket. When nothing named can be worked, the "Try again?" question gives the reasons. A closed ticket linked to its spec only in text isn't seen, so a finished spec whose tickets were linked that way reads as having none (#165).
- When a review ends while others of the same work are still out, the log says whose: `#12 Add a parser: waiting for Ren's review`, or `waiting for the reviews of Ren and Kai`. When the next round starts hasn't changed (#266).
- The log line and speech bubble of a review show its first finding. For a review that blocks, that is the first point below its heading with the word `must`; for one that passes with nits, below its `Nits` heading. They used to show the reply's first line, often a sentence such as `I read the whole change.` or a heading in bold. In fix and nit rounds, too, a line that is all bold now counts as a heading, unless it starts with a list marker (`**1. The path is published**`) (#266).

### Fixed

- A pull request's description no longer shows full paths of the machine the pipeline ran on, with your account name and folders in them. A path in the project or one of the ticket's worktrees becomes the path in the repository, and any other in your home folder starts with `~`. A link to a local file, which worked for nobody else, becomes its text and path: `the parser (src/plans.rs#L10)`. Logs, prompts and the reviews window keep the full paths. Pull requests that are open already aren't changed (#231).

- The output window shows an agent's reply in its own lines, wrapped to the window. A reply that Gemini or Antigravity sends in pieces used to get a line for each piece, with words cut in two, and a long line was cut off at the window's edge.

- An agent whose run is still going stays at its station however long it is quiet. A command that said nothing for `idle_lounge_secs` used to send it to the Lounge, and the log said `Idle, resting in the Lounge` while it was still working.

- On Node 22, the OpenCode plugin no longer keeps OpenCode's process open for up to 3 minutes when `hakoniwa` isn't on `PATH`. Run `hakoniwa connect opencode` again to update the plugin.

## [0.10.0] - 2026-12-24

### Added

- `l` lets the activity log fill the window, as `z` does for the office (#57).
- TEAM shows each agent's hotkey in its colour, and PIPELINE shows who is on each stage (#59).
- The office names the agent you inspect: in its title and, in Diorama without a graphics protocol, over its head (#59).
- The keys in the approval bar can be clicked. A click on the office, or on empty space in TEAM, stops inspecting (#60).
- As a pipeline's review or fix round ends, the activity log and the agent's speech bubble say what it came to. Under a reviewer's name they show the stage or ticket, the verdict (`passed`, `blocked` or `no verdict`) and the first finding. Under the worker's name they show the fix round (`fix 1/2`) and the first line of the reply. The bubble shows even when the agent has gone to the Lounge, and comes before what others say (#146).
- `r` or `/reviews [@agent]` opens the REVIEWS window, with every review and fix round of the pipeline's stages and tickets in full, and how each stands. It opens at the latest round, follows the agent you inspect, and `Y` / `N` answer from it (#147).
- When a pipeline asks about reviewed work, `v` shows the latest reviews with the request. For held work, these are the ones that don't pass it and the worker's latest reply. `r` there opens the REVIEWS window (#148).

### Changed

- Inspecting an agent no longer hides its log on a small screen: where the log is short, the agent's card is a single line (#57).
- When a `per_ticket` stage can't list its tickets (GitHub's rate limit, no network), the pipeline waits at that stage and asks: `Y` lists again, `N` stops it. It used to end, and the stages before it had to run again.
- A pipeline's fix round lets the worker push back: where a reviewer's finding doesn't apply, the worker says why instead of changing the work, and the reviewers' next round reads that reply (#145).
- A pipeline keeps every review and fix round of each stage and ticket, also in its saved state, and the last pipeline's rounds stay until the next starts (#145).
- A review or fix reply is logged once, as its digest, instead of as `✓` and its first line. At a hold, the log no longer repeats each review's first line under `held: …` (#146).

### Fixed

- `/pipeline start issue 67` works issue #67 and the tickets filed under it. A `per_ticket` stage used to start with the oldest `ready-for-agent` ticket, whatever issue you named, and work the whole backlog. When nothing is ready for the issue, it asks you.
- The office shows at once in a terminal that doesn't say what it can draw. The screen used to stay blank for 2 seconds. With `HAKONIWA_GRAPHICS=halfblocks` the terminal isn't asked (#60).
- The activity log always has room for some lines when it is under the team list. In a 60×24 terminal it had none (#57).
- A big team no longer pushes the office off a short, narrow screen (#57).

## [0.9.0] - 2026-12-23

### Added

- The prompt bar can be edited: `←`/`→` move the cursor, `Ctrl+W` deletes a word and `Ctrl+U` everything before the cursor. `↑`/`↓` bring back what you sent earlier in the session (#55).
- `?` opens a help window with every key and command, and the header says so at any width (#58).
- The header lights up `[z] zoom` and `[t] theme` while they are on, and the activity log says which key scrolls when there is more to see (#58).
- The approval bar names the agent that asks, and counts down to when it stops waiting (#56).
- `v` shows every waiting request in full: the whole summary and command, the branch, the tool, and what `A` would allow (#56).
- Events can say when a request gives up, with `expires_at` (#56).

### Changed

- Keys are shortcuts until you open the prompt bar with `/`, `i`, `:` or `Enter`; then they type. Before, `check tests` on an empty prompt sent every agent to the lounge, and `quick fix` quit. The prompt bar, the header and the approval bar show which it is (#54).
- `Esc` while typing goes back to the shortcuts and keeps the line, so you can answer a request with `Y` and go on. `Esc` again clears it (#54).
- `q` asks for a second `q` while agents or a pipeline are at work (#54).
- `Ctrl` with any other letter does nothing. It used to act as the letter alone, so `Ctrl+C` sent every agent to the lounge (#55).

### Fixed

- The list of commands and agents no longer covers the approval bar, so a request that comes in while you type is seen (#55).
- The header shows its key hints at every width. At some, it showed none (#58).

## [0.8.1] - 2026-12-23

### Changed

- Building from source asks for Rust 1.90 up front. A dependency of 0.8.0 already needed it, though 0.8.0 said 1.88.

### Fixed

- A failed run always says why. Under load, the end of the agent's error output could be lost.
- Your own lines in `.git/info/exclude` are never lost. When the file held a character that isn't UTF-8, or couldn't be read, Hakoniwa replaced it with only its own lines.
- The command shown to bring stashed files back always works. About one time in 280 it named the stash by digits alone, which git takes for a stash's number.

## [0.8.0] - 2026-12-22

### Added

- `[permissions]`: with `edits = "allow"`, the gate no longer asks before Gemini CLI, Antigravity or OpenCode edits a file inside the project. Protected files, such as `.env`, `.git` and `hakoniwa.toml`, always ask. `trust_antigravity_sandbox = true` leaves sandboxed commands to Antigravity. Without either setting, edits and commands ask as before (#103, #105).
- `S` on a shell request widens what `A` allows, from the exact command to a prefix such as `cargo test …` (#106).
- Always Allow rules are kept between sessions, in `~/.local/state/hakoniwa`, outside the project. All worktrees of a project share them, and `hakoniwa hook --gate` answers from them by itself (#106).
- `permission_mode` (`"accept-edits"` or `"auto"`), on `[studio]` or an agent: Claude, Gemini and Antigravity runs that Hakoniwa starts can edit files without asking. The default changes nothing (#104).

### Changed

- The gate no longer asks before Gemini CLI, Antigravity or OpenCode runs a command that only reads, such as `git status` or `git diff --stat` (#105).
- `A` on an edit no longer covers protected files or files outside the project; those are asked about every time, for Claude Code and Codex too (#105).
- `A` on an edit covers every edit tool of that agent, not only the one it used (#106).
- A command that could run another, such as one with `&&`, `|`, `$` or `sudo`, can no longer be an Always Allow rule: `A` approves it once (#106).

### Security

- When a request names more than one command or file, the approval bar shows them all. It used to show only the first, though the agent's tool might use another (#119).

## [0.7.0] - 2026-12-22

### Added

- Work several tickets at once: a `per_ticket` stage's `role` can name several agents (`role = ["mina", "kai"]`), each working one ticket at a time in a git worktree of its own. `max_parallel` caps the tickets in flight, and one failed ticket doesn't stop the others (#109).
- `[worktrees]`: each ticket gets its own worktree and branch, with files copied in (`copy`) and a `setup` command run before its agent starts. A restart picks them up again (#101), and a new chain first commits work left in one to its ticket's branch, or leaves the worktree alone and says why (#114).
- Each ticket gets its own block of ports, Docker Compose project name and database name, for its runs, `setup` and `teardown`. `[worktrees.env]` adds your own variables (#108).
- A stage that works tickets in parallel merges them in order on `hakoniwa/integration` and runs `[worktrees] test` on all of them together. A conflict or a failed suite asks you, and later stages run in the merged worktree (#111).
- `ship = true` on such a stage opens a pull request per ticket into the default branch, each saying what order to merge them in (#113).
- `/pipeline clean [--force]` removes the worktrees left over once a chain has ended (#113).
- `[studio] max_parallel_runs` caps the agent runs, setups, teardowns and suites going at once. It defaults to half the machine's cores (#109).

### Changed

- Agent runs over `max_parallel_runs` now wait, `/run` ones included (#109).
- Once `[studio] budget_usd` is spent, no new fix round starts, and a parallel stage starts no new ticket. It used to be a warning only (#109).
- A ticket's reviews and fixes run where its work was done, even when the reviewer has a `worktree` of its own (#100).

## [0.6.0] - 2026-12-21

### Added

- `ship = true` on a `per_ticket` stage: each ticket gets its own branch, commit and pull request before the next ticket starts, and its `ready-for-agent` label is removed (#90).
- A Codex agent's `effort` is passed to Codex as `model_reasoning_effort` (#93).
- Design spec for running `per_ticket` tickets in parallel, one worktree each (`docs/research/parallel-per-ticket.md`, #95).

### Changed

- The Activity Log is readable in the sidebar (#88).

### Fixed

- A ship stage no longer fails with "has uncommitted changes" when an earlier stage left files in the shared folder. They are stashed, the log says which, and how to get them back (#96).
- The OpenCode plugin no longer blocks OpenCode on every tool call (#94).

### Security

- Pull requests are checked against a dependency policy with cargo-deny: allowed licences, crates.io only, no wildcard versions (#89).
- GitHub Actions hardened: least-privilege tokens, actions pinned to full commit SHAs, and zizmor in CI (#91).

## [0.5.0] - 2026-12-19

### Added

- Run a pipeline stage once per `ready-for-agent` ticket with `per_ticket` (#47).
- Each pipeline stage is told what its part is (#46).
- Reviewers can block a stage's work and send it back to the stage's agent until they pass it (#52).
- Set up the team's lifecycle in `hakoniwa.toml` (#51).
- A Claude agent's `effort` level is passed to its runs (#50).
- An agent's configured skills are installed when its run starts (#62).
- Gemini CLI and Antigravity edits and shell commands go through the approval gate (#48).
- Always Allow for shell tools is keyed on the exact command (#75).
- Notifications reach you inside tmux (#84).

### Fixed

- Review findings in the Codex and OpenCode harness support (#63).

### Security

- Agent-controlled text is sanitized before it reaches the screen, so escape sequences can't hide or fake output (#83).
- `SECURITY.md`: how to report a vulnerability privately, and what is in scope (#85).

## [0.4.0] - 2026-12-15

### Added

- Start Gemini CLI agents from Hakoniwa (#43).
- Start Antigravity agents from Hakoniwa (#44).
- A cookbook for setting up agents and running Hakoniwa (#39).

### Changed

- `hakoniwa connect` records the harness, and a roster of your own gets no demo stages (#42).

## [0.3.0] - 2026-12-15

### Added

- Start agents from Hakoniwa: `/run`, `/resume`, `/cancel` and `hakoniwa run` (#30).
- Approval gate: answer agents' permission requests from Hakoniwa with Y/N (#29).
- Chain role-based stages with `/pipeline` (#34).
- Run skills from the prompt bar, installed once for Claude and Gemini (#32).
- A timestamped, scrollable activity log and an agent inspector (#31).
- Agents can have a harness, model, worktree and skills, and commands can target a role (#23).
- Antigravity support in `hakoniwa hook` and `hakoniwa connect` (#36).
- `--demo` mode (#35).
- CI, a release gate, weekly Dependabot updates and a weekly security audit (#24).

### Changed

- Each station has five spots, held while the agent stays (#37).
- Upgraded to ratatui 0.30, crossterm 0.29 and ratatui-image 12 (#28).

## [0.2.0] - 2026-12-13

### Added

- `hakoniwa connect --local` for Claude's personal settings file (#18).
- Unknown agents join the office on their own (#19).

### Changed

- Idle agents rest in the Lounge (#19).

## [0.1.0] - 2026-12-13

### Added

- An isometric pixel-art office where your AI agents work, with sharp pixel art in small windows, zoom, and Sixel or HD graphics where the terminal supports them.
- `hakoniwa hook` for Claude Code, Gemini CLI and Antigravity.
- `hakoniwa connect` and `hakoniwa disconnect` for Claude Code and Gemini CLI.
- Install with Homebrew: `brew install planktonsoft/tap/hakoniwa`.

[Unreleased]: https://github.com/planktonsoft/hakoniwa/compare/v0.12.0...HEAD
[0.12.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/planktonsoft/hakoniwa/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/planktonsoft/hakoniwa/releases/tag/v0.1.0
