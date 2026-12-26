# Glossary

The words Hakoniwa's code, screens and README use for what runs cost.

- **Reported cost**: a cost the harness puts in its stream (Claude's `total_cost_usd`, OpenCode's `cost`). It may be $0, such as for a local model.
- **Estimated cost**: a cost Hakoniwa works out from the `[pricing]` table in `hakoniwa.toml`.
- **Unpriced usage**: a run with neither a reported nor an estimated cost. Its cost isn't known, which isn't the same as $0.
