#!/usr/bin/env python3
"""Fails when a function's CRAP score (complexity, made worse by missing tests) is 6 or more.

Usage: scripts/crap.py REPORT.json [--update | --remeasure]

REPORT.json comes from `cargo crap --all-rows --format json`. Functions that were over the
limit when the check began are listed in scripts/crap-baseline.json with their score: they
may stay, but not get worse. `--update` lowers or removes entries that got better; it never
adds one or raises a score. `--remeasure` writes the listed functions' scores as they are now:
only for a new Rust version in CI, which measures the same code differently.
"""
import json
import pathlib
import sys

LIMIT = 6
# Room for a line that one machine covers and another doesn't. One more branch adds 1.
SLACK = 0.5
BASELINE = pathlib.Path(__file__).with_name("crap-baseline.json")


def read_scores(report):
    """Each function's score, and where it is. The worst counts when two share a name."""
    scores = {}
    for e in json.loads(pathlib.Path(report).read_text())["entries"]:
        path = e["file"].removeprefix("./")
        key = f"{path} {e['function']}"
        scores[key] = max(scores.get(key, (0, "")), (e["crap"], f"{path}:{e['line']}"))
    return scores


def failures(scores, baseline):
    for key, (score, place) in sorted(scores.items()):
        old = baseline.get(key)
        if score < LIMIT or (old is not None and score <= old + SLACK):
            continue
        name = key.split(" ", 1)[1]
        why = f"was {old}" if old is not None else f"must be below {LIMIT}"
        yield f"{place}: {name} scores {score:.1f} ({why})"


def improved(scores, baseline):
    """The baseline without what is gone or below the limit, and with lower scores."""
    now = {k: round(s, 1) for k, (s, _) in scores.items() if s >= LIMIT}
    return {k: min(round(old, 1), now[k]) for k, old in sorted(baseline.items()) if k in now}


def main(args):
    update, remeasure = "--update" in args, "--remeasure" in args
    reports = [a for a in args if a not in ("--update", "--remeasure")]
    if len(reports) != 1 or (update and remeasure):
        sys.exit(__doc__)
    scores = read_scores(reports[0])
    if not scores:
        sys.exit("The report lists no functions.")
    baseline = json.loads(BASELINE.read_text())
    if remeasure:
        baseline = {k: scores[k][0] for k in baseline if k in scores}
    bad = list(failures(scores, baseline))
    better = improved(scores, baseline)
    if update or remeasure:
        BASELINE.write_text(json.dumps(better, indent=2) + "\n")
    elif better != baseline:
        print("Some listed functions got better. Record it with --update.")
    print(f"{len(scores)} functions, {len(better)} older ones still at {LIMIT} or more.")
    if bad:
        print("\nToo complex, or too little tested. Split the function or add tests:")
        print("\n".join(bad))
        sys.exit(1)


if __name__ == "__main__":
    main(sys.argv[1:])
