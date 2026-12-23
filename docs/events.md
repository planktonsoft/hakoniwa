# Event format (v1)

Hakoniwa is driven by one JSON object per line, appended to `.hakoniwa/events.jsonl` (or the
`events_file` in `hakoniwa.toml`). `hakoniwa emit`, `hakoniwa hook` and `hakoniwa gate` write
these lines for you; anything else can write them too. The TUI reads new lines as they arrive.
Its answers to approval requests go to `.hakoniwa/decisions.jsonl`, in the format at the end of
this page.

```json
{"v":1,"agent":"mina","station":"DevDesk","log":"Running cargo test"}
{"agent":"mina","stage":"/tdd","status":"active"}
{"agent":"ren","approval":"Push to main","branch":"feat/login","request_id":"req-42"}
```

## Fields

Every field is optional, but an event needs at least one *action*: `station`, `role`, `log`,
`alert`, `stage` with `status`, `approval`, `resolve` or `withdraw`.

| Field | Type | Meaning |
| --- | --- | --- |
| `v` | number | Format version. Defaults to `1`; any other value is rejected. |
| `agent` | string | Who the event is about: an agent `id` or `name` from `hakoniwa.toml`, any case. An unknown id gets its own character, unless `auto_spawn_agents = false`. |
| `station` | string | Walk the agent there: `Whiteboard`, `DevDesk`, `ServerRack`, `ApprovalGate` or `Lounge`. Any case, and `-`, `_` and spaces are ignored. Also accepted: `spec`, `desk`, `dev`, `server`, `rack`, `qa`, `gate`, `approval`, `coffee`. Walking to `ApprovalGate` raises the agent's alert unless `alert` says otherwise. |
| `role` | string | Replace the agent's role label. |
| `log` | string | Add a line to the activity log, tagged with the agent's name. |
| `alert` | bool | Turn the agent's alert (the `!` bubble) on or off. |
| `stage` | string | A pipeline stage's name; needs `status`. An unknown name adds a stage. |
| `status` | string | The stage's status: `done`, `active`, `pending` or `failed` (also `complete`, `running`, `todo`, `error` and similar). Needs `stage`. |
| `approval` | string | Ask for Y/N in the approval bar, with this summary. The agent walks to the gate unless the event has a `station`. Requests queue in order. |
| `branch` | string | With `approval`: the label shown next to it (default `main`). It's also kept as the agent's branch in the inspector, unless it is `-` (unknown). |
| `request_id` | string | With `approval`: ties the request to its answer in `decisions.jsonl`. A request whose id is already queued isn't added twice. |
| `withdraw` | bool | With `request_id`: the asker stopped waiting, so drop that request. |
| `run_id` | string | With `approval`: the Hakoniwa run that asks (`HAKONIWA_RUN_ID`). When that run ends, its requests are dropped. |
| `protected_or_outside` | bool | With `approval`: the edit is of a protected file or one outside the project, or the command runs in a folder outside it, so `A` approves this request only. |
| `expires_at` | number | With `approval`: when the asker stops waiting, in seconds since 1970. The approval bar counts down to it. The asker still has to `withdraw` the request. |
| `resolve` | bool | Answer the oldest request: `true` approves, `false` rejects, as `Y` / `N` would. |

Blank lines and lines starting with `#` are skipped. A line that isn't valid is logged as a
warning in the TUI and skipped; the lines after it are still read.

## Versioning rule

- **Adding** an optional field is not a new version. Readers ignore fields they don't know, so
  new writers work with old readers and the other way round.
- **Changing** what a field means, removing a field, or making one required is a new version:
  `v` goes up, and a reader rejects versions it doesn't know instead of guessing.
- A writer that leaves `v` out means version 1. Hakoniwa's own writers always set it.

## Decisions (`decisions.jsonl`)

Each answer in the approval bar appends one line:

```json
{"v":1,"accepted":true,"summary":"Push to main","branch":"feat/login","request_id":"req-42"}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `v` | number | Format version, `1`. |
| `accepted` | bool | `Y` (`true`) or `N` (`false`). |
| `summary` | string | The request's summary. |
| `branch` | string | The request's branch label. |
| `request_id` | string | The id of the request this answers. Left out for requests without one. |
| `always` | bool | `true` when `A` or a rule made with it approved the request. |
| `rule` | object or string | That rule: `{"shell_exact":"cargo test --doc"}`, `{"shell_prefix":["cargo","test"]}`, `"workspace_edits"` or `{"tool":"webfetch"}`. |

`hakoniwa gate` and `hakoniwa hook --gate` wait for the line with their `request_id`. Gates in a
`/pipeline` chain are answered inside Hakoniwa and aren't written here.
