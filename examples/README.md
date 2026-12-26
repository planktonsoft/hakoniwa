# Local configuration examples (no GitHub required)

The repository's own [`hakoniwa.toml`](../hakoniwa.toml) is wired to GitHub Issues and pull requests (`per_ticket = true`, `ship = true`, and the `gh` CLI). If you work locally — without GitHub, without `gh`, or without a ticket backlog — start from one of these configurations instead.

None of these examples use `per_ticket`, `ship`, GitHub issues, or third-party skills.

| File | Agents | Pipeline | When to use it |
| --- | --- | --- | --- |
| [`local-minimal.toml`](local-minimal.toml) | 1 (`dev` on Claude) | `build` → `check` (gate) | Smallest local `/pipeline <task>` setup with a single harness |
| [`local-team.toml`](local-team.toml) | 3 (`sora`, `mina`, `ren`) | `plan` (gate) → `build` (reviewed by `ren`) → `qa` (gate) | Full plan → build → cross-harness review → QA workflow, entirely local |
| [`local-review-loop.toml`](local-review-loop.toml) | 2 (`builder` on Claude, `reviewer` on Codex) | `build` (reviewed, `nit_round = true`) → `verify` (gate) | Fast local build + cross-harness review loop with a `budget_usd` cap |
| [`local-watch-only.toml`](local-watch-only.toml) | 3 (`claude`, `gemini`, `codex`) | None (panel hidden) | Watch and gate your own terminal sessions with `hakoniwa connect ... --gate` |

## Try or copy an example

Run Hakoniwa directly against an example without replacing your `hakoniwa.toml`:

```bash
hakoniwa --config examples/local-minimal.toml
```

Or copy one into your project folder and edit it:

```bash
cp examples/local-team.toml /path/to/your/project/hakoniwa.toml
```

## Adapting an example to your tools

- **Harnesses:** `harness` accepts `"claude"`, `"gemini"`, `"antigravity"`, `"codex"`, or `"opencode"`.
- **`permission_mode`:** Supported on `"claude"`, `"gemini"`, and `"antigravity"` (`"default"`, `"accept-edits"`, `"auto"`). If you mix in `"codex"` or `"opencode"`, keep `[studio]` without `permission_mode` and set it only on the agents that support it (see [`local-review-loop.toml`](local-review-loop.toml)).
- **`effort`:** Supported on `"claude"` (`low`, `medium`, `high`, `xhigh`, `max`) and `"codex"` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`). Remove it for `"gemini"`, `"antigravity"`, or `"opencode"`.
- **Local git isolation:** Uncomment `worktree = ".worktrees/..."` on your agents if your project is a local git repository and you want agents working on their own local branch instead of your checkout. No remote or GitHub repo is needed.
