#!/usr/bin/env python3
"""Drives the real Hakoniwa in a terminal of its own, for trying a change out.

Everything runs in a temporary folder with its own HOME and git repository. Stand-ins answer for
`claude` and `gh`, and the other agent programs are blocked, so nothing costs money or reaches
GitHub. Build first (`cargo build --locked`), then write a scenario anywhere outside the repo:

    import sys; sys.path.insert(0, "scripts")
    from qa_app import Reply, Sandbox

    with Sandbox() as box:
        box.write("hakoniwa.toml", CONFIG)      # agents with harness = "claude"
        box.issues = [{"number": 7, "title": "Add login"}]
        box.replies = [
            Reply("mina", "Added.", do="echo hi > login.txt"),  # `do` runs in the agent's folder
            Reply("ren", "No test.\\nVerdict: block"),
            Reply("mina", "Test added."),
            Reply("ren", "Good.\\nVerdict: pass"),
        ]
        with box.start() as app:                # stopped at the end, also when a check fails
            app.command("/pipeline #7")
            app.wait("review passed")           # until the screen shows it
            app.wait(box.ended)                 # or until a function returns something true
            app.press("r")                      # any keys; "\\x1b" is Esc
            print(app.screen())
        box.calls("claude")                     # agent, ticket, folder, prompt of each run
        box.calls("gh")                         # args of each call
        box.metrics()                           # the lines of metrics.jsonl
        box.git("log", "--oneline", cwd=box.origin)

The log panel is narrow and wraps its lines. Press "l" first to wait for a long one: the log then
fills the window. A line there reads `22:59 Ren      #7 Add login: passed`, with no brackets.

Each reply is used once: a run takes the first unused one for its agent (whose `match`, if set, is
in the prompt). A run with none left fails, and says so in the log. `box.fail_gh("pr create",
"rate limit")` makes the next such call fail. To restart the app, call `box.start()` again.

`python3 scripts/qa_app.py` runs a short scenario of its own, to check that this script works.
"""

import codecs
import fcntl
import json
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata
from dataclasses import asdict, dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ROWS, COLS = 45, 160
READY = "Press Enter to type"
# Not stood in for: their output has other formats. Blocked, as a real one costs money.
BLOCKED = ["GEMINI", "AGY", "CODEX", "OPENCODE"]

STAND_IN = """#!{python} -I
import fcntl, json, os, subprocess, sys
box, args = {box!r}, sys.argv[1:]

def note(name, **call):
    with open(f"{{box}}/{{name}}-calls.jsonl", "a") as f:
        f.write(json.dumps(call) + "\\n")

def take(name, fits):
    # Runs go at the same time, and each entry is used once.
    with open(f"{{box}}/{{name}}.json", "r+") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        left = json.load(f)
        found = next((e for e in left if fits(e)), None)
        if found is not None:
            left.remove(found)
            f.seek(0); f.truncate(); json.dump(left, f)
        return found
"""

CLAUDE = STAND_IN + """
agent, prompt = os.environ.get("HAKONIWA_AGENT_ID", ""), args[-1] if args else ""
if "-p" not in args:
    sys.exit(0)
# Held for as long as this process lives, so that the script can tell whether it does.
alive = open(f"{{box}}/{{os.getpid()}}.alive", "w")
fcntl.flock(alive, fcntl.LOCK_EX)
note("claude", agent=agent, ticket=os.environ.get("HAKONIWA_TICKET"), folder=os.getcwd(),
     prompt=prompt)
reply = take("replies", lambda r: r["agent"] == agent and r["match"] in prompt)
if reply is None:
    sys.exit(f"qa_app: no reply left for {{agent}}")
if reply["do"]:
    subprocess.run(reply["do"], shell=True, check=True, stdout=sys.stderr)
if reply["exit"]:
    print(reply["say"], file=sys.stderr)
    sys.exit(reply["exit"])
session = f"qa-{{os.getpid()}}"
print(json.dumps({{"type": "system", "subtype": "init", "session_id": session}}))
print(json.dumps({{"type": "result", "subtype": "success", "is_error": False, "result": reply["say"],
                  "session_id": session, "total_cost_usd": 0.01}}))
"""

GH = STAND_IN + """
note("gh", args=args)
said = " ".join(args)
failure = take("gh-failures", lambda e: said.startswith(e["call"]))
if failure:
    sys.exit(failure["error"])
issues = json.load(open(f"{{box}}/issues.json"))
after = lambda flag: args[args.index(flag) + 1]
if args[:2] == ["issue", "list"]:
    label = after("--label") if "--label" in args else None
    print(json.dumps([i for i in issues if label is None or label in [l["name"] for l in i["labels"]]]))
elif args[:2] == ["pr", "list"]:
    pass  # none is open
elif args[:2] == ["pr", "create"]:
    print("https://github.com/qa/qa/pull/" + after("--head").rsplit("-", 1)[-1])
elif args[:2] == ["issue", "edit"]:
    pass
elif args[:1] == ["api"] and args[1].startswith("repos/{{owner}}/{{repo}}/issues/"):
    print(json.dumps({{"sub_issues_summary": {{"total": 0}},
                      "issue_dependencies_summary": {{"blocked_by": 0}}}}))
else:
    sys.exit(f"qa_app: the stand-in gh can't answer: {{said}}")
"""


@dataclass
class Reply:
    """What the stand-in `claude` answers one run of `agent` with."""

    agent: str
    say: str
    do: str = ""
    match: str = ""
    exit: int = 0


def built_binary():
    """The debug build of this checkout; an error when it is missing or older than the code."""
    target = Path(os.environ.get("CARGO_TARGET_DIR", REPO / "target"))
    binary = target / "debug" / "hakoniwa"
    if not binary.is_file():
        raise SystemExit(f"qa_app: no {binary}: run `cargo build --locked`")
    newest = max((REPO / "src").rglob("*.rs"), key=lambda f: f.stat().st_mtime)
    if newest.stat().st_mtime > binary.stat().st_mtime:
        raise SystemExit(f"qa_app: {newest} is newer than {binary}: run `cargo build --locked`")
    return binary


class Sandbox:
    """A temporary project with an `origin`, and the stand-ins."""

    def __init__(self, binary=None):
        self.binary = Path(binary).resolve() if binary else built_binary()
        self.root = Path(tempfile.mkdtemp(prefix="hakoniwa-qa-")).resolve()
        self.home, self.bin = self.root / "home", self.root / "bin"
        self.origin, self.work = self.root / "origin.git", self.root / "work"
        self.replies, self.issues = [], []
        self.home.mkdir()
        self.bin.mkdir()
        self._save("gh-failures", [])
        for name, code in [("claude", CLAUDE), ("gh", GH)]:
            program = self.bin / name
            program.write_text(code.format(python=sys.executable, box=str(self.root)))
            program.chmod(0o755)
        self.env = self._environment()
        self._make_repo()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        shutil.rmtree(self.root)

    def _environment(self):
        # The caller may itself be an agent that Hakoniwa started, or run in iTerm2 or tmux.
        ours = re.compile(r"HAKONIWA_|XDG_|GIT_|CLAUDE|TMUX|TERM|LC_TERMINAL|ITERM")
        env = {k: v for k, v in os.environ.items() if not ours.match(k)}
        env |= {f"HAKONIWA_{name}_BIN": str(self.root / "blocked") for name in BLOCKED}
        return env | {
            "HOME": str(self.home),
            "PATH": f"{self.bin}{os.pathsep}{env['PATH']}",
            "TERM": "xterm-256color",
            "HAKONIWA_CLAUDE_BIN": str(self.bin / "claude"),
            "HAKONIWA_GH_BIN": str(self.bin / "gh"),
            # No question to the terminal about images, which would swallow the first keys.
            "HAKONIWA_GRAPHICS": "halfblocks",
        }

    def _make_repo(self):
        self.git("init", "-q", "--bare", "-b", "main", str(self.origin), cwd=self.root)
        self.git("clone", "-q", str(self.origin), str(self.work), cwd=self.root)
        self.git("config", "user.name", "QA")
        self.git("config", "user.email", "qa@example.com")
        self.write(".gitignore", ".hakoniwa/\n.worktrees/\n/hakoniwa.toml\n")
        self.git("add", ".gitignore")
        self.git("commit", "-q", "-m", "Start")
        self.git("push", "-q", "origin", "main")
        self.git("remote", "set-head", "origin", "--auto")

    def git(self, *args, cwd=None):
        """What `git` prints, in the project's folder unless `cwd` says another."""
        cwd = cwd or self.work
        done = subprocess.run(["git", *args], cwd=cwd, env=self.env, capture_output=True, text=True)
        if done.returncode:
            raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {done.stderr.strip()}")
        return done.stdout.strip()

    def write(self, path, text):
        file = self.work / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)

    def _save(self, name, value):
        (self.root / f"{name}.json").write_text(json.dumps(value))

    def _lines(self, file):
        return [json.loads(line) for line in file.read_text().splitlines()] if file.exists() else []

    def fail_gh(self, call, error):
        """Makes the next `gh` call that starts with `call` fail with `error`."""
        file = self.root / "gh-failures.json"
        self._save("gh-failures", [*json.loads(file.read_text()), {"call": call, "error": error}])

    def calls(self, program):
        return self._lines(self.root / f"{program}-calls.jsonl")

    def metrics(self):
        return self._lines(self.work / ".hakoniwa" / "metrics.jsonl")

    def ended(self):
        """How the last pipeline ended, such as `completed`; `None` while it goes on."""
        last = (self.metrics() or [{}])[-1]
        return last.get("outcome") if last.get("kind") == "ended" else None

    def start(self, *args):
        """Starts the app, and hands the stand-ins `replies` and `issues` as they are now."""
        usual = {"body": "", "labels": [{"name": "ready-for-agent"}], "blockedBy": {"nodes": []}}
        issues = [usual | issue for issue in self.issues]
        self._save("replies", [asdict(r) for r in self.replies])
        self._save("issues", issues)
        return App(self, args)


class App:
    """The app running in a terminal of its own."""

    def __init__(self, box, args):
        self.box = box
        self.status = None
        self.output = codecs.getincrementaldecoder("utf-8")("replace")
        self.view = Screen(ROWS, COLS)
        self.pid, self.terminal = pty.fork()
        if self.pid == 0:
            self._become(args)
        try:
            self.wait(READY)
        except BaseException:
            self.stop()
            raise

    def _become(self, args):
        """In the new process: turns into the app, or leaves with the reason on the terminal."""
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
            os.chdir(self.box.work)
            os.execve(self.box.binary, [str(self.box.binary), *args], self.box.env)
        except BaseException as why:
            print(f"qa_app: can't start {self.box.binary}: {why}", flush=True)
        os._exit(127)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stop()

    def _read(self, seconds):
        """Takes in what the app draws within `seconds`; `False` once it is gone."""
        until = time.monotonic() + seconds
        while (left := until - time.monotonic()) > 0:
            if select.select([self.terminal], [], [], left)[0]:
                try:
                    drawn = os.read(self.terminal, 65536)
                except OSError:  # Linux's end of file
                    drawn = b""
                if not drawn:
                    return False
                self.view.feed(self.output.decode(drawn))
        return True

    def screen(self):
        """The screen's text as a person sees it now, one line per row."""
        self._read(0.2)
        return self.view.text()

    def press(self, keys):
        os.write(self.terminal, keys.encode())
        self._read(0.1)

    def command(self, line):
        """Types `line`, a command or a plain phrase, in the prompt bar and enters it."""
        self.press("\r")
        self.press(line)
        self.press("\r")

    def wait(self, what, seconds=20):
        """Waits until the screen has the text `what`, or until `what()` is true, and gives that."""
        shown = (lambda: what in self.view.text()) if isinstance(what, str) else what
        until = time.monotonic() + seconds
        alive = True
        while not (found := shown()):
            if not alive or time.monotonic() > until:
                why = "the app is gone" if not alive else f"nothing after {seconds} s"
                rows = [r for r in self.view.text().splitlines() if any(c.isalnum() for c in r)]
                raise AssertionError("\n".join([f"waiting for {what!r}: {why}", *rows]))
            alive = self._read(0.1)
        return found

    def stop(self):
        """Quits the app and checks that it is gone. `status` is then its exit code."""
        if self.status is not None:
            return
        try:
            self.press("\x1b")
            self.press("q")
            self.press("q")  # the app asks again while a pipeline or a run goes on
        except OSError:
            pass  # gone already
        if not self._gone_within(5):
            print("qa_app: `q` didn't stop the app; ending it", file=sys.stderr)
            os.kill(self.pid, signal.SIGTERM)
            if not self._gone_within(3):
                os.kill(self.pid, signal.SIGKILL)
                self._gone_within(3)
        os.close(self.terminal)
        self._stop_stand_ins()

    def _gone_within(self, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self._read(0.05)  # an app that can't draw can't quit
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = os.waitstatus_to_exitcode(status)
                return True
        return False

    def _stop_stand_ins(self):
        # Not with `ps`: an agent's sandbox may refuse to run it.
        for file in self.box.root.glob("*.alive"):
            with open(file) as held:
                try:
                    fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    os.kill(int(file.stem), signal.SIGKILL)


class Screen:
    """The text on a terminal's screen. Knows the moves the app draws with, not colours."""

    # Text, or one escape sequence: CSI, OSC (ended by BEL or ST), or a short one.
    PIECE = re.compile(
        r"\x1b\[(?P<args>[0-9;?<>=]*)[ -/]*(?P<end>[@-~])|\x1b\].*?(?:\x07|\x1b\\)"
        r"|\x1b[()].|\x1b[^\[\]()]|(?P<char>[^\x1b])",
        re.DOTALL,
    )

    def __init__(self, rows, cols):
        self.rows, self.cols = rows, cols
        self.row = self.col = 0
        self.cells = [[" "] * cols for _ in range(rows)]
        self.rest = ""  # the start of a sequence whose end hasn't come yet

    def feed(self, text):
        text, at = self.rest + text, 0
        while piece := self.PIECE.match(text, at):
            at = piece.end()
            if piece["char"]:
                self._put(piece["char"])
            elif piece["end"]:
                self._do(piece["end"], piece["args"])
        self.rest = text[at:]

    def _put(self, char):
        if char == "\r":
            self.col = 0
        elif char == "\n":
            self.row = min(self.row + 1, self.rows - 1)
        elif unicodedata.category(char) in ("Mn", "Me", "Cf"):
            self.cells[self.row][max(self.col - 1, 0)] += char
        elif char.isprintable() and self.col < self.cols:
            wide = unicodedata.east_asian_width(char) in "WF"
            self.cells[self.row][self.col] = char
            if wide and self.col + 1 < self.cols:
                self.cells[self.row][self.col + 1] = ""
            self.col += 2 if wide else 1

    def _do(self, end, args):
        numbers = [int(n) if n.isdigit() else 0 for n in args.split(";")]
        first = max(numbers[0], 1)
        if end in "Hf":
            column = max(numbers[1], 1) if len(numbers) > 1 else 1
            self.row, self.col = min(first, self.rows) - 1, min(column, self.cols) - 1
        elif end == "J" and numbers[0] == 2:
            self.cells = [[" "] * self.cols for _ in range(self.rows)]
        elif end == "K" and numbers[0] == 0:
            self.cells[self.row][self.col :] = [" "] * (self.cols - self.col)
        elif end == "G":
            self.col = min(first, self.cols) - 1
        elif end == "C":
            self.col = min(self.col + first, self.cols - 1)

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.cells)


CONFIG = """
[[agents]]
id = "mina"
name = "Mina"
role = "dev"
harness = "claude"

[[agents]]
id = "ren"
name = "Ren"
role = "qa"
harness = "claude"

[[pipeline]]
name = "tdd"
role = "mina"
reviewers = ["ren"]
per_ticket = true
ship = true
"""


def main():
    """Ships one ticket after a fix round and a failed `gh`, across a restart."""
    with Sandbox(*sys.argv[1:2]) as box:
        box.write("hakoniwa.toml", CONFIG)
        box.issues = [{"number": 7, "title": "Add login"}]
        box.replies = [
            Reply("mina", "Added.", do="echo hi > login.txt"),
            Reply("ren", "No test.\nVerdict: block"),
            Reply("mina", "Test added.", do="echo test > test.txt", match="No test."),
            Reply("ren", "Good.\nVerdict: pass"),
        ]
        box.fail_gh("pr create", "rate limit")
        with box.start() as app:
            app.command("/pipeline #7")
            app.wait("rate limit")
        assert app.status == 0, app.status
        with box.start() as app:
            app.wait("rate limit")
            app.press("y")
            assert app.wait(box.ended) == "completed", app.screen()
        assert [c["agent"] for c in box.calls("claude")] == ["mina", "ren", "mina", "ren"]
        files = box.git("show", "--name-only", "--format=%s", "hakoniwa/issue-7", cwd=box.origin)
        assert files.split() == ["Add", "login", "login.txt", "test.txt"], files
    assert not box.root.exists()
    print("qa_app: ok")


if __name__ == "__main__":
    main()
