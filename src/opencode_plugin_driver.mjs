// Test driver for the managed OpenCode plugin (used by `connect`'s tests only).
// Loads the plugin the way OpenCode does, runs the steps it is given in order, and prints
// what OpenCode would see for each one as JSON on stdout.
//
// usage: node opencode_plugin_driver.mjs <plugin.js> '<steps JSON>'
// steps: [{"tool": "<name>", "args": {...}} | {"idle": true}, ...]
// prints: {"init": Result, "steps": [Result, ...]}
// Result: {"ms": elapsed, "ticks": timer ticks seen while waiting, "error": message | null}
import { pathToFileURL } from "node:url";

const [pluginPath, stepsJson] = process.argv.slice(2);
const steps = JSON.parse(stepsJson);

// Counts 5 ms timer ticks while `run` is pending: a blocked event loop sees none.
async function measure(run) {
  let ticks = 0;
  const timer = setInterval(() => ticks++, 5);
  const start = performance.now();
  let error = null;
  try {
    await run();
  } catch (e) {
    error = String(e?.message ?? e);
  }
  const ms = performance.now() - start;
  clearInterval(timer);
  return { ms, ticks, error };
}

const plugin = (await import(pathToFileURL(pluginPath).href)).default;
let hooks;
const init = await measure(async () => {
  hooks = await plugin({ directory: process.cwd(), worktree: process.cwd() });
});
const results = [];
for (const step of steps) {
  results.push(
    await measure(() =>
      step.idle
        ? hooks.event({ event: { type: "session.idle", properties: {} } })
        : hooks["tool.execute.before"]({ tool: step.tool }, { args: step.args ?? {} }),
    ),
  );
}
// Printed before exit; Node itself stays up until every `hakoniwa` child has finished.
console.log(JSON.stringify({ init, steps: results }));
