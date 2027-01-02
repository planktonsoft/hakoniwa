//! Takes a `ship` stage's tickets to pull requests: the git and `gh` work around each one. On
//! GitLab they are merge requests, opened by [`crate::gitlab`].
//!
//! The app core never runs them. It asks with [`crate::app::TicketAction::Prepare`] and
//! [`crate::app::TicketAction::Ship`]; the shell calls [`Shipper`], and hands each answer
//! back with [`crate::app::App::apply_ship_answer`].
//!
//! - **Prepare**, before the first ticket: whatever the folder holds that isn't committed
//!   (often files an earlier stage's agent left in the shared folder) is stashed, so
//!   nothing is lost and nothing stray lands in the first ticket's pull request. The folder
//!   is then moved to an up-to-date `origin/<default branch>` (detached), so the first
//!   ticket starts from it.
//! - **Ship**, once a ticket's work passed review: what the agent left becomes branch
//!   `hakoniwa/issue-<n>`, or `hakoniwa/plan-<feature>-<n>` for a local ticket (its
//!   uncommitted changes committed, its Why in the last commit's message), which is pushed
//!   and opened as a pull request into the ticket before's branch (or the default branch for
//!   the first).
//!   The folder stays at that commit, detached, so the next ticket builds on it without
//!   moving a branch that is already shipped. An issue that had the `ready-for-agent` label
//!   loses it: it isn't waiting for an agent any more. One worked without it keeps its labels.
//!   A local ticket's file is marked as shipped instead, and no issue is touched.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use crate::forge::Forge;
use crate::pipeline::Ticket;
use crate::tickets::READY_LABEL;
use crate::why::Reason;

/// GitHub's limit on a pull request body is 65536 characters; leave room.
const MAX_BODY_CHARS: usize = 60_000;

/// The most bytes one argument of a program can have. Linux takes 128 KiB, of which one byte
/// ends the argument, and starts no program with a longer one. That is fewer than
/// [`MAX_BODY_CHARS`] characters of, say, Thai, at 3 bytes each. Elsewhere only all arguments
/// together have a limit, which a body is well below.
const MAX_ARGUMENT_BYTES: usize = if cfg!(target_os = "linux") {
    128 * 1024 - 1
} else {
    usize::MAX
};

/// One ticket to ship, as the core decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShipRequest {
    /// Where the project is hosted.
    pub forge: Forge,
    /// What messages call the ticket: `#12` or `ticket 2`.
    pub ticket: String,
    /// The branch its work is shipped on.
    pub branch: String,
    /// The last line of the commit.
    pub trailer: String,
    pub title: String,
    /// The Why for the message of the ticket's last commit, made harmless already.
    pub why: Option<String>,
    pub body: String,
    /// The branch the pull request goes into: the ticket before's, or the default branch.
    /// The ticket's commits are counted from its copy on `origin`.
    pub base_branch: String,
    pub afterwards: Afterwards,
}

/// What to do once a ticket's pull request is open, so that the next pipeline doesn't work the
/// ticket again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Afterwards {
    /// Nothing: an issue worked unlabelled keeps the labels it has.
    KeepLabels,
    /// Take the `ready-for-agent` label off this issue.
    RemoveLabel(u64),
    /// Mark the ticket in this file as shipped.
    MarkShipped(PathBuf),
}

impl Afterwards {
    fn of(ticket: &Ticket) -> Self {
        match &ticket.local {
            Some(local) => Self::MarkShipped(local.file.clone()),
            None if ticket.unlabelled => Self::KeepLabels,
            None => Self::RemoveLabel(ticket.number),
        }
    }
}

impl ShipRequest {
    /// Ships `ticket` into `base_branch`, with a pull request that says `body` and a last commit
    /// that says `why`.
    pub fn new(
        forge: Forge,
        ticket: &Ticket,
        body: String,
        why: &Reason,
        base_branch: String,
    ) -> Self {
        let name = ticket.name();
        Self {
            forge,
            ticket: name.label(),
            branch: name.branch(),
            trailer: name.trailer(),
            title: ticket.on_forge(forge, ticket.title.trim()),
            why: match why {
                Reason::Given(why) => Some(ticket.on_forge(forge, why)),
                Reason::NotAsked | Reason::Missing => None,
            },
            body,
            base_branch,
            afterwards: Afterwards::of(ticket),
        }
    }
}

/// A ticket's pull request, opened (or found already open).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shipped {
    pub branch: String,
    pub url: String,
    /// Something that went wrong after the pull request was open (the label stayed, or the
    /// file couldn't be marked).
    pub warning: Option<String>,
}

/// Why a ticket has no pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShipError {
    /// Its work changed nothing, so shipping it again can't help.
    NoChanges { ticket: String, forge: Forge },
    /// A git, `gh` or `glab` step failed. That often passes (a rate limit, no network) or can be put
    /// right, and [`ship`] is safe to repeat.
    Failed(String),
}

impl fmt::Display for ShipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoChanges { ticket, forge } => write!(
                f,
                "{ticket} left no changes, so there is no {} to open",
                forge.request()
            ),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl From<String> for ShipError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// The folder is ready for the first ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    /// The default branch's name: the first ticket's pull request goes into it.
    pub default_branch: String,
    /// What was found uncommitted in the folder and stashed, if anything.
    pub stashed: Option<Stashed>,
}

/// Uncommitted work found in the folder before the first ticket, kept in a git stash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stashed {
    /// The stash's commit: `git stash apply <commit>` brings the files back.
    pub commit: String,
    /// The paths `git status` listed.
    pub files: Vec<String>,
    pub dir: PathBuf,
}

impl Stashed {
    /// The command that brings the stashed files back.
    pub fn restore_command(&self) -> String {
        format!(
            "git -C {} stash apply {}",
            self.dir.display(),
            self.short_commit()
        )
    }

    /// The start of the commit's hash, up to a letter at least: `git stash` takes a name of
    /// only digits for a stash's number.
    fn short_commit(&self) -> &str {
        let letter = self.commit.find(|c: char| !c.is_ascii_digit());
        let len = letter.map_or(self.commit.len(), |at| (at + 1).max(12));
        self.commit.get(..len).unwrap_or(&self.commit)
    }
}

/// What the shell hands back for a request, with the request's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShipAnswer {
    /// The folder is ready.
    Prepared(Result<Prepared, String>),
    Shipped(Result<Shipped, ShipError>),
}

/// The programs to run.
#[derive(Clone, Debug)]
pub struct Tools {
    pub git: PathBuf,
    pub gh: PathBuf,
    pub glab: PathBuf,
}

impl Tools {
    /// `git` on the `PATH`, the `gh` tickets are listed with, and `glab`.
    pub fn from_env() -> Self {
        Self {
            git: PathBuf::from("git"),
            gh: crate::tickets::gh_bin(),
            glab: crate::gitlab::glab_bin(),
        }
    }
}

/// Runs `program args` in `dir`, returning trimmed stdout, or an error naming the command
/// with the program's own message.
pub(crate) fn run(program: &Path, dir: &Path, args: &[&str]) -> Result<String, String> {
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

/// Gets the folder ready for the first ticket: stashes anything uncommitted, then moves
/// to an up-to-date `origin/<default branch>`.
pub fn prepare(tools: &Tools, dir: &Path) -> Result<Prepared, String> {
    let stashed = stash_leftovers(tools, dir)?;
    let default_branch = move_to_default(tools, dir).map_err(|e| match &stashed {
        // Don't let the stash go unmentioned when the rest fails.
        Some(s) => format!(
            "{e} (what was uncommitted is stashed: {})",
            s.restore_command()
        ),
        None => e,
    })?;
    Ok(Prepared {
        default_branch,
        stashed,
    })
}

/// Stashes the folder's uncommitted changes and untracked files, if there are any. Ignored
/// files (including the skills Hakoniwa installs for a run) stay where they are.
fn stash_leftovers(tools: &Tools, dir: &Path) -> Result<Option<Stashed>, String> {
    if run(&tools.git, dir, &["status", "--porcelain"])?.is_empty() {
        return Ok(None);
    }
    Ok(Some(Stashed {
        files: uncommitted_files(tools, dir)?,
        commit: stash_all(tools, dir)?,
        dir: dir.to_path_buf(),
    }))
}

/// The changed tracked files, then the untracked ones. Named by git itself rather than cut
/// out of `git status` (whose first line loses its leading space to `run`'s trim).
fn uncommitted_files(tools: &Tools, dir: &Path) -> Result<Vec<String>, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let changed = git(&["diff", "--name-only", "HEAD"])?;
    let untracked = git(&["ls-files", "--others", "--exclude-standard"])?;
    Ok(changed
        .lines()
        .chain(untracked.lines())
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect())
}

/// Stashes everything uncommitted and returns the stash's commit.
fn stash_all(tools: &Tools, dir: &Path) -> Result<String, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    git(&[
        "stash",
        "push",
        "--include-untracked",
        "--quiet",
        "-m",
        "hakoniwa: left in the folder before the first ticket",
    ])
    .map_err(|e| {
        format!(
            "'{}' has uncommitted changes, and stashing them failed ({e}); commit or stash \
             them, then start the pipeline again",
            dir.display()
        )
    })?;
    git(&["rev-parse", "stash@{0}"])
}

/// Moves the folder to an up-to-date `origin/<default branch>`, detached, and returns the
/// default branch's name.
fn move_to_default(tools: &Tools, dir: &Path) -> Result<String, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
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

/// Commits, pushes and opens the pull request for a ticket's work. Safe to repeat after any
/// step failed: what is done already is found and kept.
pub fn ship(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<Shipped, ShipError> {
    commit_ticket(tools, dir, req)?;
    push_branch(tools, dir, req)?;
    let url = open_request(tools, dir, req)?;
    Ok(Shipped {
        branch: req.branch.clone(),
        warning: do_afterwards(tools, dir, req, &url),
        url,
    })
}

/// Does what the request asks for now that its pull request is open at `url`; what went wrong,
/// as a warning.
fn do_afterwards(tools: &Tools, dir: &Path, req: &ShipRequest, url: &str) -> Option<String> {
    match &req.afterwards {
        Afterwards::KeepLabels => None,
        Afterwards::RemoveLabel(issue) => remove_ready_label(tools, dir, req.forge, *issue),
        Afterwards::MarkShipped(file) => mark_shipped(file, req, url),
    }
}

/// Takes the `ready-for-agent` label off issue `n`; what went wrong, as a warning.
fn remove_ready_label(tools: &Tools, dir: &Path, forge: Forge, n: u64) -> Option<String> {
    let issue = n.to_string();
    let removed = match forge {
        Forge::Github => {
            let args = ["issue", "edit", &issue, "--remove-label", READY_LABEL];
            run(&tools.gh, dir, &args)
        }
        Forge::Gitlab => crate::gitlab::remove_label(&tools.glab, dir, &issue, READY_LABEL),
    };
    removed
        .err()
        .map(|e| format!("#{n} kept its {READY_LABEL} label: {e}"))
}

/// Marks the ticket in `file` as shipped; what went wrong, as a warning. The next pipeline would
/// work the ticket again, only for the push to be rejected, so the warning has all you need to
/// put the file right.
fn mark_shipped(file: &Path, req: &ShipRequest, url: &str) -> Option<String> {
    let failed = crate::plans::mark_shipped(file, url, &req.branch).err()?;
    let lines = crate::plans::shipped_lines(url, &req.branch).map(|line| format!("`{line}`"));
    Some(format!(
        "{} is shipped, but its file doesn't say so: {failed}. Set these lines in {} by hand, \
         or it is worked again: {}",
        req.ticket,
        file.display(),
        lines.join(", ")
    ))
}

/// Moves to the ticket's branch and commits what is in the folder, if anything. The ticket's
/// last commit, that one or the agent's own, gets its Why.
fn commit_ticket(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<(), String> {
    // `-C`: the hakoniwa/ branches are Hakoniwa's own, so a rerun takes the name back.
    run(&tools.git, dir, &["switch", "--quiet", "-C", &req.branch])?;
    let committed = commit_leftovers(tools, dir, req)?;
    match &req.why {
        Some(why) if !committed => add_why(tools, dir, why, &req.trailer),
        _ => Ok(()),
    }
}

/// Commits what is uncommitted in the folder. `false` when there was nothing.
fn commit_leftovers(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<bool, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    git(&["add", "--all"])?;
    if git(&["diff", "--cached", "--quiet"]).is_ok() {
        return Ok(false);
    }
    git(&commit_args(req))?;
    Ok(true)
}

/// The `git` command that commits a ticket's work: its title, its Why if there is one, and
/// its trailer.
fn commit_args(req: &ShipRequest) -> Vec<&str> {
    let mut args = vec!["commit", "--quiet", "-m", &req.title];
    if let Some(why) = &req.why {
        // `commit.cleanup = strip` would take the Why's headings for comments.
        args.extend(["--cleanup=whitespace", "-m", why]);
    }
    args.extend(["-m", &req.trailer]);
    args
}

/// Adds `why` to the message of the last commit, which the agent or a pool's integration made.
/// Its files and author stay. Does nothing when the message has it, or when the commit is on
/// `origin` already: then an earlier ship step pushed it, or the ticket left no changes and it
/// is the base branch's.
fn add_why(tools: &Tools, dir: &Path, why: &str, trailer: &str) -> Result<(), String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    if git(&["rev-list", "--count", "HEAD", "--not", "--remotes=origin"])? == "0" {
        return Ok(());
    }
    let last = |format: &str| git(&["log", "-1", "--no-show-signature", format]);
    let (message, trailers) = (last("--format=%B")?, last("--format=%(trailers)")?);
    let Some(message) = crate::why::add_to_message(&message, &trailers, trailer, why) else {
        return Ok(());
    };
    let amend = [
        "commit",
        "--amend",
        "--quiet",
        // The files are as they were committed, so there is nothing for a hook to check.
        "--no-verify",
        // git refuses to amend a commit that changes no file without it.
        "--allow-empty",
        "--cleanup=verbatim",
        "-m",
        &message,
    ];
    // An integration commits without an identity set, so its commit must be amended so too.
    let id = crate::worktrees::identity(tools, dir);
    git(&[&id[..], &amend].concat())
        .map(|_| ())
        .map_err(|e| format!("couldn't add the Why to the last commit's message: {e}"))
}

/// Pushes the ticket's branch, unless it has nothing the base branch lacks.
fn push_branch(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<(), ShipError> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let range = format!("origin/{}..HEAD", req.base_branch);
    if git(&["rev-list", "--count", &range])? == "0" {
        return Err(ShipError::NoChanges {
            ticket: req.ticket.clone(),
            forge: req.forge,
        });
    }
    git(&["push", "--quiet", "--set-upstream", "origin", &req.branch])?;
    // The next ticket's commits must not move a branch that is already shipped.
    git(&["switch", "--quiet", "--detach"])?;
    Ok(())
}

/// As much of the start of `text` as a program takes in one argument.
pub(crate) fn as_argument(text: &str) -> &str {
    cut(text, MAX_ARGUMENT_BYTES)
}

/// The longest start of `text` that has at most `max` bytes and ends between two characters.
fn cut(text: &str, max: usize) -> &str {
    let fits = |end: &usize| text.is_char_boundary(*end);
    let end = (0..=max.min(text.len())).rev().find(fits);
    &text[..end.unwrap_or(0)]
}

/// The link to the branch's request on its forge: the open one, or a new one.
fn open_request(tools: &Tools, dir: &Path, req: &ShipRequest) -> Result<String, String> {
    // GitLab takes more than GitHub does, but one limit for both is simpler.
    let body: String = req.body.chars().take(MAX_BODY_CHARS).collect();
    match req.forge {
        Forge::Github => pull_request(&tools.gh, dir, req, &body),
        Forge::Gitlab => crate::gitlab::merge_request(&tools.glab, dir, req, &body),
    }
}

/// The URL of the branch's open pull request, or of a new one that says `body`.
fn pull_request(gh: &Path, dir: &Path, req: &ShipRequest, body: &str) -> Result<String, String> {
    let gh = |args: &[&str]| run(gh, dir, args);
    let open = gh(&[
        "pr",
        "list",
        "--head",
        &req.branch,
        "--state",
        "open",
        "--json",
        "url",
        "--jq",
        ".[0].url // empty",
    ])?;
    if !open.is_empty() {
        return Ok(open);
    }
    let out = gh(&[
        "pr",
        "create",
        "--base",
        &req.base_branch,
        "--head",
        &req.branch,
        "--title",
        &req.title,
        "--body",
        as_argument(body),
    ])?;
    // `gh pr create` prints the new pull request's URL last.
    Ok(out.lines().last().unwrap_or("").trim().to_string())
}

/// Does the git, `gh` and `glab` work off the UI thread.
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
            let answer = dir
                .map_err(ShipError::from)
                .and_then(|d| ship(&tools, &d, &req));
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
                glab: "/no/glab".into(),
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
        let body = format!("Closes #{ticket}");
        ShipRequest::new(
            Forge::Github,
            &issue(ticket),
            body,
            &Reason::NotAsked,
            base.into(),
        )
    }

    fn issue(number: u64) -> Ticket {
        Ticket {
            number,
            title: format!("Ticket {number}"),
            parents: vec![],
            unlabelled: false,
            open_blockers: Some(Default::default()),
            local: None,
        }
    }

    #[test]
    fn tickets_ship_as_stacked_pull_requests() {
        let (work, tools) = repo("stack", "");
        assert_eq!(prepare(&tools, &work).unwrap().default_branch, "main");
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

    const WHY: &str = "Goal: sessions ended early.\n\n### Decisions\n\n- Use the server's time. \
                       Rejected: a longer timeout.";

    /// Ticket `n`, whose agent gave [`WHY`].
    fn request_with_why(n: u64, base: &str) -> ShipRequest {
        let why = Reason::Given(WHY.into());
        ShipRequest::new(
            Forge::Github,
            &issue(n),
            format!("Closes #{n}"),
            &why,
            base.into(),
        )
    }

    fn message(work: &Path, commit: &str) -> String {
        git(work, &["log", "-1", "--format=%B", commit])
    }

    /// Commits a new file `name` as the ticket's agent, whose name isn't the committer's.
    fn agent_commits(work: &Path, name: &str, message: &str) {
        fs::write(work.join(name), name).unwrap();
        git(work, &["add", name]);
        let author = "--author=Mina <mina@example.com>";
        git(
            work,
            &["commit", "--quiet", "--no-verify", author, "-m", message],
        );
    }

    /// All of a commit that an amended message must leave as it is.
    fn work_of(work: &Path, commit: &str) -> String {
        git(work, &["log", "-1", "--format=%an %ae %ad %T %P", commit])
    }

    #[test]
    fn uncommitted_work_is_committed_with_its_why_above_the_trailer() {
        let (work, tools) = repo("why-uncommitted", "");
        prepare(&tools, &work).unwrap();
        // The agent's own commit comes before: only the last one gets the Why.
        agent_commits(&work, "a.txt", "Half of it");
        fs::write(work.join("b.txt"), "b\n").unwrap();
        // With this setting git would take the Why's heading for a comment.
        git(&work, &["config", "commit.cleanup", "strip"]);
        ship(&tools, &work, &request_with_why(12, "main")).unwrap();
        let whole = format!("Ticket 12\n\n{WHY}\n\nRefs #12");
        assert_eq!(message(&work, "hakoniwa/issue-12"), whole);
        assert_eq!(message(&work, "hakoniwa/issue-12~1"), "Half of it");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn the_agents_last_commit_gains_the_why_above_its_trailers_and_keeps_the_rest() {
        let (work, tools) = repo("why-amended", "");
        prepare(&tools, &work).unwrap();
        // A hook that refuses any commit has no say: the work was committed already.
        let hook = work.join(".git/hooks/pre-commit");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let refuses = crate::tickets::tests::fake_gh(hook.parent().unwrap(), "exit 1");
        fs::rename(refuses, &hook).unwrap();
        let co = "Co-authored-by: Kai <kai@example.com>";
        let signed = "Signed-off-by: Mina <mina@example.com>";
        let cases = [
            ("Fix it".to_string(), "Fix it", String::new()),
            (
                "Fix it\n\n# Not a comment\n\nNote: prose.\n\nMore of it.".into(),
                "Fix it\n\n# Not a comment\n\nNote: prose.\n\nMore of it.",
                String::new(),
            ),
            (format!("Fix it\n\n{co}"), "Fix it", co.to_string()),
            (
                format!("Fix it\n\nBody.\n\n{co}\n{signed}"),
                "Fix it\n\nBody.",
                format!("{co}\n{signed}"),
            ),
            // git takes `Refs #12` for no trailer, but it is the ticket's.
            ("Fix it\n\nRefs #12".into(), "Fix it", "Refs #12".into()),
            (
                format!("Fix it\n\nRefs #12\n{co}"),
                "Fix it",
                format!("Refs #12\n{co}"),
            ),
            (
                format!("Fix it\n\nBody.\n\nRefs #12\n\n{co}"),
                "Fix it\n\nBody.",
                format!("Refs #12\n\n{co}"),
            ),
            // A subject is never a trailer.
            ("Refs #12".into(), "Refs #12", String::new()),
        ];
        for (i, (written, text, end)) in cases.into_iter().enumerate() {
            agent_commits(&work, &format!("{i}-a.txt"), "Before it");
            agent_commits(&work, &format!("{i}-b.txt"), &written);
            let before = work_of(&work, "HEAD");
            let trailers = ["log", "-1", "--format=%(trailers)"];
            let trailers_before = git(&work, &trailers);

            let req = ShipRequest {
                branch: format!("hakoniwa/case-{i}"),
                ..request_with_why(12, "main")
            };
            ship(&tools, &work, &req).unwrap();
            let whole = format!("{text}\n\n{WHY}\n\n{end}");
            assert_eq!(message(&work, &req.branch), whole.trim_end(), "{written:?}");
            // The same parent too: the commits before it are untouched.
            assert_eq!(work_of(&work, &req.branch), before, "{written:?}");
            if !end.is_empty() {
                assert_eq!(git(&work, &trailers), trailers_before, "{written:?}");
            }
        }
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_repeated_ship_step_adds_no_second_why_and_amends_no_pushed_commit() {
        let (work, mut tools) = repo("why-again", "");
        let working_gh = tools.gh.clone();
        let origin = git(&work, &["remote", "get-url", "origin"]);
        prepare(&tools, &work).unwrap();
        // The first ticket's work is left uncommitted; the second, stacked on it, commits its own.
        let tickets = [
            (12, "main", format!("Ticket 12\n\n{WHY}\n\nRefs #12")),
            (13, "hakoniwa/issue-12", format!("Mina's\n\n{WHY}")),
        ];
        for (n, base, whole) in tickets {
            if n == 12 {
                fs::write(work.join("a.txt"), "a\n").unwrap();
            } else {
                agent_commits(&work, "b.txt", "Mina's");
            }
            let req = request_with_why(n, base);
            // The push fails, then `gh` does once it is pushed.
            git(&work, &["remote", "set-url", "origin", "/nowhere"]);
            ship(&tools, &work, &req).unwrap_err();
            assert_eq!(message(&work, "HEAD"), whole);
            let made = git(&work, &["rev-parse", "HEAD"]);
            git(&work, &["remote", "set-url", "origin", &origin]);
            tools.gh = PathBuf::from("/no/such/gh");
            ship(&tools, &work, &req).unwrap_err();
            tools.gh = working_gh.clone();

            // By now the Why may read differently, as when a folder's name was changed.
            let req = ShipRequest {
                why: Some("Another.".into()),
                ..req
            };
            let shipped = ship(&tools, &work, &req).unwrap();
            assert_eq!(shipped.url, "https://github.com/o/r/pull/7");
            let pushed = git(&work, &["ls-remote", "origin", &req.branch]);
            assert!(pushed.starts_with(&made), "{made}: {pushed}");
            assert_eq!(git(&work, &["rev-parse", "HEAD"]), made);
        }
        let commits = git(&work, &["log", "--format=%s", "origin/main..HEAD"]);
        assert_eq!(commits, "Mina's\nTicket 12");

        // Its pull request is open: that one is found.
        tools.gh = crate::tickets::tests::fake_gh(
            work.parent().unwrap(),
            "[ \"$1 $2\" = 'pr create' ] && exit 1; echo 'https://github.com/o/r/pull/8'",
        );
        let again = request_with_why(13, "hakoniwa/issue-12");
        let shipped = ship(&tools, &work, &again).unwrap();
        assert_eq!(shipped.url, "https://github.com/o/r/pull/8");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_ticket_without_changes_puts_its_why_in_no_commit_of_its_base() {
        let (work, tools) = repo("why-no-changes", "");
        prepare(&tools, &work).unwrap();
        let refused = |n: u64, base: &str| {
            let before = git(&work, &["rev-parse", "HEAD"]);
            let err = ship(&tools, &work, &request_with_why(n, base)).unwrap_err();
            let ticket = format!("#{n}");
            assert_eq!(
                err,
                ShipError::NoChanges {
                    ticket,
                    forge: Forge::Github
                }
            );
            assert_eq!(git(&work, &["rev-parse", "HEAD"]), before);
        };
        refused(12, "main");
        // Nor is the commit of the ticket before, which is on a branch of its own.
        agent_commits(&work, "a.txt", "Mina's");
        ship(&tools, &work, &request(13, "main")).unwrap();
        refused(14, "hakoniwa/issue-13");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn without_a_why_the_agents_last_commit_stays_the_same_commit() {
        let (work, tools) = repo("why-none", "");
        prepare(&tools, &work).unwrap();
        for (n, why) in [(12, Reason::NotAsked), (13, Reason::Missing)] {
            agent_commits(&work, &format!("{n}.txt"), "Mina's");
            let made = git(&work, &["rev-parse", "HEAD"]);
            let req =
                ShipRequest::new(Forge::Github, &issue(n), String::new(), &why, "main".into());
            ship(&tools, &work, &req).unwrap();
            assert_eq!(git(&work, &["rev-parse", &req.branch]), made);
        }
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_last_commit_that_changes_no_file_gains_the_why_too() {
        let (work, tools) = repo("why-empty", "");
        prepare(&tools, &work).unwrap();
        agent_commits(&work, "a.txt", "Mina's");
        let empty = ["commit", "--quiet", "--allow-empty", "-m", "Run CI again"];
        git(&work, &empty);
        ship(&tools, &work, &request_with_why(12, "main")).unwrap();
        let whole = format!("Run CI again\n\n{WHY}");
        assert_eq!(message(&work, "hakoniwa/issue-12"), whole);
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_long_pull_request_body_is_cut_and_still_closes_its_issue() {
        use crate::pipeline::{Speaker, TicketRun, pr_body};
        let (work, tools) = repo("long-body", "");
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let mut run = TicketRun::new(issue(12));
        let who = |name: &str| Speaker {
            id: None,
            name: name.into(),
        };
        let nit = "Name it.\nVerdict: pass with nits";
        run.review.reply_in(who("Ren"), nit.into());
        run.review
            .nits_in(who("Mina"), "é".repeat(2 * MAX_BODY_CHARS));
        let req = ShipRequest {
            body: pr_body(Forge::Github, &run, "goal", &Reason::NotAsked, None),
            ..request(12, "main")
        };
        ship(&tools, &work, &req).unwrap();
        let log = gh_calls(&work).join("\n");
        let (_, sent) = log.split_once("--body ").unwrap();
        let (body, _) = sent.split_once("\nissue edit").unwrap();
        assert_eq!(body.chars().count(), MAX_BODY_CHARS);
        assert!(body.starts_with("Closes #12.\n"));
        assert!(body.contains("Review by Ren:\nName it."));
        assert!(body.contains("Answer by Mina:\né"));
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_long_body_in_any_script_opens_a_request_on_both_forges() {
        let (work, mut tools) = repo("long-scripts", "");
        let root = work.parent().unwrap();
        tools.glab = crate::gitlab::tests::fake_glab(root, "");
        // By bytes a character: one, three and four. The last has lines that GitLab's escaping
        // makes longer.
        for (n, line) in ["a", "ก", "🏯", "/กกกกก\n"].into_iter().enumerate() {
            let sent_on = |forge| {
                let req = ShipRequest {
                    forge,
                    branch: format!("hakoniwa/plan-auth-{n}"),
                    body: line.repeat(MAX_BODY_CHARS),
                    ..request(12, "main")
                };
                open_request(&tools, &work, &req).unwrap();
            };
            let whole: String = line
                .repeat(MAX_BODY_CHARS)
                .chars()
                .take(MAX_BODY_CHARS)
                .collect();

            sent_on(Forge::Github);
            let log = fs::read_to_string(root.join("gh-calls.log")).unwrap();
            let (_, sent) = log.rsplit_once("--body ").unwrap();
            let sent = sent.strip_suffix('\n').unwrap();
            assert_eq!(sent, cut(&whole, MAX_ARGUMENT_BYTES), "{line:?}");

            sent_on(Forge::Gitlab);
            let sent = fs::read_to_string(root.join(format!("open-{n}"))).unwrap();
            let escaped = whole.replace('/', "\\/");
            assert_eq!(sent, cut(&escaped, MAX_ARGUMENT_BYTES), "{line:?}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_cut_text_is_the_longest_start_that_fits_and_one_that_fits_is_whole() {
        for text in ["", "abc", "aéกb🏯c", "🏯🏯", "กกก"] {
            for max in (0..=text.len() + 2).chain([usize::MAX]) {
                let start = cut(text, max);
                assert!(text.starts_with(start) && start.len() <= max);
                let next = text[start.len()..].chars().next();
                assert!(
                    next.is_none_or(|c| start.len() + c.len_utf8() > max),
                    "{text:?} {max}"
                );
            }
        }
    }

    #[test]
    fn a_ticket_worked_unlabelled_ships_without_touching_its_labels() {
        let (work, tools) = repo("unlabelled", "");
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let ticket = Ticket {
            unlabelled: true,
            ..issue(12)
        };
        let req = ShipRequest::new(
            Forge::Github,
            &ticket,
            "Closes #12".into(),
            &Reason::NotAsked,
            "main".into(),
        );
        let shipped = ship(&tools, &work, &req).unwrap();
        assert_eq!(shipped.warning, None);
        assert_eq!(
            gh_calls(&work),
            [
                "pr list --head hakoniwa/issue-12 --state open --json url --jq .[0].url // empty",
                "pr create --base main --head hakoniwa/issue-12 --title Ticket 12 --body Closes #12",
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
    fn a_ship_step_that_failed_at_any_point_can_be_repeated() {
        let (work, mut tools) = repo("again", "");
        let working_gh = tools.gh.clone();
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        let origin = git(&work, &["remote", "get-url", "origin"]);

        // The push fails, then `gh`, then everything works.
        git(&work, &["remote", "set-url", "origin", "/nowhere"]);
        let err = ship(&tools, &work, &request(12, "main")).unwrap_err();
        assert!(matches!(&err, ShipError::Failed(e) if e.starts_with("git push failed")));
        git(&work, &["remote", "set-url", "origin", &origin]);
        tools.gh = PathBuf::from("/no/such/gh");
        let err = ship(&tools, &work, &request(12, "main")).unwrap_err();
        assert!(matches!(&err, ShipError::Failed(e) if e.contains("/no/such/gh")));
        tools.gh = working_gh;
        let shipped = ship(&tools, &work, &request(12, "main")).unwrap();
        assert_eq!(shipped.url, "https://github.com/o/r/pull/7");

        let commits = git(&work, &["log", "--format=%s", "origin/main..HEAD"]);
        assert_eq!(commits, "Ticket 12", "committed once");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn the_restore_command_never_names_the_stash_by_digits_alone() {
        let command = |commit: &str| {
            let stashed = Stashed {
                commit: commit.to_string(),
                files: vec![],
                dir: PathBuf::from("/w"),
            };
            stashed.restore_command()
        };
        let cases = [
            ("0123456789ab0123", "0123456789ab"),
            ("a123456789012345", "a12345678901"),
            ("01234567890123c4", "01234567890123c"),
        ];
        for (commit, shown) in cases {
            assert_eq!(command(commit), format!("git -C /w stash apply {shown}"));
        }
    }

    #[test]
    fn a_dirty_folder_is_stashed_and_kept_out_of_the_first_ticket() {
        let (work, tools) = repo("stash", "");
        // What an earlier stage left in the shared folder: a new file and an edit.
        fs::write(work.join("spec-draft.md"), "draft\n").unwrap();
        fs::write(work.join("README"), "edited\n").unwrap();
        // An ignored file (as Hakoniwa's installed skills are) stays put.
        fs::write(work.join(".git/info/exclude"), "/skill-copy\n").unwrap();
        fs::write(work.join("skill-copy"), "skill\n").unwrap();

        let prepared = prepare(&tools, &work).unwrap();
        assert_eq!(prepared.default_branch, "main");
        let stashed = prepared.stashed.expect("leftovers stashed");
        let mut files = stashed.files.clone();
        files.sort();
        assert_eq!(files, ["README", "spec-draft.md"]);
        assert_eq!(
            git(&work, &["status", "--porcelain"]),
            "",
            "the folder is clean"
        );
        assert!(
            work.join("skill-copy").exists(),
            "ignored files are left alone"
        );

        // The first ticket's commit holds only its own work.
        fs::write(work.join("login.rs"), "fn login() {}\n").unwrap();
        ship(&tools, &work, &request(12, "main")).unwrap();
        let shipped = git(&work, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(shipped, "login.rs");

        // And the restore command brings the leftovers back.
        let restore = stashed.restore_command();
        let commit = restore.rsplit(' ').next().unwrap();
        git(&work, &["stash", "apply", "--quiet", commit]);
        assert_eq!(
            fs::read_to_string(work.join("spec-draft.md")).unwrap(),
            "draft\n"
        );
        assert_eq!(fs::read_to_string(work.join("README")).unwrap(), "edited\n");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_clean_folder_stashes_nothing_and_a_ticket_without_changes_is_refused() {
        let (work, tools) = repo("refuse", "");
        assert_eq!(prepare(&tools, &work).unwrap().stashed, None);
        let err = ship(&tools, &work, &request(12, "main")).unwrap_err();
        let ticket = "#12".to_string();
        assert_eq!(
            err,
            ShipError::NoChanges {
                ticket,
                forge: Forge::Github
            }
        );
        assert!(err.to_string().contains("#12 left no changes"), "{err}");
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

    #[test]
    fn a_gitlab_issue_loses_its_label_only_if_it_had_one_and_a_failure_is_a_warning() {
        let refuse = "[ \"$2\" = update ] && { echo '403 Forbidden' >&2; exit 1; }";
        let kept = "#12 kept its ready-for-agent label: glab issue update failed: 403 Forbidden";
        let update = "issue update 12 --unlabel ready-for-agent";
        for (first, unlabelled, updates, warning) in [
            ("", false, &[update][..], None),
            ("", true, &[], None),
            // What the fake runs first ends before it logs the call.
            (refuse, false, &[], Some(kept)),
        ] {
            let (work, mut tools) = repo("gitlab-label", "");
            let root = work.parent().unwrap();
            tools.glab = crate::gitlab::tests::fake_glab(root, first);
            prepare(&tools, &work).unwrap();
            fs::write(work.join("a.txt"), "a\n").unwrap();
            let ticket = Ticket {
                unlabelled,
                ..issue(12)
            };
            let body = "Closes #12.".to_string();
            let why = Reason::NotAsked;
            let req = ShipRequest::new(Forge::Gitlab, &ticket, body, &why, "main".into());
            let shipped = ship(&tools, &work, &req).unwrap();
            let url = "https://gitlab.example.org/o/r/-/merge_requests/12";
            assert_eq!(shipped.url, url);
            assert_eq!(shipped.warning.as_deref(), warning);
            let description = fs::read_to_string(root.join("open-12")).unwrap();
            assert_eq!(description, "Closes #12.");
            let calls = fs::read_to_string(root.join("glab-calls.log")).unwrap();
            let updated: Vec<&str> = calls.lines().filter(|c| c.starts_with("issue")).collect();
            assert_eq!(updated, updates);
            assert_eq!(gh_calls(&work), [] as [&str; 0]);
            let _ = fs::remove_dir_all(root);
        }
    }

    const TICKET: &str = "# 02: Fix #5\n\nCloses #5.\n\n**Status:** ready-for-agent\n";

    /// Ticket 2 of `auth`, in a file in the repository at `work` that git leaves alone.
    fn local(work: &Path) -> (PathBuf, Ticket) {
        let plans = work.join(".scratch");
        let file = plans.join("auth/issues/02-fix.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, TICKET).unwrap();
        crate::plans::get_ready(work, &plans).unwrap();
        let ticket = Ticket {
            number: 2,
            title: "Fix #5".into(),
            local: Some(crate::pipeline::LocalTicket {
                feature: "auth".into(),
                file: file.clone(),
                text: TICKET.into(),
                waits_for: String::new(),
            }),
            ..issue(2)
        };
        (file, ticket)
    }

    fn local_request(ticket: &Ticket) -> ShipRequest {
        let body = crate::pipeline::pr_body(
            Forge::Github,
            &crate::pipeline::TicketRun::new(ticket.clone()),
            "auth",
            &Reason::NotAsked,
            None,
        );
        ShipRequest::new(
            Forge::Github,
            ticket,
            body,
            &Reason::NotAsked,
            "main".into(),
        )
    }

    #[test]
    fn a_local_ticket_ships_on_its_own_branch_and_its_file_says_so_once() {
        let (work, mut tools) = repo("local", "");
        let (file, ticket) = local(&work);
        // Uncommitted work is stashed before the first ticket, but no ticket file with it.
        fs::write(work.join("draft.txt"), "draft\n").unwrap();
        let stashed = prepare(&tools, &work).unwrap().stashed.unwrap();
        assert_eq!(stashed.files, ["draft.txt"]);
        let kept = ["stash", "show", "--include-untracked", "--name-only"];
        assert_eq!(git(&work, &kept), "draft.txt");
        assert_eq!(fs::read_to_string(&file).unwrap(), TICKET);

        fs::write(work.join("a.txt"), "a\n").unwrap();
        let request = local_request(&ticket);
        let shipped = ship(&tools, &work, &request).unwrap();
        assert_eq!(shipped.branch, "hakoniwa/plan-auth-2");
        assert_eq!(shipped.warning, None);
        let message = git(&work, &["log", "-1", "--format=%B", &shipped.branch]);
        assert_eq!(message, "Fix #\u{200b}5\n\nPlan: auth ticket 2");
        let files = ["show", "--name-only", "--format=", &shipped.branch];
        assert_eq!(git(&work, &files), "a.txt");
        let log = gh_calls(&work).join("\n");
        assert!(log.contains("--title Fix #\u{200b}5 --body Plan: `auth` (ticket 2)."));
        assert!(!log.contains("#5"), "{log}");
        assert!(!log.contains("issue edit"), "{log}");
        let marked = TICKET.replace(
            "ready-for-agent\n",
            "shipped\nPR: https://github.com/o/r/pull/7\nBranch: hakoniwa/plan-auth-2\n",
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), marked);

        // Repeated after a restart, it finds the pull request that is open.
        tools.gh = crate::tickets::tests::fake_gh(
            work.parent().unwrap(),
            "[ \"$1 $2\" = 'pr list' ] && echo 'https://github.com/o/r/pull/7' || exit 1",
        );
        assert_eq!(ship(&tools, &work, &request).unwrap(), shipped);
        assert_eq!(fs::read_to_string(&file).unwrap(), marked);
        let left = fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "no temporary file stays");
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_ticket_file_is_replaced_whole_and_keeps_its_permissions_and_links() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let dir = temp_dir("replace");
        let (file, link) = (dir.join("kept.md"), dir.join("02-fix.md"));
        fs::write(&file, TICKET).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&file, &link).unwrap();
        // Whoever has the old file open goes on reading all of it.
        let mut open = fs::File::open(&file).unwrap();
        let before = fs::metadata(&file).unwrap().ino();
        crate::plans::mark_shipped(&link, "https://x/7", "b").unwrap();
        let mut old = String::new();
        std::io::Read::read_to_string(&mut open, &mut old).unwrap();
        assert_eq!(old, TICKET);
        let after = fs::metadata(&file).unwrap();
        assert_ne!(after.ino(), before);
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert!(link.is_symlink());
        assert!(fs::read_to_string(&link).unwrap().contains("shipped"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_that_cant_be_marked_is_a_warning_that_says_how_to_put_it_right() {
        let (work, tools) = repo("unmarked", "");
        let (file, ticket) = local(&work);
        prepare(&tools, &work).unwrap();
        fs::write(work.join("a.txt"), "a\n").unwrap();
        fs::remove_file(&file).unwrap();
        let shipped = ship(&tools, &work, &local_request(&ticket)).unwrap();
        assert_eq!(shipped.url, "https://github.com/o/r/pull/7");
        let warning = shipped.warning.unwrap();
        let file = file.display();
        assert!(
            warning.starts_with(&format!(
                "ticket 2 is shipped, but its file doesn't say so: couldn't read {file}: "
            )),
            "{warning}"
        );
        assert!(
            warning.ends_with(&format!(
                "Set these lines in {file} by hand, or it is worked again: `Status: shipped`, \
                 `PR: https://github.com/o/r/pull/7`, `Branch: hakoniwa/plan-auth-2`"
            )),
            "{warning}"
        );
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn a_folder_in_the_middle_of_a_merge_is_left_alone() {
        let dir = temp_dir("mid-merge");
        let commit = |text: &str| {
            fs::write(dir.join("a.txt"), text).unwrap();
            git(&dir, &["add", "--all"]);
            git(&dir, &["commit", "--quiet", "-m", text]);
        };
        git(&dir, &["init", "--quiet", "-b", "main"]);
        git(&dir, &["config", "user.name", "t"]);
        git(&dir, &["config", "user.email", "t@example.com"]);
        commit("base");
        git(&dir, &["switch", "--quiet", "-c", "other"]);
        commit("theirs");
        git(&dir, &["switch", "--quiet", "main"]);
        commit("ours");
        assert!(run(Path::new("git"), &dir, &["merge", "other"]).is_err());

        let tools = Tools {
            git: PathBuf::from("git"),
            gh: PathBuf::from("gh"),
            glab: PathBuf::from("glab"),
        };
        let err = prepare(&tools, &dir).unwrap_err();
        assert!(err.contains("stashing them failed"), "{err}");
        assert!(
            fs::read_to_string(dir.join("a.txt"))
                .unwrap()
                .contains("<<<<<<<")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
