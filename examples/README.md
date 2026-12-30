# Configuration examples

The repository's own [`hakoniwa.toml`](../hakoniwa.toml) runs a three-agent serial pipeline (`sora`, `mina`, `ren`) wired to GitHub Issues and pull requests. Pick an example below to start from a different workflow.

## Local configurations (no GitHub required)

None of the `local-*.toml` examples use `per_ticket`, `ship`, GitHub issues, or third-party skills.

| File | Agents | Pipeline | When to use it |
| --- | --- | --- | --- |
| [`local-minimal.toml`](local-minimal.toml) | 1 (`dev` on Claude) | `build` → `check` (gate) | Smallest local `/pipeline <task>` setup with a single harness |
| [`local-team.toml`](local-team.toml) | 3 (`sora`, `mina`, `ren`) | `plan` (gate) → `build` (reviewed by `ren`) → `qa` (gate) | Full plan → build → cross-harness review → QA workflow, entirely local |
| [`local-review-loop.toml`](local-review-loop.toml) | 2 (`builder` on Claude, `reviewer` on Codex) | `build` (reviewed, `nit_round = true`) → `verify` (gate) | Fast local build + cross-harness review loop with a `budget_usd` cap |
| [`local-watch-only.toml`](local-watch-only.toml) | 3 (`claude`, `gemini`, `codex`) | None (panel hidden) | Watch and gate your own terminal sessions with `hakoniwa connect ... --gate` |

## Local tickets on GitLab

| File | Agents | Pipeline | When to use it |
| --- | --- | --- | --- |
| [`gitlab-local-tickets.toml`](gitlab-local-tickets.toml) | 3 (`sora`, `mina`, `ren`) | `spec` (reviewed, gate) → `tickets` (reviewed) → `tdd` (`per_ticket`, reviewed by `ren`, `ship`) | Specs and tickets as files in your project, and a GitLab merge request for each finished ticket. Needs `glab`, and the `to-spec`, `to-tickets` and `tdd` skills |

## Cross-functional & shift-left team

| File | Agents | Pipeline | When to use it |
| --- | --- | --- | --- |
| [`shift-left-team.toml`](shift-left-team.toml) | 5 (`sora`, `mina`, `kai`, `ren`, `tara`) | `spec` (QA + security review, gate) → `tickets` (dev review) → `tdd` (parallel `dev` pool, peer + QA + security reviews, `[worktrees] test`, `ship`) | Fast-feedback cross-functional team with shift-left testing, isolated ticket worktrees, and parallel PR shipping (supports `tickets = "local"` too) |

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
