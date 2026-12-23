//! Lists the tickets a `per_ticket` pipeline stage works through (#33): the project's open
//! GitHub issues labelled `ready-for-agent`, through `gh`.
//!
//! The app core never runs `gh`. It asks for a list with
//! [`crate::app::TicketAction::List`]; the shell calls [`Lister::request`], and hands
//! each answer back with [`crate::app::App::apply_ticket_list`].

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use serde::Deserialize;

use crate::issues::parents_in;
use crate::pipeline::Ticket;

/// Overrides the `gh` program Hakoniwa lists tickets with.
pub const GH_BIN_ENV: &str = "HAKONIWA_GH_BIN";
/// The label that marks an issue as ready for an agent.
pub const READY_LABEL: &str = "ready-for-agent";

/// The `gh` to run: `HAKONIWA_GH_BIN`, else `gh` on the `PATH`.
pub fn gh_bin() -> PathBuf {
    std::env::var_os(GH_BIN_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("gh"))
}

/// What to ask `gh` about each issue.
const FIELDS: &str = "number,title,body,parent";
/// The same for a `gh` older than sub-issues, which refuses a field it doesn't know.
const OLD_FIELDS: &str = "number,title,body";

/// The arguments for listing the ready tickets, with these JSON `fields`.
fn gh_args(fields: &str) -> Vec<&str> {
    vec![
        "issue",
        "list",
        "--state",
        "open",
        "--label",
        READY_LABEL,
        "--json",
        fields,
        "--limit",
        "200",
    ]
}

/// Lists the open `ready-for-agent` issues of the repo in `project`. An error carries
/// `gh`'s own message (not installed, not logged in, not a GitHub repo, …).
pub fn list_ready(gh: &Path, project: &Path) -> Result<Vec<Ticket>, String> {
    let json = match run_gh(gh, project, FIELDS) {
        Err(e) if e.contains("Unknown JSON field") => run_gh(gh, project, OLD_FIELDS),
        listed => listed,
    }?;
    parse_list(&json)
}

/// `gh`'s issue list, as JSON with `fields`.
fn run_gh(gh: &Path, project: &Path, fields: &str) -> Result<String, String> {
    let out = Command::new(gh)
        .args(gh_args(fields))
        .current_dir(project)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "couldn't find '{}': install the GitHub CLI, or set {GH_BIN_ENV}",
                    gh.display()
                )
            } else {
                format!("couldn't start '{}': {e}", gh.display())
            }
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("gh issue list failed ({})", out.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `gh issue list --json` output, with [`FIELDS`] or [`OLD_FIELDS`].
fn parse_list(json: &str) -> Result<Vec<Ticket>, String> {
    #[derive(Deserialize)]
    struct Parent {
        number: u64,
    }
    #[derive(Deserialize)]
    struct Issue {
        number: u64,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        parent: Option<Parent>,
    }
    let issues: Vec<Issue> =
        serde_json::from_str(json).map_err(|e| format!("couldn't read gh's issue list: {e}"))?;
    Ok(issues
        .into_iter()
        .map(|i| Ticket {
            number: i.number,
            title: i.title,
            parents: i
                .parent
                .map(|p| p.number)
                .into_iter()
                .chain(parents_in(&i.body))
                .collect(),
        })
        .collect())
}

/// Lists tickets off the UI thread.
pub struct Lister {
    gh: PathBuf,
    project: PathBuf,
    tx: mpsc::Sender<(String, Result<Vec<Ticket>, String>)>,
    rx: mpsc::Receiver<(String, Result<Vec<Ticket>, String>)>,
}

impl Lister {
    pub fn new(gh: PathBuf, project: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            gh,
            project,
            tx,
            rx,
        }
    }

    /// Starts listing; the answer comes back from [`Lister::poll`] with `tag`.
    pub fn request(&self, tag: String) {
        let (gh, project, tx) = (self.gh.clone(), self.project.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((tag, list_ready(&gh, &project)));
        });
    }

    /// The lists that came back since the last call.
    pub fn poll(&self) -> Vec<(String, Result<Vec<Ticket>, String>)> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    /// A stand-in for `gh` that records its arguments and folder, then runs `body`.
    pub(crate) fn fake_gh(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("fake-gh");
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             {{ printf 'cwd=%s\\n' \"$(pwd)\"; for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; }} > \"$(dirname \"$0\")/gh.log\"\n{body}\n"
        );
        fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // See the dispatch tests' fake harness: wait out "Text file busy".
        const ETXTBSY: i32 = 26;
        for _ in 0..200 {
            match Command::new(&bin).arg("--probe").status() {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => break,
            }
        }
        bin
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-tickets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_ready_tickets_come_from_gh() {
        let dir = temp_dir("list");
        let gh = fake_gh(
            &dir,
            r#"echo '[{"number":12,"title":"Add a parser"},{"number":9,"title":"Fix login"}]'"#,
        );
        let tickets = list_ready(&gh, &dir).unwrap();
        assert_eq!(
            tickets,
            [
                Ticket {
                    number: 12,
                    title: "Add a parser".into(),
                    parents: vec![],
                },
                Ticket {
                    number: 9,
                    title: "Fix login".into(),
                    parents: vec![],
                },
            ]
        );
        let log = fs::read_to_string(dir.join("gh.log")).unwrap();
        let args: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("arg=")).collect();
        assert_eq!(args, gh_args(FIELDS));
        // `pwd` resolves symlinks (macOS temp folders live under /private/var).
        assert!(
            log.starts_with(&format!("cwd={}", dir.canonicalize().unwrap().display())),
            "{log}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tickets_parents_come_from_its_sub_issue_link_and_its_body() {
        let parents = |issue: &str| {
            parse_list(&format!("[{issue}]")).unwrap()[0]
                .parents
                .clone()
        };
        let with_body = |body: &str| {
            parents(&serde_json::json!({"number": 1, "title": "T", "body": body}).to_string())
        };
        assert_eq!(
            parents(r#"{"number":1,"title":"T","body":"","parent":{"number":67}}"#),
            [67]
        );
        assert!(parents(r#"{"number":1,"title":"T","parent":null}"#).is_empty());
        assert_eq!(
            with_body("## Parent\r\n\r\n#67. Spec: #150.\r\n\r\n## What to build\r\n\r\nLike #9."),
            [67, 150]
        );
        // What blocks it isn't its parent.
        assert_eq!(
            with_body("\nPart of #102 (Piece d of 4). Blocked by #105."),
            [102]
        );
        assert!(with_body("## What to build\nIt is part of #3.\n\n## Blocked by\n- #4").is_empty());
    }

    #[test]
    fn a_gh_too_old_to_know_parents_still_lists() {
        let dir = temp_dir("old-gh");
        let gh = fake_gh(
            &dir,
            r##"case "$*" in *parent*) echo 'Unknown JSON field: "parent"' >&2; exit 1;; esac
echo '[{"number":12,"title":"T","body":"Part of #7"}]'"##,
        );
        assert_eq!(list_ready(&gh, &dir).unwrap()[0].parents, [7]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_gh_failure_says_what_gh_said() {
        let dir = temp_dir("fail");
        let gh = fake_gh(
            &dir,
            "echo 'To get started with GitHub CLI, please run:  gh auth login' >&2\nexit 4",
        );
        assert_eq!(
            list_ready(&gh, &dir).unwrap_err(),
            "To get started with GitHub CLI, please run:  gh auth login"
        );
        let bad = fake_gh(&dir, "echo 'not json'");
        assert!(
            list_ready(&bad, &dir)
                .unwrap_err()
                .starts_with("couldn't read gh's issue list")
        );
        let missing = list_ready(&dir.join("no-such-gh"), &dir).unwrap_err();
        assert!(missing.contains("install the GitHub CLI"), "{missing}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lister_answers_with_the_requests_tag() {
        let dir = temp_dir("lister");
        let gh = fake_gh(&dir, r#"echo '[{"number":3,"title":"T"}]'"#);
        let lister = Lister::new(gh, dir.clone());
        lister.request("pipeline:1:4".into());
        let deadline = Instant::now() + Duration::from_secs(10);
        let answers = loop {
            let a = lister.poll();
            if !a.is_empty() {
                break a;
            }
            assert!(Instant::now() < deadline, "no answer");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(answers[0].0, "pipeline:1:4");
        assert_eq!(answers[0].1.as_ref().unwrap()[0].number, 3);
        let _ = fs::remove_dir_all(&dir);
    }
}
