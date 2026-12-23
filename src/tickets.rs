//! Lists the tickets a `per_ticket` pipeline stage works through (#33): the project's open
//! GitHub issues labelled `ready-for-agent`, through `gh`.
//!
//! The app core never runs `gh`. It asks for a list with
//! [`crate::app::RunAction::ListTickets`]; the shell calls [`Lister::request`], and hands
//! each answer back with [`crate::app::App::apply_ticket_list`].

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use serde::Deserialize;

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

/// The arguments for listing the ready tickets.
pub fn gh_args() -> Vec<&'static str> {
    vec![
        "issue",
        "list",
        "--state",
        "open",
        "--label",
        READY_LABEL,
        "--json",
        "number,title",
        "--limit",
        "200",
    ]
}

/// Lists the open `ready-for-agent` issues of the repo in `project`. An error carries
/// `gh`'s own message (not installed, not logged in, not a GitHub repo, …).
pub fn list_ready(gh: &Path, project: &Path) -> Result<Vec<Ticket>, String> {
    let out = Command::new(gh)
        .args(gh_args())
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
    parse_list(&String::from_utf8_lossy(&out.stdout))
}

/// `gh issue list --json number,title` output.
fn parse_list(json: &str) -> Result<Vec<Ticket>, String> {
    #[derive(Deserialize)]
    struct Issue {
        number: u64,
        title: String,
    }
    let issues: Vec<Issue> =
        serde_json::from_str(json).map_err(|e| format!("couldn't read gh's issue list: {e}"))?;
    Ok(issues
        .into_iter()
        .map(|i| Ticket {
            number: i.number,
            title: i.title,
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
                    title: "Add a parser".into()
                },
                Ticket {
                    number: 9,
                    title: "Fix login".into()
                },
            ]
        );
        let log = fs::read_to_string(dir.join("gh.log")).unwrap();
        let args: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("arg=")).collect();
        assert_eq!(args, gh_args());
        // `pwd` resolves symlinks (macOS temp folders live under /private/var).
        assert!(
            log.starts_with(&format!("cwd={}", dir.canonicalize().unwrap().display())),
            "{log}"
        );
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
