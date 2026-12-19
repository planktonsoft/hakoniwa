//! Takes a `ship` stage's tickets to pull requests: the git and `gh` work around each one.
//!
//! The app core never runs them. It asks with [`crate::app::RunAction::PrepareTickets`] and
//! [`crate::app::RunAction::ShipTicket`]; the shell calls [`Shipper`], and hands each answer
//! back with [`crate::app::App::apply_ship_answer`].
//!
//! - **Prepare**, before the first ticket: the agent's folder must be clean. It is moved to
//!   an up-to-date `origin/<default branch>` (detached), so the first ticket starts from it.
//! - **Ship**, once a ticket's work passed review: what the agent left becomes branch
//!   `hakoniwa/issue-<n>` (its uncommitted changes committed), which is pushed and opened as a
//!   pull request into the ticket before's branch (or the default branch for the first).
//!   The folder stays at that commit, detached, so the next ticket builds on it without
//!   moving a branch that is already shipped. The issue loses its
//!   `ready-for-agent` label: it isn't waiting for an agent any more.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use crate::tickets::READY_LABEL;

/// GitHub's limit on a pull request body is 65536 characters; leave room.
const MAX_BODY_CHARS: usize = 60_000;

/// The branch a ticket's work is shipped on.
pub fn branch_name(ticket: u64) -> String {
    format!("hakoniwa/issue-{ticket}")
}

/// One ticket to ship, as the core decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShipRequest {
    pub ticket: u64,
    pub title: String,
    pub body: String,
    /// The branch the pull request goes into: the ticket before's, or the default branch.
    /// The ticket's commits are counted from its copy on `origin`.
    pub base_branch: String,
}

/// A ticket's pull request, opened (or found already open).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shipped {
    pub branch: String,
    pub url: String,
    /// Something that went wrong after the pull request was open (the label stayed).
    pub warning: Option<String>,
}

/// What the shell hands back for a request, with the request's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShipAnswer {
    /// The folder is ready; the default branch's name.
    Prepared(Result<String, String>),
    Shipped(Result<Shipped, String>),
}

/// The programs to run.
#[derive(Clone, Debug)]
pub struct Tools {
    pub git: PathBuf,
    pub gh: PathBuf,
}

impl Tools {
    /// `git` on the `PATH`, and the `gh` tickets are listed with.
    pub fn from_env() -> Self {
        Self {
            git: PathBuf::from("git"),
            gh: crate::tickets::gh_bin(),
        }
    }
}

/// Runs `program args` in `dir`, returning trimmed stdout, or an error naming the command
/// with the program's own message.
fn run(program: &Path, dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| format!("couldn't start '{}': {e}", program.display()))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let name = program.file_name().map_or_else(
        || program.display().to_string(),
        |n| n.to_string_lossy().into(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(format!(
        "{name} {} failed: {}",
        args.first().copied().unwrap_or(""),
        if stderr.is_empty() {
            out.status.to_string()
        } else {
            stderr
        }
    ))
}

/// Gets the folder ready for the first ticket, and returns the default branch's name.
pub fn prepare(tools: &Tools, dir: &Path) -> Result<String, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let dirty = git(&["status", "--porcelain"])?;
    if !dirty.is_empty() {
        return Err(format!(
            "'{}' has uncommitted changes; commit or stash them, then start the pipeline again",
            dir.display()
        ));
    }
    let head = git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).map_err(|e| {
        format!(
            "couldn't tell origin's default branch ({e}); run git remote set-head origin --auto"
        )
    })?;
    let default = head.strip_prefix("origin/").unwrap_or(&head).to_string();
    git(&["fetch", "--quiet", "origin", &default])?;
    git(&[
        "switch",
        "--quiet",
        "--detach",
        &format!("origin/{default}"),
    ])?;
    Ok(default)
}

/// Commits, pushes and opens the pull request for a ticket's work.
pub fn ship(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<Shipped, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let gh = |args: &[&str]| run(&tools.gh, dir, args);
    let n = req.ticket.to_string();
    let branch = branch_name(req.ticket);
    // `-C`: the hakoniwa/ branches are Hakoniwa's own, so a rerun takes the name back.
    git(&["switch", "--quiet", "-C", &branch])?;
    git(&["add", "--all"])?;
    if git(&["diff", "--cached", "--quiet"]).is_err() {
        git(&[
            "commit",
            "--quiet",
            "-m",
            req.title.trim(),
            "-m",
            &format!("Refs #{n}"),
        ])?;
    }
    let ahead = git(&[
        "rev-list",
        "--count",
        &format!("origin/{}..HEAD", req.base_branch),
    ])?;
    if ahead == "0" {
        return Err(format!(
            "#{n} left no changes, so there is no pull request to open"
        ));
    }
    git(&["push", "--quiet", "--set-upstream", "origin", &branch])?;
    // The next ticket's commits must not move a branch that is already shipped.
    git(&["switch", "--quiet", "--detach"])?;
    let open = gh(&[
        "pr",
        "list",
        "--head",
        &branch,
        "--state",
        "open",
        "--json",
        "url",
        "--jq",
        ".[0].url // empty",
    ])?;
    let url = if open.is_empty() {
        let body: String = req.body.chars().take(MAX_BODY_CHARS).collect();
        let out = gh(&[
            "pr",
            "create",
            "--base",
            &req.base_branch,
            "--head",
            &branch,
            "--title",
            req.title.trim(),
            "--body",
            &body,
        ])?;
        // `gh pr create` prints the new pull request's URL last.
        out.lines().last().unwrap_or("").trim().to_string()
    } else {
        open
    };
    let warning = gh(&["issue", "edit", &n, "--remove-label", READY_LABEL])
        .err()
        .map(|e| format!("#{n} kept its {READY_LABEL} label: {e}"));
    Ok(Shipped {
        branch,
        url,
        warning,
    })
}

/// Does the git and `gh` work off the UI thread.
pub struct Shipper {
    tools: Tools,
    tx: mpsc::Sender<(String, ShipAnswer)>,
    rx: mpsc::Receiver<(String, ShipAnswer)>,
}

impl Shipper {
    pub fn new(tools: Tools) -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tools, tx, rx }
    }

    /// Gets `dir` ready; the answer comes back from [`Shipper::poll`] with `tag`.
    pub fn prepare(&self, tag: String, dir: Result<PathBuf, String>) {
        let (tools, tx) = (self.tools.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let answer = dir.and_then(|d| prepare(&tools, &d));
            let _ = tx.send((tag, ShipAnswer::Prepared(answer)));
        });
    }

    /// Ships `req` from `dir`; the answer comes back from [`Shipper::poll`] with `tag`.
    pub fn ship(&self, tag: String, dir: Result<PathBuf, String>, req: ShipRequest) {
        let (tools, tx) = (self.tools.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let answer = dir.and_then(|d| ship(&tools, &d, &req));
            let _ = tx.send((tag, ShipAnswer::Shipped(answer)));
        });
    }

    /// The answers that came back since the last call.
    pub fn poll(&self) -> Vec<(String, ShipAnswer)> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hakoniwa-ship-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        run(Path::new("git"), dir, args).unwrap()
    }

    /// A clone of a bare `origin` with one commit on `main`, and a fake `gh` that logs
    /// every call and answers `pr list` with `$open` and `pr create` with a URL.
    fn repo(name: &str, open: &str) -> (PathBuf, Tools) {
        let root = temp_dir(name);
        let origin = root.join("origin.git");
        let work = root.join("work");
        git(
            &root,
            &["init", "--quiet", "--bare", "-b", "main", "origin.git"],
        );
        git(
            &root,
            &["clone", "--quiet", origin.to_str().unwrap(), "work"],
        );
        for (k, v) in [("user.name", "Test"), ("user.email", "test@example.com")] {
            git(&work, &["config", k, v]);
        }
        fs::write(work.join("README"), "hi\n").unwrap();
        git(&work, &["add", "README"]);
        git(&work, &["commit", "--quiet", "-m", "first"]);
        git(&work, &["push", "--quiet", "origin", "main"]);
        git(&work, &["remote", "set-head", "origin", "--auto"]);
        let gh = crate::tickets::tests::fake_gh(
            &root,
            &format!(
                "printf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/gh-calls.log\"\n\
                 case \"$1 $2\" in\n\
                   'pr list') echo '{open}' ;;\n\
                   'pr create') echo 'Creating pull request'; echo 'https://github.com/o/r/pull/7' ;;\n\
                 esac"
            ),
        );
        (
            work,
            Tools {
                git: PathBuf::from("git"),
                gh,
            },
        )
    }

    fn gh_calls(work: &Path) -> Vec<String> {
        fs::read_to_string(work.parent().unwrap().join("gh-calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn request(ticket: u64, base: &str) -> ShipRequest {
        ShipRequest {
            ticket,
            title: format!("Ticket {ticket}"),
            body: format!("Closes #{ticket}"),
            base_branch: base.into(),
        }
    }

    #[test]
    fn tickets_ship_as_stacked_pull_requests() {
        let (work, tools) = repo("stack", "");
        assert_eq!(prepare(&tools, &work).unwrap(), "main");
        assert_eq!(git(&work, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");

        // The first ticket's work, left uncommitted, goes into main.
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let first = ship(&tools, &work, &request(12, "main")).unwrap();
        assert_eq!(first.branch, "hakoniwa/issue-12");
        assert_eq!(first.url, "https://github.com/o/r/pull/7");
        assert_eq!(first.warning, None);
        assert_eq!(
            git(&work, &["log", "-1", "--format=%s%n%b"]),
            "Ticket 12\nRefs #12"
        );
        assert_eq!(git(&work, &["status", "--porcelain"]), "");
        // Left detached at the shipped commit.
        assert_eq!(git(&work, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
        let shipped_12 = git(&work, &["rev-parse", "hakoniwa/issue-12"]);
        let pushed = git(
            &work,
            &["ls-remote", "--heads", "origin", "hakoniwa/issue-12"],
        );
        assert!(pushed.ends_with("refs/heads/hakoniwa/issue-12"), "{pushed}");

        // The second, committed by the agent itself, builds on the first and goes into it.
        fs::write(work.join("b.txt"), "b\n").unwrap();
        git(&work, &["add", "b.txt"]);
        git(&work, &["commit", "--quiet", "-m", "agent's own commit"]);
        let second = ship(&tools, &work, &request(13, "hakoniwa/issue-12")).unwrap();
        assert_eq!(second.branch, "hakoniwa/issue-13");
        // The second ticket's commit didn't move the first ticket's branch.
        assert_eq!(git(&work, &["rev-parse", "hakoniwa/issue-12"]), shipped_12);
        assert_eq!(
            git(
                &work,
                &["log", "--format=%s", "origin/main..hakoniwa/issue-13"]
            ),
            "agent's own commit\nTicket 12"
        );

        let calls = gh_calls(&work);
        assert_eq!(
            calls,
            [
                "pr list --head hakoniwa/issue-12 --state open --json url --jq .[0].url // empty",
                "pr create --base main --head hakoniwa/issue-12 --title Ticket 12 --body Closes #12",
                "issue edit 12 --remove-label ready-for-agent",
                "pr list --head hakoniwa/issue-13 --state open --json url --jq .[0].url // empty",
                "pr create --base hakoniwa/issue-12 --head hakoniwa/issue-13 --title Ticket 13 --body Closes #13",
                "issue edit 13 --remove-label ready-for-agent",
            ]
        );
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn an_open_pull_request_is_reused() {
        let (work, tools) = repo("reuse", "https://github.com/o/r/pull/3");
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let shipped = ship(&tools, &work, &request(12, "main")).unwrap();
        assert_eq!(shipped.url, "https://github.com/o/r/pull/3");
        assert!(!gh_calls(&work).iter().any(|c| c.starts_with("pr create")));
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_dirty_folder_or_a_ticket_without_changes_is_refused() {
        let (work, tools) = repo("refuse", "");
        fs::write(work.join("stray.txt"), "x\n").unwrap();
        let err = prepare(&tools, &work).unwrap_err();
        assert!(err.contains("has uncommitted changes"), "{err}");
        fs::remove_file(work.join("stray.txt")).unwrap();

        prepare(&tools, &work).unwrap();
        let err = ship(&tools, &work, &request(12, "main")).unwrap_err();
        assert!(err.contains("#12 left no changes"), "{err}");
        assert!(gh_calls(&work).is_empty());
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_label_that_cant_be_removed_is_a_warning_not_a_failure() {
        let (work, mut tools) = repo("label", "");
        tools.gh = crate::tickets::tests::fake_gh(
            work.parent().unwrap(),
            "case \"$1 $2\" in\n\
               'pr create') echo 'https://github.com/o/r/pull/9' ;;\n\
               'issue edit') echo 'no permission' >&2; exit 1 ;;\n\
             esac",
        );
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let shipped = ship(&tools, &work, &request(12, "main")).unwrap();
        assert_eq!(shipped.url, "https://github.com/o/r/pull/9");
        let warning = shipped.warning.unwrap();
        assert!(
            warning.contains("#12 kept its ready-for-agent label"),
            "{warning}"
        );
        assert!(warning.contains("no permission"), "{warning}");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }
}
