# Glossary

The words Hakoniwa's code, screens and README use for what runs use and cost.

- **Uncached input**: input tokens that weren't read from the provider's cache.
- **Cached input**: input tokens read from the cache. No token is both cached and uncached input, even where a harness's own input count includes the cached ones (Codex, Gemini CLI).
- **Output**: the tokens the harness reports as output.
- **Reported cost**: a cost the harness puts in its stream (Claude's `total_cost_usd`, OpenCode's `cost`). It may be $0, such as for a local model.
- **Estimated cost**: a cost Hakoniwa works out from the `[pricing]` table in `hakoniwa.toml`.
- **Unpriced usage**: a run with neither a reported nor an estimated cost. Its cost isn't known, which isn't the same as $0.
