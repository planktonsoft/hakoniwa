//! Ticket worktrees: with `[worktrees]`, each `per_ticket` ticket is worked in a git
//! worktree of its own, `<dir>/issue-<n>` on branch `hakoniwa/issue-<n>`.
//!
//! The app core never touches git. It asks with
//! [`crate::app::RunAction::PrepareWorktree`] and [`crate::app::RunAction::RemoveWorktree`];
//! the shell hands the request to [`Worktrees`], which works one request at a time off the
//! UI thread, and hands each answer back with [`crate::app::App::apply_worktree_answer`].
//!
//! Getting a worktree ready ([`ensure`]) is safe to repeat after a restart:
//!
//! | Recorded `setup_completed` | Worktree on disk | What happens |
//! |---|---|---|
//! | `true` | there | Used as it is. |
//! | `true` | missing | Made again on the ticket's branch (its commits survive), set up again. |
//! | `false` | there | Removed and made again, then set up: no agent has worked in it yet. |
//! | `false` | missing | Made, then set up. |
//!
//! A new worktree starts on the ticket's branch when that exists (an earlier run's, maybe
//! with an open pull request: it is never reset), or else as a new branch from its base.
//! It is locked while the chain uses it, so `git worktree prune` and friends leave it be.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use crate::ship::{branch_name, run, Tools};

/// Lines of a failed setup's output kept for the log.
const SETUP_TAIL: usize = 5;

/// Where a new ticket branch starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Base {
    /// An up-to-date `origin/<default branch>`. With `or_head`, a repository whose origin's
    /// default branch isn't known starts from the project's `HEAD` instead.
    Default { or_head: bool },
    /// This local branch: on a `ship` stage, the ticket before's, so the work stacks.
    Branch(String),
}

/// A ticket's worktree to get ready, as the core decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRequest {
    /// The main checkout, where `git worktree` runs and `copy` files come from.
    pub project: PathBuf,
    pub ticket: u64,
    pub path: PathBuf,
    pub base: Base,
    /// Files copied from the project into a new worktree, relative to both.
    pub copy: Vec<String>,
    /// Run as `sh -c` in a new worktree.
    pub setup: Option<String>,
    /// Whether its setup finished before (see the module's table).
    pub setup_completed: bool,
}

/// The worktree is ready for the ticket's runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ready {
    pub path: PathBuf,
    /// With [`Base::Default`]: the default branch's name, when origin has one.
    pub default_branch: Option<String>,
    /// What was done, for the log (`made on a new branch from origin/main`, …).
    pub notes: Vec<String>,
}

/// What the shell hands back for a request, with the request's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeAnswer {
    Ready(Result<Ready, String>),
    /// The worktree that was removed, or why it was kept.
    Removed(Result<PathBuf, String>),
}

/// Gets a ticket's worktree ready: made (or repaired) by the module's table, files
/// copied, setup run, and locked.
pub fn ensure(tools: &Tools, req: &WorktreeRequest) -> Result<Ready, String> {
    let project = &req.project;
    let git = |args: &[&str]| run(&tools.git, project, args);
    let path = req.path.to_string_lossy().into_owned();
    let branch = branch_name(req.ticket);
    let mut notes = Vec::new();
    git(&["worktree", "prune"])?;

    let is_worktree = req.path.join(".git").exists();
    let default = match &req.base {
        Base::Default { or_head } => match git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
            Ok(head) => Some(head.strip_prefix("origin/").unwrap_or(&head).to_string()),
            Err(_) if *or_head => None,
            Err(e) => {
                return Err(format!(
                    "couldn't tell origin's default branch ({e}); run git remote set-head origin --auto"
                ))
            }
        },
        Base::Branch(_) => None,
    };
    if is_worktree && req.setup_completed {
        return Ok(Ready {
            path: req.path.clone(),
            default_branch: default,
            notes,
        });
    }
    if is_worktree {
        // Setup was cut short: start again rather than trust a half-made folder.
        let _ = git(&["worktree", "unlock", &path]);
        git(&["worktree", "remove", "--force", &path])?;
        git(&["worktree", "prune"])?;
        notes.push("its setup hadn't finished, so it was made again".to_string());
    } else if req.path.exists() {
        let empty = fs::read_dir(&req.path).is_ok_and(|mut d| d.next().is_none());
        if !empty {
            return Err(format!(
                "{path} is in the way: it is there but isn't a git worktree"
            ));
        }
        fs::remove_dir(&req.path).map_err(|e| format!("{path}: {e}"))?;
    }
    if !is_worktree {
        // A deleted worktree that was locked stays registered until it is unlocked.
        if git(&["worktree", "unlock", &path]).is_ok() {
            git(&["worktree", "prune"])?;
        }
        if req.setup_completed {
            notes.push(
                "its folder was gone, so it was made again on its branch; what wasn't committed is lost"
                    .to_string(),
            );
        }
    }

    if let Some(parent) = req.path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        // Keep the worktrees out of the main checkout's `git status`.
        if let Some(pattern) = exclude_pattern(project, parent) {
            crate::dispatch::exclude_from_git(project, &[pattern]).map_err(|e| e.to_string())?;
        }
    }
    let reason = format!("hakoniwa #{}", req.ticket);
    let lock = ["worktree", "add", "--quiet", "--lock", "--reason", &reason];
    let branch_exists = git(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{branch}"),
    ])
    .is_ok();
    if branch_exists {
        git(&[&lock[..], &[&path, &branch]].concat())?;
        notes.push(format!("made on its branch {branch}"));
    } else {
        let start = match (&req.base, &default) {
            (Base::Branch(b), _) => b.clone(),
            (Base::Default { .. }, Some(d)) => {
                git(&["fetch", "--quiet", "origin", d])?;
                format!("origin/{d}")
            }
            (Base::Default { .. }, None) => "HEAD".to_string(),
        };
        git(&[&lock[..], &["-b", &branch, &path, &start]].concat())?;
        notes.push(format!("made on a new branch {branch} from {start}"));
    }

    for f in &req.copy {
        let from = project.join(f);
        if !from.is_file() {
            notes.push(format!("{f} isn't in the project, so it wasn't copied"));
            continue;
        }
        // A file git doesn't ignore would be committed with the ticket's work, and would
        // keep its worktree from being removed: a `.env` must never end up in a commit.
        if run(&tools.git, &req.path, &["check-ignore", "-q", "--", f]).is_err() {
            notes.push(format!(
                "{f} wasn't copied: git doesn't ignore it, so it would be committed; \
                 add it to .gitignore"
            ));
            continue;
        }
        let to = req.path.join(f);
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        fs::copy(&from, &to).map_err(|e| format!("couldn't copy {f}: {e}"))?;
        notes.push(format!("copied {f}"));
    }

    if let Some(setup) = &req.setup {
        // No stdin: the terminal is Hakoniwa's, and a setup that asks can't be answered.
        let out = Command::new("sh")
            .args(["-c", setup])
            .current_dir(&req.path)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("couldn't start setup '{setup}': {e}"))?;
        if !out.status.success() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = lines[lines.len().saturating_sub(SETUP_TAIL)..].join(" / ");
            return Err(format!("setup '{setup}' failed ({}): {tail}", out.status));
        }
        notes.push(format!("set up with '{setup}'"));
    }
    Ok(Ready {
        path: req.path.clone(),
        default_branch: default,
        notes,
    })
}

/// Unlocks and removes a worktree that is done with. Git refuses one with changes or
/// untracked files; it is then kept, locked again, for you to look at.
pub fn remove(tools: &Tools, project: &Path, path: &Path) -> Result<PathBuf, String> {
    let git = |args: &[&str]| run(&tools.git, project, args);
    let p = path.to_string_lossy();
    let _ = git(&["worktree", "unlock", &p]);
    if let Err(e) = git(&["worktree", "remove", &p]) {
        let _ = git(&["worktree", "lock", "--reason", "hakoniwa: kept", &p]);
        return Err(format!("kept {p}: {e}"));
    }
    Ok(path.to_path_buf())
}

enum Job {
    Ensure(String, WorktreeRequest),
    Remove(String, PathBuf, PathBuf),
}

/// The `.git/info/exclude` line that hides `dir` (inside `project`) from the main
/// checkout's `git status`: `/.worktrees/`. `None` when `dir` is the project itself or
/// outside it (`../wt`), where there is nothing to hide.
fn exclude_pattern(project: &Path, dir: &Path) -> Option<String> {
    use std::path::Component;
    let rel = dir.strip_prefix(project).ok()?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| format!("/{}/", parts.join("/")))
}

/// Does the worktree work off the UI thread, one request at a time, so two setups never
/// run at once.
pub struct Worktrees {
    jobs: mpsc::Sender<Job>,
    rx: mpsc::Receiver<(String, WorktreeAnswer)>,
    /// Tags of queued jobs not to do after all: their chain stopped.
    cancelled: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl Worktrees {
    pub fn new(tools: Tools) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (tx, rx) = mpsc::channel();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::<
            String,
        >::new()));
        let skip = std::sync::Arc::clone(&cancelled);
        std::thread::spawn(move || {
            for job in inbox {
                let tag = match &job {
                    Job::Ensure(tag, _) | Job::Remove(tag, ..) => tag.clone(),
                };
                if skip.lock().unwrap_or_else(|e| e.into_inner()).remove(&tag) {
                    continue; // no worktree made or set up for a chain that stopped
                }
                let (tag, answer) = match job {
                    Job::Ensure(tag, req) => (tag, WorktreeAnswer::Ready(ensure(&tools, &req))),
                    Job::Remove(tag, project, path) => (
                        tag,
                        WorktreeAnswer::Removed(remove(&tools, &project, &path)),
                    ),
                };
                if tx.send((tag, answer)).is_err() {
                    break;
                }
            }
        });
        Self {
            jobs,
            rx,
            cancelled,
        }
    }

    /// Drops the job tagged `tag` if it hasn't started. One already going finishes.
    pub fn cancel(&self, tag: String) {
        self.cancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tag);
    }

    /// Gets `req`'s worktree ready; the answer comes back from [`Worktrees::poll`] with `tag`.
    pub fn ensure(&self, tag: String, req: WorktreeRequest) {
        let _ = self.jobs.send(Job::Ensure(tag, req));
    }

    /// Removes the worktree at `path`; the answer comes back with `tag`.
    pub fn remove(&self, tag: String, project: PathBuf, path: PathBuf) {
        let _ = self.jobs.send(Job::Remove(tag, project, path));
    }

    /// The answers that came back since the last call.
    pub fn poll(&self) -> Vec<(String, WorktreeAnswer)> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hakoniwa-wt-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        run(Path::new("git"), dir, args).unwrap()
    }

    fn commit(dir: &Path, file: &str, msg: &str) {
        fs::write(dir.join(file), msg).unwrap();
        git(dir, &["add", file]);
        git(
            dir,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                msg,
            ],
        );
    }

    /// A clone of a bare `origin` whose default branch is `main`, with one commit.
    fn project(name: &str) -> (PathBuf, PathBuf) {
        let dir = temp_dir(name);
        git(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&dir, &["clone", "-q", "origin.git", "project"]);
        let project = dir.join("project");
        commit(&project, "README", "first");
        git(&project, &["push", "-q", "origin", "main"]);
        git(&project, &["remote", "set-head", "origin", "--auto"]);
        (dir, project)
    }

    fn tools() -> Tools {
        Tools {
            git: PathBuf::from("git"),
            gh: PathBuf::from("gh"),
        }
    }

    fn request(project: &Path, ticket: u64) -> WorktreeRequest {
        WorktreeRequest {
            project: project.to_path_buf(),
            ticket,
            path: project.join(format!(".worktrees/issue-{ticket}")),
            base: Base::Default { or_head: false },
            copy: Vec::new(),
            setup: Some("echo ran >> setup-ran".into()),
            setup_completed: false,
        }
    }

    #[test]
    fn a_new_worktree_starts_from_origins_default_branch_locked_copied_and_set_up() {
        let (dir, project) = project("new");
        commit(&project, ".gitignore", ".env\n");
        git(&project, &["push", "-q", "origin", "main"]);
        fs::write(project.join(".env"), "SECRET=1").unwrap();
        fs::write(project.join("local.toml"), "token = 1").unwrap();
        // origin moved on since the clone: the worktree starts from where it is now.
        git(&dir, &["clone", "-q", "origin.git", "other"]);
        commit(&dir.join("other"), "NEWS", "second");
        git(&dir.join("other"), &["push", "-q", "origin", "main"]);

        let req = WorktreeRequest {
            copy: vec![".env".into(), "missing.toml".into(), "local.toml".into()],
            ..request(&project, 7)
        };
        let ready = ensure(&tools(), &req).unwrap();
        let wt = &ready.path;
        assert_eq!(wt, &project.join(".worktrees/issue-7"));
        assert_eq!(ready.default_branch.as_deref(), Some("main"));
        assert_eq!(git(wt, &["branch", "--show-current"]), "hakoniwa/issue-7");
        assert_eq!(
            git(wt, &["rev-parse", "HEAD"]),
            git(&project, &["rev-parse", "origin/main"])
        );
        assert!(wt.join("NEWS").exists());
        assert_eq!(fs::read_to_string(wt.join(".env")).unwrap(), "SECRET=1");
        assert_eq!(fs::read_to_string(wt.join("setup-ran")).unwrap(), "ran\n");
        assert!(
            git(&project, &["worktree", "list", "--porcelain"]).contains("locked hakoniwa #7"),
            "locked while the chain uses it"
        );
        assert_eq!(
            git(
                &project,
                &["status", "--porcelain", "--untracked-files=all"]
            ),
            "?? local.toml",
            "the worktrees don't make the main checkout look dirty"
        );
        // A file git doesn't ignore isn't copied: it would be committed.
        assert!(!wt.join("local.toml").exists());
        assert!(
            ready.notes.iter().any(|n| n
                == "local.toml wasn't copied: git doesn't ignore it, so it would be committed; add it to .gitignore"),
            "{:?}",
            ready.notes
        );
        assert_eq!(
            git(wt, &["status", "--porcelain", "--untracked-files=all"]),
            "?? setup-ran",
            "the copied .env stays out of the ticket's commits"
        );
        assert!(
            ready
                .notes
                .iter()
                .any(|n| n.contains("missing.toml isn't in the project")),
            "{:?}",
            ready.notes
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_exclude_line_names_the_folder_inside_the_project_or_nothing() {
        let p = Path::new("/work");
        let line = |d: &str| exclude_pattern(p, &p.join(d));
        assert_eq!(line(".worktrees").as_deref(), Some("/.worktrees/"));
        assert_eq!(line("./.worktrees").as_deref(), Some("/.worktrees/"));
        assert_eq!(line("a/./b/").as_deref(), Some("/a/b/"));
        assert_eq!(line("a/../b").as_deref(), Some("/b/"));
        assert_eq!(line("../wt"), None, "outside the project");
        assert_eq!(line("."), None);
        assert_eq!(exclude_pattern(p, Path::new("/elsewhere/wt")), None);
    }

    #[test]
    fn a_job_cancelled_before_it_starts_is_never_done() {
        let (dir, project) = project("cancel");
        let w = Worktrees::new(tools());
        let mut first = request(&project, 1);
        first.setup = Some("sleep 0.3".into());
        w.ensure("one".into(), first);
        w.ensure("two".into(), request(&project, 2));
        w.cancel("two".into());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut tags = Vec::new();
        while std::time::Instant::now() < deadline && tags.is_empty() {
            tags.extend(w.poll().into_iter().map(|(t, _)| t));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        tags.extend(w.poll().into_iter().map(|(t, _)| t));
        assert_eq!(tags, ["one"]);
        assert!(!project.join(".worktrees/issue-2").exists(), "never made");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_reuses_repairs_or_remakes_the_worktree_by_its_recorded_setup() {
        let (dir, project) = project("restart");
        let req = request(&project, 3);
        let wt = ensure(&tools(), &req).unwrap().path;
        let ran = |n: usize| {
            assert_eq!(
                fs::read_to_string(wt.join("setup-ran")).map_or(0, |s| s.lines().count()),
                n
            )
        };
        ran(1);

        // Set up and there: used as it is, setup not run again.
        let done = WorktreeRequest {
            setup_completed: true,
            ..req.clone()
        };
        fs::write(wt.join("partial-edit"), "agent work").unwrap();
        ensure(&tools(), &done).unwrap();
        assert!(wt.join("partial-edit").exists());
        ran(1);

        // Setup cut short: made again from scratch, so nothing half-made is kept.
        ensure(&tools(), &req).unwrap();
        assert!(!wt.join("partial-edit").exists());
        ran(1);

        // Set up, but the folder was deleted: made again on its branch, commits kept.
        commit(&wt, "work.txt", "ticket work");
        fs::remove_dir_all(&wt).unwrap();
        let again = ensure(&tools(), &done).unwrap();
        assert_eq!(
            fs::read_to_string(wt.join("work.txt")).unwrap(),
            "ticket work"
        );
        ran(1);
        assert!(
            again
                .notes
                .iter()
                .any(|n| n.contains("what wasn't committed is lost")),
            "{:?}",
            again.notes
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_existing_ticket_branch_is_used_never_reset() {
        let (dir, project) = project("branch");
        git(&project, &["switch", "-q", "-c", "hakoniwa/issue-8"]);
        commit(&project, "earlier.txt", "an earlier run's work");
        git(&project, &["switch", "-q", "main"]);
        let wt = ensure(&tools(), &request(&project, 8)).unwrap().path;
        assert!(wt.join("earlier.txt").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stacked_ticket_starts_from_the_ticket_befores_branch() {
        let (dir, project) = project("stack");
        let first = ensure(&tools(), &request(&project, 1)).unwrap().path;
        commit(&first, "one.txt", "ticket 1");
        // Shipping detaches the worktree, freeing the branch.
        git(&first, &["switch", "-q", "--detach"]);
        let req = WorktreeRequest {
            base: Base::Branch("hakoniwa/issue-1".into()),
            ..request(&project, 2)
        };
        let second = ensure(&tools(), &req).unwrap();
        assert!(second.path.join("one.txt").exists());
        assert_eq!(second.default_branch, None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failures_say_why() {
        let (dir, project) = project("fail");
        let req = WorktreeRequest {
            setup: Some("echo installing; echo 'no such package' >&2; exit 4".into()),
            ..request(&project, 5)
        };
        let err = ensure(&tools(), &req).unwrap_err();
        assert!(err.starts_with("setup '"), "{err}");
        assert!(err.contains("installing / no such package"), "{err}");
        // A setup that asks a question gets no answer instead of the terminal.
        let req = WorktreeRequest {
            setup: Some("read answer || { echo 'no input'; exit 1; }".into()),
            ..request(&project, 9)
        };
        assert!(ensure(&tools(), &req).unwrap_err().contains("no input"));

        fs::create_dir_all(project.join(".worktrees/issue-6")).unwrap();
        fs::write(project.join(".worktrees/issue-6/mine.txt"), "").unwrap();
        let err = ensure(&tools(), &request(&project, 6)).unwrap_err();
        assert!(err.contains("is in the way"), "{err}");

        // No origin: only a stage that doesn't ship may start from HEAD.
        let local = temp_dir("local");
        git(&local, &["init", "-q", "-b", "main"]);
        commit(&local, "README", "first");
        let err = ensure(&tools(), &request(&local, 1)).unwrap_err();
        assert!(err.contains("default branch"), "{err}");
        let req = WorktreeRequest {
            base: Base::Default { or_head: true },
            ..request(&local, 1)
        };
        let ready = ensure(&tools(), &req).unwrap();
        assert_eq!(ready.default_branch, None);
        assert!(ready.path.join("README").exists());
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn a_clean_worktree_is_removed_and_one_with_changes_is_kept() {
        let (dir, project) = project("remove");
        let clean = ensure(&tools(), &request(&project, 1)).unwrap().path;
        fs::remove_file(clean.join("setup-ran")).unwrap();
        assert_eq!(remove(&tools(), &project, &clean).unwrap(), clean);
        assert!(!clean.exists());
        assert!(
            git(&project, &["branch", "--list", "hakoniwa/issue-1"]).contains("issue-1"),
            "the branch stays"
        );

        let dirty = ensure(&tools(), &request(&project, 2)).unwrap().path;
        let err = remove(&tools(), &project, &dirty).unwrap_err();
        assert!(err.starts_with("kept "), "{err}");
        assert!(dirty.join("setup-ran").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
