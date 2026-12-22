# Changelog

All notable changes to Hakoniwa. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

Each release's section here becomes its notes on the GitHub release.

## [Unreleased]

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

[Unreleased]: https://github.com/planktonsoft/hakoniwa/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/planktonsoft/hakoniwa/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/planktonsoft/hakoniwa/releases/tag/v0.1.0
