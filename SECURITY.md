# Security Policy

Hakoniwa sits between AI coding agents and the person supervising them. With `--gate`, your `Y`/`N` in the approval bar is what lets an agent run a shell command or edit a file. A way to get past that decision, or to make it look like something else, is a security problem. Please report it privately, not in a public issue.

## Reporting a vulnerability

Open a private report at <https://github.com/planktonsoft/hakoniwa/security/advisories/new>.

Please include:

- the Hakoniwa release (`brew info hakoniwa`), or the commit if you built it from source, plus your OS and terminal;
- which agent harness and version, if one is involved;
- steps to reproduce it, ideally the smallest `events.jsonl` line, hook payload or `hakoniwa.toml` that shows it;
- what an attacker gains.

What to expect:

- **Acknowledgement** within 72 hours.
- **Triage** within 7 days: whether we accept it, how severe we think it is, and a rough plan.
- **A fix and an advisory** credited to you, unless you'd rather not be named. Please keep it private until the fix is released.

## Supported versions

Only the latest release gets security fixes. Upgrade with `brew upgrade hakoniwa`, or build from `main`.

## In scope

- **Approval Gate integrity:** a request approved that you didn't approve, an answer applied to a different request, or an Always Allow rule (`[A]`) that allows more than it says.
- **Spoofing in what you approve:** text in an approval summary, branch, command, log, diff or notification that hides or disguises what will run, for example through terminal escape sequences or invisible Unicode.
- **Command or argument injection:** text from an agent or an event that makes Hakoniwa run something it shouldn't, such as a git flag passed where a branch name was expected.
- **Path traversal and symlink escape:** a path that comes from an agent or an event (a skill, a worktree name, a file in a diff) and reaches outside the project, or follows a planted link.
- **Stalled agents:** a `hakoniwa hook` payload that makes the hook hang, crash, or answer anything but a valid reply, blocking the agent.
- **Harness config damage:** `hakoniwa connect` changing or deleting settings that aren't its own.
- **Release and Homebrew supply chain:** the release workflow, the published binaries and the `planktonsoft/homebrew-tap` formula.

## Out of scope

- Vulnerabilities in the agent harnesses themselves (Claude Code, Gemini CLI, Antigravity, Codex, OpenCode). Report those to their maintainers.
- An attacker who can already run commands as you, or change your project's `hakoniwa.toml`. Hakoniwa trusts that file the way `make` trusts a Makefile: its agents, commands and paths are yours, so run Hakoniwa only in projects whose config you trust.
- Agents you started with their own approvals turned off (for example `--yolo`), for whatever they did without asking.
- What an agent does after you approve it.
- Denial of service against Hakoniwa's own display, such as filling the log, when the agents keep working.
