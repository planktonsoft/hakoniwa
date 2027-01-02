//! Runs the real `hakoniwa`: its commands, and the office itself in a terminal of its own.
#![cfg(unix)]

use std::{
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Long enough for a slow, busy CI machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// An empty project folder, which is also `HOME`.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("hakoniwa-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hakoniwa"));
        command.args(args).current_dir(&self.0).env("HOME", &self.0);
        // These tests may themselves run inside an agent that Hakoniwa started.
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with("HAKONIWA_") || name.starts_with("XDG_") || name == "TMUX" {
                command.env_remove(name);
            }
        }
        command
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that doesn't read its input may be gone already.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).unwrap_or_default()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn help_and_mistakes() {
    let project = Project::new("help");
    let help = project.run(&["--help"], "");
    assert!(help.status.success() && stdout(&help).contains("USAGE:"));
    let wrong = project.run(&["--nonsense"], "");
    assert_eq!(wrong.status.code(), Some(1));
    assert!(stderr(&wrong).starts_with("hakoniwa: "));
    // A config that doesn't load is reported before the terminal is touched.
    let config = project.run(&["--config", "missing.toml"], "");
    assert_eq!(config.status.code(), Some(1));
    assert_eq!(stdout(&config), "");
}

#[test]
fn a_bad_price_stops_it_at_startup() {
    let project = Project::new("bad-price");
    fs::write(
        project.0.join("hakoniwa.toml"),
        "[pricing.\"gpt-5.1-codex\"]\ninput = 1.25\nouput = 10.0\n",
    )
    .unwrap();
    let out = project.run(&[], "");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    let error = stderr(&out);
    assert!(error.contains("pricing.\"gpt-5.1-codex\".ouput"), "{error}");
}

#[test]
fn setup_commands_print_what_they_did() {
    let project = Project::new("setup");
    let connect = project.run(&["connect", "claude"], "");
    assert!(connect.status.success(), "{}", stderr(&connect));
    assert!(!stdout(&connect).is_empty());
    assert!(project.0.join(".claude").is_dir());
    let skills = project.run(&["skills", "list"], "");
    assert!(skills.status.success(), "{}", stderr(&skills));
    assert!(
        !project
            .run(&["skills", "remove", "nope"], "")
            .status
            .success()
    );
}

#[test]
fn agents_commands_answer_and_exit_as_promised() {
    let project = Project::new("agents");
    let emit = project.run(&["emit", "--agent", "mina", "--log", "hi"], "");
    assert!(emit.status.success(), "{}", stderr(&emit));
    assert!(project.read(".hakoniwa/events.jsonl").contains("mina"));

    // Whatever a hook is given, it answers with JSON and success.
    let tool =
        r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#;
    for stdin in [tool, "not json"] {
        let hook = project.run(&["hook", "--agent", "ren"], stdin);
        assert!(hook.status.success());
        assert_eq!(stdout(&hook), "{}\n");
    }
    assert!(project.read(".hakoniwa/events.jsonl").contains("ren"));

    let gate = project.run(&["gate", "--agent", "mina", "--summary", "Deploy"], "");
    assert_eq!(gate.status.code(), Some(3), "no office is open");
    assert!(stderr(&gate).starts_with("hakoniwa gate: no answer"));

    let run = project.run(&["run", "--agent", "nobody", "hello"], "");
    assert_eq!(run.status.code(), Some(1));
}

/// Runs `args`, which must exit with 1, say `problem` on stderr and print nothing on stdout.
fn fails(project: &Project, args: &[&str], problem: &str) {
    let out = project.run(args, "");
    assert_eq!(out.status.code(), Some(1), "{args:?}");
    assert_eq!(stdout(&out), "", "{args:?}");
    assert!(stderr(&out).contains(problem), "{}", stderr(&out));
}

/// Records pipeline 1000, which completed, then 200000, which hasn't ended and has a hostile
/// input. `office.toml` says where. Two lines of `metrics.jsonl` and one of `runs.jsonl` can't
/// be read.
fn record_pipelines(project: &Project) {
    // Not in the default folder: the files are next to the configured events file.
    let state = project.0.join("state");
    fs::create_dir_all(&state).unwrap();
    let config = "[studio]\nevents_file = \"state/events.jsonl\"\n";
    fs::write(project.0.join("office.toml"), config).unwrap();
    let log = r##"{"v":1,"at_ms":1000,"pipeline":1000,"kind":"started","input":"#42","from":"tdd","stages":[]}
{"v":1,"at_ms":1000,"pipeline":1000,"kind":"run","tag":"pipeline:1000:0:1","stage":"tdd","agent":"dev","run_kind":"work","round":1}
{"v":1,"at_ms":121000,"pipeline":1000,"kind":"ended","outcome":"completed"}
{"v":1,"at_ms":200000,"pipeline":200000,"kind":"started","input":"evil \u001b[31m\u202einput","from":"tdd","stages":[]}
{"v":1,"at_ms":200000,"pipeline":200000,"kind":"napped"}
{"v":1,"at_ms":2000"##;
    fs::write(state.join("metrics.jsonl"), log).unwrap();
    let runs = r#"{"v":1,"agent":"dev","prompt":"p","ok":true,"duration_ms":60000,"queued_ms":3000,"tag":"pipeline:1000:0:1"}
cut off
"#;
    fs::write(state.join("runs.jsonl"), runs).unwrap();
}

/// Says how many lines of each file [`record_pipelines`] wrote were skipped.
fn assert_skipped_are_counted(out: &Output) {
    let skipped = stderr(out);
    assert!(skipped.contains("skipped 2 lines"), "{skipped}");
    assert!(skipped.contains("skipped 1 line "), "{skipped}");
}

#[test]
fn metrics_shows_the_last_pipeline_or_the_one_you_name() {
    let project = Project::new("metrics");
    fails(&project, &["metrics"], "no pipeline is recorded in");
    record_pipelines(&project);

    let last = project.run(&["metrics", "--config", "office.toml"], "");
    assert!(last.status.success(), "{}", stderr(&last));
    let shown = stdout(&last);
    assert!(
        shown.starts_with("evil ⟨U+202E⟩input · not ended\n"),
        "{shown}"
    );
    assert_skipped_are_counted(&last);

    let first = project.run(&["metrics", "1000", "-c", "office.toml"], "");
    let shown = stdout(&first);
    assert!(shown.starts_with("#42 · completed\nStarted 19"), "{shown}");
    assert!(shown.contains(", took 2m\n"), "{shown}");
    assert!(shown.contains("Agent time      1m   (1 run)\n"), "{shown}");
    assert!(shown.contains("Queued          3s\n"), "{shown}");
    let unknown = ["metrics", "7", "-c", "office.toml"];
    fails(&project, &unknown, "no pipeline 7 in");
}

#[test]
fn a_project_on_gitlab_reads_of_merge_requests() {
    let project = Project::new("on-gitlab");
    record_pipelines(&project);
    let log = project.0.join("state/metrics.jsonl");
    let shipped = r##"{"v":1,"at_ms":1,"pipeline":1,"kind":"started","input":"auth","from":"tdd","stages":[]}
{"v":1,"at_ms":2,"pipeline":1,"kind":"shipped","ticket":1}
"##;
    fs::write(log, shipped).unwrap();
    let bad = "[[pipeline]]\nname = \"tdd\"\nrole = \"dev\"\nship = true\n";
    fs::write(project.0.join("bad.toml"), bad).unwrap();
    let git = |args: &[&str]| {
        let mut git = Command::new("git");
        let done = git.args(args).current_dir(&project.0).status().unwrap();
        assert!(done.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "git@github.com:o/r.git"]);
    for (origin, request) in [
        ("git@github.com:o/r.git", "pull request"),
        ("git@gitlab.example.org:o/r.git", "merge request"),
    ] {
        git(&["remote", "set-url", "origin", origin]);
        let report = project.run(&["metrics", "1", "-c", "office.toml"], "");
        let shown = stdout(&report);
        let title = format!("auth · not ended · 1 {request}\n");
        assert!(shown.starts_with(&title), "{shown}{}", stderr(&report));
        let told = format!("it opens a {request} per ticket");
        fails(&project, &["-c", "bad.toml"], &told);
    }
}

#[test]
fn github_tickets_are_refused_at_startup_when_origin_is_on_gitlab() {
    let project = Project::new("github-tickets");
    let toml = "[studio]\ntickets = \"github\"\n";
    fs::write(project.0.join("office.toml"), toml).unwrap();
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "origin", "git@gitlab.example.org:o/r.git"],
    ] {
        let mut git = Command::new("git");
        let done = git.args(args).current_dir(&project.0).status().unwrap();
        assert!(done.success(), "{args:?}");
    }
    let told = "tickets = \"github\" can't be used, as the project is on GitLab";
    fails(&project, &["-c", "office.toml"], told);
}

#[test]
fn metrics_lists_every_pipeline_newest_first() {
    let project = Project::new("metrics-list");
    fails(
        &project,
        &["metrics", "--list"],
        "no pipeline is recorded in",
    );
    record_pipelines(&project);

    let list = project.run(&["metrics", "--list", "-c", "office.toml"], "");
    assert!(list.status.success(), "{}", stderr(&list));
    assert_skipped_are_counted(&list);
    let shown = stdout(&list);
    let lines: Vec<&str> = shown.lines().collect();
    assert_eq!(lines.len(), 2, "{shown}");
    assert!(lines[0].starts_with("200000  19"), "{shown}");
    assert!(lines[0].contains("  not ended  "), "{shown}");
    assert!(lines[0].ends_with("  evil ⟨U+202E⟩input"), "{shown}");
    assert!(lines[1].starts_with("  1000  19"), "{shown}");
    assert!(lines[1].ends_with("  completed  2m  #42"), "{shown}");
}

#[test]
fn metrics_prints_json_for_one_pipeline_and_for_the_list() {
    let project = Project::new("metrics-json");
    for args in [&["metrics", "--json"][..], &["metrics", "--list", "--json"]] {
        fails(&project, args, "no pipeline is recorded in");
    }
    record_pipelines(&project);
    let unknown = ["metrics", "7", "--json", "-c", "office.toml"];
    fails(&project, &unknown, "no pipeline 7 in");

    let json = |args: &[&str]| -> serde_json::Value {
        let out = project.run(&[args, &["--json", "-c", "office.toml"]].concat(), "");
        assert!(out.status.success(), "{}", stderr(&out));
        assert_skipped_are_counted(&out);
        let shown = stdout(&out);
        assert!(!shown.contains(['\u{1b}', '\u{202e}']), "{shown}");
        serde_json::from_str(&shown).unwrap()
    };
    let first = json(&["metrics", "1000"]);
    assert_eq!(first["v"], 1);
    assert_eq!(first["pipeline"], 1000);
    assert_eq!(first["took_ms"], 120_000);
    assert_eq!(first["agent"]["work"]["ms"], 60_000);
    assert_eq!(first["queued_ms"], 3_000);
    let last = json(&["metrics"]);
    assert_eq!(last["input"], "evil ⟨U+202E⟩input");
    assert_eq!(
        json(&["metrics", "--list"]),
        serde_json::json!([last, first])
    );
}

#[test]
fn run_waits_for_the_agent_and_exits_as_its_run_did() {
    let project = Project::new("run");
    let config = "[[agents]]\nid = \"dev\"\nharness = \"claude\"\n\n\
                  [[agents]]\nid = \"kim\"\nharness = \"codex\"\n";
    fs::write(project.0.join("hakoniwa.toml"), config).unwrap();
    // Stands in for both programs: fails when asked to, and says which session it is.
    let script = r#"#!/bin/sh
case "$*" in *fail*) echo "no credit" >&2; exit 7 ;; esac
echo '{"type":"result","is_error":false,"result":"All green","session_id":"s-1"}'
"#;
    let agent = project.0.join("agent.sh");
    fs::write(&agent, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&agent, mode).unwrap();
    let run = |args: &[&str]| {
        let mut command = project.command(&[&["run", "--agent"], args].concat());
        command
            .env("HAKONIWA_CLAUDE_BIN", &agent)
            .env("HAKONIWA_CODEX_BIN", project.0.join("missing"));
        command.output().unwrap()
    };

    let done = run(&["dev", "check it"]);
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(stdout(&done), "All green\n");
    let said = stderr(&done);
    assert!(said.contains("Hakoniwa isn't open"), "{said}");
    assert!(said.contains("dev started"), "{said}");
    assert!(said.ends_with("dev finished (session s-1)\n"), "{said}");

    let failed = run(&["dev", "--resume", "last", "fail now"]);
    assert_eq!(failed.status.code(), Some(7));
    let said = stderr(&failed);
    assert!(said.contains("dev resumed session s-1"), "{said}");
    assert!(said.contains("no credit"), "{said}");
    assert!(said.ends_with("dev failed (session s-1)\n"), "{said}");

    let missing = run(&["kim", "check it"]);
    assert_eq!(missing.status.code(), Some(1));
    let said = stderr(&missing);
    assert!(said.contains("Codex CLI runs headless"), "{said}");
    assert!(
        said.contains("install Codex CLI, or set HAKONIWA_CODEX_BIN"),
        "{said}"
    );
}

/// `hakoniwa` running in a pseudo-terminal.
struct Session {
    child: Child,
    keyboard: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Session {
    fn start(project: &Project, args: &[&str]) -> Self {
        let mut size = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // Linux takes a const pointer here, macOS a mutable one.
        let size = &raw mut size;
        let (mut outer, mut inner) = (0, 0);
        let null = std::ptr::null_mut();
        // SAFETY: the pointers are to locals, or null where openpty allows it.
        let made = unsafe { libc::openpty(&mut outer, &mut inner, null, null.cast(), size) };
        assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: openpty just made both, and nothing else owns them.
        let (keyboard, inner) = unsafe { (File::from_raw_fd(outer), OwnedFd::from_raw_fd(inner)) };

        let mut command = project.command(args);
        command
            .env("TERM", "xterm-256color")
            .stdin(inner.try_clone().unwrap())
            .stdout(inner.try_clone().unwrap())
            .stderr(inner);
        // SAFETY: both calls are allowed between fork and exec.
        unsafe {
            command.pre_exec(|| {
                // The pseudo-terminal becomes the terminal of a session of its own.
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();

        let screen = Arc::new(Mutex::new(Vec::new()));
        let (seen, mut output) = (Arc::clone(&screen), keyboard.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(n @ 1..) = output.read(&mut chunk) {
                seen.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        Self {
            child,
            keyboard,
            screen,
        }
    }

    fn wait_for(&mut self, what: &str, done: impl Fn(&[u8]) -> bool) {
        let start = Instant::now();
        while !done(&self.screen.lock().unwrap()) {
            let gone = self.child.try_wait().unwrap();
            assert!(gone.is_none(), "stopped before {what}: {gone:?}");
            assert!(start.elapsed() < PATIENCE, "no {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Presses `q` until it quits: asking the terminal what it can do may take the first one.
    fn quit(mut self) -> (ExitStatus, Vec<u8>) {
        let start = Instant::now();
        loop {
            let _ = self.keyboard.write_all(b"q");
            std::thread::sleep(Duration::from_millis(200));
            if let Some(status) = self.child.try_wait().unwrap() {
                return (status, self.screen.lock().unwrap().clone());
            }
            assert!(start.elapsed() < PATIENCE, "q didn't quit");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Already gone, unless a check failed.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn shows(screen: &[u8], text: &str) -> bool {
    screen.windows(text.len()).any(|w| w == text.as_bytes())
}

const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";

fn exists(project: &Project, file: &str) -> bool {
    Path::new(&project.0).join(file).exists()
}

#[test]
fn the_office_opens_says_it_is_there_and_gives_the_terminal_back() {
    let project = Project::new("office");
    let mut office = Session::start(&project, &["--events", "log/events.jsonl"]);
    office.wait_for("office", |screen| shows(screen, "HAKONIWA"));
    assert!(exists(&project, "log/tui.alive"));
    let (status, screen) = office.quit();
    assert!(status.success());
    assert!(shows(&screen, LEAVE_ALTERNATE_SCREEN));
    assert!(!exists(&project, "log/tui.alive"));
}

#[test]
fn an_office_that_cant_open_gives_the_terminal_back_and_doesnt_say_it_is_there() {
    let project = Project::new("no-terminal");
    let mut command = project.command(&["--events", "log/events.jsonl"]);
    command.stdin(Stdio::null());
    // SAFETY: setsid is allowed between fork and exec.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            // Without the terminal these tests may have been started from.
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let out = command.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("hakoniwa: "), "{}", stderr(&out));
    assert!(stdout(&out).contains(LEAVE_ALTERNATE_SCREEN));
    assert!(!exists(&project, "log/tui.alive"));
}

#[test]
fn the_demo_opens_and_writes_nothing() {
    let project = Project::new("demo");
    let mut demo = Session::start(&project, &["--demo"]);
    demo.wait_for("demo", |screen| shows(screen, "DEMO"));
    let (status, _) = demo.quit();
    assert!(status.success());
    assert_eq!(fs::read_dir(&project.0).unwrap().count(), 0);
}
