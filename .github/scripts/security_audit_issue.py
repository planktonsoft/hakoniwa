#!/usr/bin/env python3
"""Turns a `cargo audit --json` report into one GitHub issue labelled `security-audit`.

- Findings, no open issue: open one.
- Findings, open issue: update its text; comment only when the set of advisories changed.
- No findings, open issue: comment that all is clear and close it.

Usage: security_audit_issue.py audit.json [--dry-run]
With --dry-run it prints the issue text and touches nothing (no GH_TOKEN needed).
"""

import json
import os
import subprocess
import sys
from datetime import date

LABEL = "security-audit"
MARKER = "<!-- security-audit ids: "


def findings(report):
    """(kind, advisory, package) for every vulnerability and warning, sorted by id.
    The fixed versions sit beside the advisory in the report, so they're copied into it."""
    out = []
    entries = [("vulnerability", v) for v in report.get("vulnerabilities", {}).get("list", [])]
    for kind, items in (report.get("warnings") or {}).items():
        entries += [(kind, w) for w in items]
    for kind, e in entries:
        adv = dict(e.get("advisory") or {})
        adv["versions"] = e.get("versions") or adv.get("versions") or {}
        out.append((kind, adv, e.get("package") or {}))
    return sorted(out, key=lambda f: (f[1].get("id") or "", f[2].get("name") or ""))


def fix_for(advisory, kind):
    patched = ((advisory.get("versions") or {}).get("patched")) or []
    if patched:
        return "upgrade to " + " or ".join(f"`{p}`" for p in patched)
    return "no fixed version" if kind == "vulnerability" else "consider replacing it"


def render(items, run_url):
    vulns = sum(1 for k, _, _ in items if k == "vulnerability")
    lines = [
        f"`cargo audit` found **{vulns} vulnerabilit{'y' if vulns == 1 else 'ies'}** and "
        f"**{len(items) - vulns} warning{'' if len(items) - vulns == 1 else 's'}** in "
        f"`Cargo.lock` ({date.today().isoformat()}).",
        "",
        "| Advisory | Crate | Kind | Title | Fix |",
        "|---|---|---|---|---|",
    ]
    for kind, adv, pkg in items:
        aid = adv.get("id") or "?"
        url = f"https://rustsec.org/advisories/{aid}"
        title = (adv.get("title") or "").replace("|", "\\|")
        lines.append(
            f"| [{aid}]({url}) | `{pkg.get('name', '?')} {pkg.get('version', '')}` "
            f"| {kind} | {title} | {fix_for(adv, kind)} |"
        )
    lines += [
        "",
        "`cargo tree -i <crate>` shows which dependency pulls a crate in. "
        "This issue is updated every Monday and closed when the audit comes back clean.",
    ]
    if run_url:
        lines.append(f"\nLatest run: {run_url}")
    ids = ",".join(sorted({adv.get("id") or "?" for _, adv, _ in items}))
    lines.append(f"\n{MARKER}{ids} -->")
    return "\n".join(lines), ids


def gh(*args, body=None):
    cmd = ["gh", "api", *args]
    if body is not None:
        cmd += ["--input", "-"]
    res = subprocess.run(
        cmd, input=json.dumps(body) if body is not None else None,
        capture_output=True, text=True, check=True,
    )
    return json.loads(res.stdout) if res.stdout.strip() else None


def main():
    args = [a for a in sys.argv[1:] if a != "--dry-run"]
    dry_run = "--dry-run" in sys.argv
    with open(args[0] if args else "audit.json") as f:
        report = json.load(f)
    items = findings(report)
    body, ids = render(items, os.environ.get("RUN_URL", ""))

    if dry_run:
        print(body if items else "clean: nothing to report")
        return

    repo = os.environ["GITHUB_REPOSITORY"]
    labels = gh(f"repos/{repo}/labels?per_page=100")
    if not any(label["name"] == LABEL for label in labels):
        gh("-X", "POST", f"repos/{repo}/labels", body={"name": LABEL, "color": "b60205"})
    open_issues = gh(f"repos/{repo}/issues?labels={LABEL}&state=open&per_page=1")
    issue = open_issues[0] if open_issues else None

    if not items:
        if issue:
            gh("-X", "POST", f"repos/{repo}/issues/{issue['number']}/comments",
               body={"body": "The weekly audit is clean now. Closing."})
            gh("-X", "PATCH", f"repos/{repo}/issues/{issue['number']}", body={"state": "closed"})
        print("clean")
        return

    vulns = sum(1 for k, _, _ in items if k == "vulnerability")
    title = f"Security audit: {vulns} vulnerabilities, {len(items) - vulns} warnings"
    if issue is None:
        new = gh("-X", "POST", f"repos/{repo}/issues",
                 body={"title": title, "body": body, "labels": [LABEL]})
        print(f"opened #{new['number']}")
        return

    old_ids = (issue.get("body") or "").partition(MARKER)[2].partition(" -->")[0]
    gh("-X", "PATCH", f"repos/{repo}/issues/{issue['number']}", body={"title": title, "body": body})
    if old_ids != ids:
        gh("-X", "POST", f"repos/{repo}/issues/{issue['number']}/comments",
           body={"body": "The advisories changed this week; the table above is up to date."})
    print(f"updated #{issue['number']}")


if __name__ == "__main__":
    main()
