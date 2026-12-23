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

use crate::config::WorktreesConfig;

use crate::ship::{Tools, branch_name, run};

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
    /// Run as `sh -c` before a half-made worktree is removed to be made again.
    pub teardown: Option<String>,
    /// The ticket's env ([`ticket_env`]): given to setup and teardown, and written to
    /// `.hakoniwa/ticket.env` in the worktree.
    pub env: Vec<(String, String)>,
    /// A new slot's ports, `(first, count)`, to check nobody else listens on them.
    pub probe: Option<(u16, u16)>,
    /// The branch, when not the ticket's own `hakoniwa/issue-<n>`: the integration's.
    pub branch: Option<String>,
}

/// The branch the integration worktree merges the tickets on.
pub const INTEGRATION_BRANCH: &str = "hakoniwa/integration";

/// Where each ticket's env is written in its worktree, for a shell that doesn't get it.
pub const TICKET_ENV_FILE: &str = ".hakoniwa/ticket.env";

/// The first port of slot `slot`'s block, if the whole block is within port 65535.
pub fn slot_ports(cfg: &WorktreesConfig, slot: u32) -> Option<u16> {
    let first = u32::from(cfg.port_base) + slot.checked_mul(u32::from(cfg.port_block))?;
    (first + u32::from(cfg.port_block) <= 65_536).then_some(first as u16)
}

/// `name`, lower-cased, with anything but letters, digits and `keep` turned into `sep`.
fn sanitize(name: &str, keep: &[char], sep: char) -> String {
    let out: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || keep.contains(&c) {
                c
            } else {
                sep
            }
        })
        .collect();
    // Compose wants a letter or digit first.
    out.trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string()
}

/// The env every run for ticket `ticket` gets, in slot `slot`: Hakoniwa's own variables,
/// then `[worktrees.env]` with its placeholders filled in (it may override them). `None`
/// when the slot's ports would go past 65535.
pub fn ticket_env(
    cfg: &WorktreesConfig,
    project: &Path,
    ticket: u64,
    slot: u32,
    path: &Path,
) -> Option<Vec<(String, String)>> {
    let id = ticket.to_string();
    let unit = format!("issue-{ticket}");
    unit_env(cfg, project, (&id, &unit, &branch_name(ticket)), slot, path)
}

/// The env of the integration worktree: as a ticket's, with `HAKONIWA_TICKET=integration`
/// and names of its own.
pub fn integration_env(
    cfg: &WorktreesConfig,
    project: &Path,
    slot: u32,
    path: &Path,
) -> Option<Vec<(String, String)>> {
    let who = ("integration", "integration", INTEGRATION_BRANCH);
    unit_env(cfg, project, who, slot, path)
}

/// The env for `(id, unit, branch)`: `id` is `HAKONIWA_TICKET` and `{ticket}`, `unit` goes
/// into the compose project and database names.
fn unit_env(
    cfg: &WorktreesConfig,
    project: &Path,
    (id, unit, branch): (&str, &str, &str),
    slot: u32,
    path: &Path,
) -> Option<Vec<(String, String)>> {
    let port_base = slot_ports(cfg, slot)?;
    let name = project.file_name().map_or_else(
        || "project".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let compose = sanitize(&format!("{name}-{unit}"), &['-', '_'], '-');
    let db = sanitize(&format!("{name}_{unit}"), &['_'], '_');
    let mut env = vec![
        ("HAKONIWA_TICKET".to_string(), id.to_string()),
        ("HAKONIWA_BRANCH".into(), branch.to_string()),
        (
            "HAKONIWA_WORKTREE".into(),
            path.to_string_lossy().into_owned(),
        ),
        ("HAKONIWA_SLOT".into(), slot.to_string()),
        ("HAKONIWA_PORT_BASE".into(), port_base.to_string()),
        ("HAKONIWA_PORT_COUNT".into(), cfg.port_block.to_string()),
        ("COMPOSE_PROJECT_NAME".into(), compose.clone()),
        ("HAKONIWA_DB_NAME".into(), db.clone()),
    ];
    let lookup = |name: &str| match name {
        "ticket" => Some(id.to_string()),
        "slot" => Some(slot.to_string()),
        "port_base" => Some(port_base.to_string()),
        "db_name" => Some(db.clone()),
        "compose_project" => Some(compose.clone()),
        _ => None,
    };
    for (key, value) in &cfg.env {
        env.retain(|(k, _)| k != key);
        // The config was checked when it was loaded; a value that still won't fill in
        // goes as written.
        let filled = crate::config::fill_placeholders(value, lookup).unwrap_or(value.clone());
        env.push((key.clone(), filled));
    }
    Some(env)
}

/// The first port from `first` on (`count` of them) that something already listens on,
/// on IPv4 or IPv6 loopback (a dev server on macOS often takes `::1` only).
pub fn busy_port(first: u16, count: u16) -> Option<u16> {
    use std::net::{Ipv6Addr, TcpListener};
    let last = first.saturating_add(count.checked_sub(1)?);
    (first..=last).find(|&p| {
        TcpListener::bind(("127.0.0.1", p)).is_err()
            // A machine without IPv6 can't bind ::1 at all; only a taken port counts.
            || TcpListener::bind((Ipv6Addr::LOCALHOST, p))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// `env` as a file a shell can `source`: `KEY='value'` lines.
fn env_file(env: &[(String, String)]) -> String {
    let mut out = String::from(
        "# Written by Hakoniwa: this ticket's env. Source it with: . ./.hakoniwa/ticket.env\n",
    );
    for (k, v) in env {
        out.push_str(&format!("export {k}='{}'\n", v.replace('\'', "'\\''")));
    }
    out
}

/// What a job's commands (setup, teardown) wait on: a place under `[studio]
/// max_parallel_runs`, taken only while a command runs, and whether the job was cancelled
/// while it waited.
#[derive(Clone, Copy, Default)]
pub struct Gate<'a> {
    cap: Option<&'a std::sync::Arc<crate::dispatch::RunCap>>,
    cancelled: Option<(
        &'a std::sync::Mutex<std::collections::HashSet<String>>,
        &'a str,
    )>,
}

impl Gate<'_> {
    /// Waits for a place. Fails when the job was cancelled meanwhile: its chain stopped.
    fn enter(&self) -> Result<Option<crate::dispatch::CapGuard>, String> {
        let place = self.cap.map(|c| c.take());
        if let Some((set, tag)) = self.cancelled
            && set.lock().unwrap_or_else(|e| e.into_inner()).contains(tag)
        {
            return Err("cancelled: its chain stopped".into());
        }
        Ok(place)
    }
}

/// Runs `cmd` with `sh -c` in `dir` with `env` and no stdin (the terminal is Hakoniwa's,
/// and a command that asks can't be answered), once `gate` lets it. On failure, says so
/// with the last lines of its output.
fn shell(
    what: &str,
    cmd: &str,
    dir: &Path,
    env: &[(String, String)],
    gate: &Gate,
) -> Result<(), String> {
    let _place = gate.enter()?;
    let out = Command::new("sh")
        .args(["-c", cmd])
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("couldn't start {what} '{cmd}': {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(SETUP_TAIL)..].join(" / ");
    Err(format!("{what} '{cmd}' failed ({}): {tail}", out.status))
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

/// Why a worktree isn't ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Something outside Hakoniwa listens on this port of the new slot's block: try the
    /// next slot. The worktree is made but not set up, so it is made again then.
    PortBusy(u16),
    Error(String),
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Error(e)
    }
}

/// What the shell hands back for a request, with the request's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeAnswer {
    Ready(Result<Ready, Failure>),
    /// How integrating a stage's tickets went.
    Integrated(Result<Integrated, Failure>),
    /// The worktree that was removed, or why it was kept.
    Removed(Result<PathBuf, String>),
    /// What `/pipeline clean` removed and kept.
    Cleaned(Result<Cleaned, String>),
}

/// Gets a ticket's worktree ready: made (or repaired) by the module's table, files
/// copied, setup run, and locked.
#[cfg(test)]
pub fn ensure(tools: &Tools, req: &WorktreeRequest) -> Result<Ready, Failure> {
    ensure_gated(tools, req, &Gate::default())
}

/// [`ensure`], with its setup and teardown waiting on `gate`.
fn ensure_gated(tools: &Tools, req: &WorktreeRequest, gate: &Gate) -> Result<Ready, Failure> {
    let project = &req.project;
    let git = |args: &[&str]| run(&tools.git, project, args);
    let path = req.path.to_string_lossy().into_owned();
    let branch = req
        .branch
        .clone()
        .unwrap_or_else(|| branch_name(req.ticket));
    let mut notes = Vec::new();
    git(&["worktree", "prune"])?;

    let is_worktree = req.path.join(".git").exists();
    let default = match &req.base {
        Base::Default { or_head } => {
            match git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
                Ok(head) => Some(head.strip_prefix("origin/").unwrap_or(&head).to_string()),
                Err(_) if *or_head => None,
                Err(e) => {
                    return Err(Failure::Error(format!(
                        "couldn't tell origin's default branch ({e}); run git remote set-head origin --auto"
                    )));
                }
            }
        }
        Base::Branch(_) => None,
    };
    // Keep the worktrees out of the main checkout's `git status`, and each worktree's
    // ticket.env (which can hold secrets from [worktrees.env]) out of its own, before
    // anything is written.
    let mut patterns = vec![format!("/{TICKET_ENV_FILE}")];
    if let Some(parent) = req.path.parent() {
        patterns.extend(exclude_pattern(project, parent));
    }
    crate::dispatch::exclude_from_git(project, &patterns).map_err(|e| e.to_string())?;
    if is_worktree && req.setup_completed {
        write_env(&req.path, &req.env)?;
        mark_set_up(tools, &req.path)?;
        return Ok(Ready {
            path: req.path.clone(),
            default_branch: default,
            notes,
        });
    }
    if is_worktree {
        // Either its setup was cut short, or an earlier chain left it (a failed ticket, one
        // that conflicted): start again rather than trust it, after stopping whatever it
        // started. Once it was set up it may hold work, which goes on its branch first. The
        // integration worktree is made from the tickets' branches each time, so has none.
        let left = req.branch.is_none() && set_up_marker(tools, &req.path)?.exists();
        if left {
            keep_work(tools, &req.path, req.ticket)?;
        }
        if let Some(teardown) = &req.teardown {
            // With the env it was set up with: a new chain may have given it another slot.
            let run = with_own_env(&req.path, teardown);
            if let Err(e) = shell("teardown", &run, &req.path, &req.env, gate) {
                notes.push(e.replace(&run, teardown));
            }
        }
        let _ = git(&["worktree", "unlock", &path]);
        git(&["worktree", "remove", "--force", &path])?;
        git(&["worktree", "prune"])?;
        notes.push(if left {
            format!("left by an earlier run, so it was made again; its work is on {branch}")
        } else {
            "its setup hadn't finished, so it was made again".to_string()
        });
    } else if req.path.exists() {
        let empty = fs::read_dir(&req.path).is_ok_and(|mut d| d.next().is_none());
        if !empty {
            return Err(Failure::Error(format!(
                "{path} is in the way: it is there but isn't a git worktree"
            )));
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

    // A new slot's ports are checked before git is touched, so a busy one costs nothing.
    if let Some((first, count)) = req.probe
        && let Some(port) = busy_port(first, count)
    {
        return Err(Failure::PortBusy(port));
    }
    if let Some(parent) = req.path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let reason = match &req.branch {
        Some(b) => format!("hakoniwa {b}"),
        None => format!("hakoniwa #{}", req.ticket),
    };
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

    write_env(&req.path, &req.env)?;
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
        shell("setup", setup, &req.path, &req.env, gate)?;
        notes.push(format!("set up with '{setup}'"));
    }
    mark_set_up(tools, &req.path)?;
    Ok(Ready {
        path: req.path.clone(),
        default_branch: default,
        notes,
    })
}

/// The file that says a worktree's setup finished, so agents (or you) may have worked in it.
/// It is in the worktree's own git folder: out of its files, and gone when it is removed.
fn set_up_marker(tools: &Tools, path: &Path) -> Result<PathBuf, String> {
    let git_dir = run(&tools.git, path, &["rev-parse", "--absolute-git-dir"])?;
    Ok(PathBuf::from(git_dir).join("hakoniwa-set-up"))
}

fn mark_set_up(tools: &Tools, path: &Path) -> Result<(), String> {
    let marker = set_up_marker(tools, path)?;
    fs::write(&marker, "").map_err(|e| format!("{}: {e}", marker.display()))
}

/// `teardown`, with the env the worktree at `path` was set up with (its `ticket.env`).
fn with_own_env(path: &Path, teardown: &str) -> String {
    if path.join(TICKET_ENV_FILE).is_file() {
        // Grouped, so an `||` or a comment in the teardown stays its own.
        format!(". ./{TICKET_ENV_FILE} && {{\n{teardown}\n}}")
    } else {
        teardown.to_string()
    }
}

/// The merge, rebase, cherry-pick or revert under way in the worktree at `path`, if any.
fn unfinished(tools: &Tools, path: &Path) -> Result<Option<&'static str>, String> {
    let git_dir = PathBuf::from(run(&tools.git, path, &["rev-parse", "--absolute-git-dir"])?);
    Ok([
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        // Between two commits of a longer cherry-pick or revert.
        ("sequencer", "cherry-pick or revert"),
    ]
    .into_iter()
    .find(|(file, _)| git_dir.join(file).exists())
    .map(|(_, what)| what))
}

/// Puts what a worktree about to be made again holds on ticket `n`'s branch. An error means
/// it couldn't without losing or garbling something: the worktree must then stay.
fn keep_work(tools: &Tools, path: &Path, n: u64) -> Result<(), String> {
    let git = |args: &[&str]| run(&tools.git, path, args);
    let branch = branch_name(n);
    // The log shows the first line, up to 72 characters.
    let kept = |why: &str| format!("it holds unsaved work {why}; commit or discard it");
    // Committing now would drop the rest of a rebase, or finish a merge behind your back.
    if let Some(what) = unfinished(tools, path)? {
        return Err(format!(
            "it holds an unfinished {what}; finish or abort it there"
        ));
    }
    if !git(&["diff", "--name-only", "--diff-filter=U"])?.is_empty() {
        return Err(kept("and unresolved conflicts"));
    }
    // Moving the branch to where the worktree is must not drop commits the branch has.
    let local = format!("refs/heads/{branch}");
    if git(&["rev-parse", "--verify", "--quiet", &local]).is_ok()
        && git(&["merge-base", "--is-ancestor", &local, "HEAD"]).is_err()
    {
        return Err(kept("off its branch"));
    }
    commit_leftovers(tools, path, n)
        .map(|_| ())
        .map_err(|e| format!("{}\n{e}", kept("git couldn't commit")))
}

/// Writes the ticket's env to [`TICKET_ENV_FILE`] in its worktree.
fn write_env(path: &Path, env: &[(String, String)]) -> Result<(), String> {
    if env.is_empty() {
        return Ok(());
    }
    let file = path.join(TICKET_ENV_FILE);
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::write(&file, env_file(env)).map_err(|e| format!("{}: {e}", file.display()))
}

/// What to remove: a worktree that is done with, and how to stop what its setup started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removal {
    pub project: PathBuf,
    pub path: PathBuf,
    pub teardown: Option<String>,
    pub env: Vec<(String, String)>,
    /// Removed even with changes in it, or after a failed teardown (`/pipeline clean --force`).
    pub force: bool,
}

/// Runs the teardown, then unlocks and removes a worktree that is done with. A failed
/// teardown keeps it, so what it left running can be stopped by hand. Git refuses one
/// with changes or untracked files; it is then kept too, locked again, for you to look at.
#[cfg(test)]
pub fn remove(tools: &Tools, r: &Removal) -> Result<PathBuf, String> {
    remove_gated(tools, r, &Gate::default()).map(|(path, _)| path)
}

/// [`remove`], with the teardown waiting on `gate`. The worktree removed and, when forced past
/// a failed teardown, how that failed.
fn remove_gated(
    tools: &Tools,
    r: &Removal,
    gate: &Gate,
) -> Result<(PathBuf, Option<String>), String> {
    let (project, path) = (&r.project, &r.path);
    let git = |args: &[&str]| run(&tools.git, project, args);
    let p = path.to_string_lossy();
    let mut failed = None;
    if let Some(teardown) = &r.teardown {
        match shell("teardown", teardown, path, &r.env, gate) {
            Err(e) if !r.force || e.starts_with("cancelled") => {
                return Err(format!("kept {p}: {e}"));
            }
            Err(e) => failed = Some(e),
            Ok(()) => {}
        }
    }
    let _ = git(&["worktree", "unlock", &p]);
    let remove: &[&str] = if r.force {
        &["worktree", "remove", "--force"]
    } else {
        &["worktree", "remove"]
    };
    if let Err(e) = git(&[remove, &[&p]].concat()) {
        let _ = git(&["worktree", "lock", "--reason", "hakoniwa: kept", &p]);
        return Err(format!("kept {p}: {e}"));
    }
    Ok((path.to_path_buf(), failed))
}

/// `/pipeline clean`: every Hakoniwa worktree under `dir` to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanRequest {
    pub project: PathBuf,
    /// `[worktrees] dir`, relative to the project.
    pub dir: PathBuf,
    pub teardown: Option<String>,
    pub force: bool,
}

/// What `/pipeline clean` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub removed: Vec<PathBuf>,
    /// Each kept, and why.
    pub kept: Vec<String>,
    /// Removed by force although the teardown failed: what it started may still run.
    pub warnings: Vec<String>,
}

/// Removes every Hakoniwa worktree (`issue-<n>`, `integration`) under the request's `dir`,
/// each after its teardown, which gets the worktree's own env from its `ticket.env`. One
/// with changes, or whose teardown failed, is kept unless `force`. Branches stay.
#[cfg(test)]
pub fn clean_now(tools: &Tools, req: &CleanRequest) -> Result<Cleaned, String> {
    clean(tools, req, &Gate::default())
}

fn clean(tools: &Tools, req: &CleanRequest, gate: &Gate) -> Result<Cleaned, String> {
    let project = &req.project;
    run(&tools.git, project, &["worktree", "prune"])?;
    let list = run(&tools.git, project, &["worktree", "list", "--porcelain"])?;
    // Git lists resolved paths; the project may have been opened through a symlink.
    let dir = project.join(&req.dir);
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    let mut out = Cleaned::default();
    for line in list.lines() {
        let Some(path) = line.strip_prefix("worktree ") else {
            continue;
        };
        let path = PathBuf::from(path);
        let ours = path.parent().is_some_and(|p| p == resolved)
            && path.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n == "integration"
                    || n.strip_prefix("issue-")
                        .is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
            });
        if !ours {
            continue;
        }
        // Named as the project was opened, like every other path Hakoniwa shows.
        let path = path.file_name().map_or(path.clone(), |n| dir.join(n));
        // The worktree's own env, as its runs had it.
        let teardown = req.teardown.as_ref().map(|t| with_own_env(&path, t));
        // Failures name the teardown as it was written, not with the env in front.
        let plain = |e: String| match (&teardown, &req.teardown) {
            (Some(run), Some(own)) => e.replace(run.as_str(), own),
            _ => e,
        };
        let removal = Removal {
            project: project.clone(),
            path: path.clone(),
            teardown: teardown.clone(),
            env: Vec::new(),
            force: req.force,
        };
        match remove_gated(tools, &removal, gate) {
            Ok((p, failed)) => {
                if let Some(e) = failed {
                    let name = p.file_name().unwrap_or_default().to_string_lossy();
                    out.warnings
                        .push(format!("removed {name}, but {}", plain(e)));
                }
                out.removed.push(p);
            }
            Err(e) => out.kept.push(plain(e)),
        }
    }
    Ok(out)
}

/// The stage's tickets to integrate, in the order they are merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrateRequest {
    /// The integration worktree, on [`INTEGRATION_BRANCH`].
    pub worktree: WorktreeRequest,
    /// Each ticket's number and worktree: what it left uncommitted is committed first.
    pub tickets: Vec<(u64, PathBuf)>,
    /// `[worktrees] test`: the full suite, run once every ticket merged.
    pub test: Option<String>,
}

/// How the integration went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Integrated {
    pub ready: Ready,
    /// The tickets merged, in order.
    pub merged: Vec<u64>,
    /// The ticket whose merge conflicted, and the paths: nothing after it was merged.
    pub conflict: Option<crate::pipeline::Conflict>,
    /// The suite's outcome, when it ran (every ticket merged and `test` is set).
    pub test: Option<Result<(), String>>,
    /// Where the integration branch ended.
    pub sha: String,
}

/// `-c` options naming Hakoniwa as the committer, when git has no identity in `dir` (a
/// fresh machine or CI): a merge commit can't be made without one.
fn identity(tools: &Tools, dir: &Path) -> Vec<&'static str> {
    let set =
        |key: &str| run(&tools.git, dir, &["config", key]).is_ok_and(|v| !v.trim().is_empty());
    if set("user.name") && set("user.email") {
        return Vec::new();
    }
    vec![
        "-c",
        "user.name=Hakoniwa",
        "-c",
        "user.email=hakoniwa@localhost",
    ]
}

/// Commits what ticket `n` left uncommitted in its worktree, on its branch. `true` when
/// there was some. If its agent left the worktree on another branch or a detached HEAD,
/// the ticket's branch is moved there first, as shipping does: that is where its work is.
fn commit_leftovers(tools: &Tools, dir: &Path, n: u64) -> Result<bool, String> {
    if !dir.join(".git").exists() {
        return Ok(false); // its folder is gone; its branch has what was committed
    }
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let branch = branch_name(n);
    if git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .as_deref()
        != Some(&branch)
    {
        git(&["switch", "--quiet", "-C", &branch])?;
    }
    git(&["add", "--all"])?;
    if git(&["diff", "--cached", "--quiet"]).is_ok() {
        return Ok(false);
    }
    let refs = format!("Refs #{n}");
    let msg = format!("Work on #{n} left uncommitted");
    let args = [
        &identity(tools, dir)[..],
        &["commit", "--quiet", "-m", &msg, "-m", &refs],
    ]
    .concat();
    git(&args)?;
    Ok(true)
}

/// Integrates a stage's tickets: commits what each left uncommitted, gets the integration
/// worktree ready and resets it to its base, merges the ticket branches in order (stopping
/// at the first conflict, which is aborted), then runs the suite. Safe to repeat: each time
/// starts again from the base.
#[cfg(test)]
pub fn integrate(tools: &Tools, req: &IntegrateRequest) -> Result<Integrated, Failure> {
    integrate_gated(tools, req, &Gate::default())
}

/// [`integrate`], with setup and the suite waiting on `gate`.
fn integrate_gated(
    tools: &Tools,
    req: &IntegrateRequest,
    gate: &Gate,
) -> Result<Integrated, Failure> {
    let mut notes = Vec::new();
    for (n, dir) in &req.tickets {
        if commit_leftovers(tools, dir, *n)? {
            notes.push(format!("committed what #{n} left uncommitted"));
        }
    }
    // Setup runs once the tickets are merged, so it sees what they changed (dependencies,
    // migrations) and `git clean` doesn't undo it.
    let made = WorktreeRequest {
        setup: None,
        ..req.worktree.clone()
    };
    let mut ready = ensure_gated(tools, &made, gate)?;
    notes.append(&mut ready.notes);
    let dir = ready.path.clone();
    let git = |args: &[&str]| run(&tools.git, &dir, args);
    let start = match (&req.worktree.base, &ready.default_branch) {
        (Base::Branch(b), _) => b.clone(),
        (Base::Default { .. }, Some(d)) => {
            git(&["fetch", "--quiet", "origin", d])?;
            format!("origin/{d}")
        }
        (Base::Default { .. }, None) => {
            run(&tools.git, &req.worktree.project, &["rev-parse", "HEAD"])?
        }
    };
    // Each integration starts again from the base. Ignored files (installed dependencies,
    // ticket.env, copied files) stay.
    let _ = git(&["merge", "--abort"]);
    git(&["reset", "--quiet", "--hard", &start])?;
    git(&["clean", "--quiet", "-fd"])?;
    let id = identity(tools, &dir);
    let mut merged = Vec::new();
    let mut conflict = None;
    for (n, _) in &req.tickets {
        let branch = branch_name(*n);
        let msg = format!("Merge #{n} ({branch})");
        let merge = [
            "merge",
            "--quiet",
            "--no-ff",
            "--no-edit",
            "-m",
            &msg,
            &branch,
        ];
        if let Err(e) = git(&[&id[..], &merge[..]].concat()) {
            let paths: Vec<String> = git(&["diff", "--name-only", "--diff-filter=U"])
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            let _ = git(&["merge", "--abort"]);
            if paths.is_empty() {
                return Err(Failure::Error(format!("couldn't merge #{n}: {e}")));
            }
            conflict = Some(crate::pipeline::Conflict { ticket: *n, paths });
            break;
        }
        merged.push(*n);
    }
    if let (None, Some(setup)) = (&conflict, &req.worktree.setup) {
        shell("setup", setup, &dir, &req.worktree.env, gate)?;
        notes.push(format!("set up with '{setup}'"));
    }
    let test = match (&conflict, req.test.as_deref().map(str::trim)) {
        (None, Some(cmd)) if !cmd.is_empty() => {
            Some(shell("test", cmd, &dir, &req.worktree.env, gate))
        }
        _ => None,
    };
    let sha = git(&["rev-parse", "HEAD"])?;
    ready.notes = notes;
    Ok(Integrated {
        ready,
        merged,
        conflict,
        test,
        sha,
    })
}

enum Job {
    Ensure(String, WorktreeRequest),
    Remove(String, Removal),
    Integrate(String, IntegrateRequest),
    Clean(String, CleanRequest),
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
    /// With `cap`, a job that runs a setup or teardown command waits for a place under
    /// `[studio] max_parallel_runs`, like an agent run.
    pub fn with_cap(tools: Tools, cap: Option<std::sync::Arc<crate::dispatch::RunCap>>) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (tx, rx) = mpsc::channel();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::<
            String,
        >::new()));
        let skip = std::sync::Arc::clone(&cancelled);
        std::thread::spawn(move || {
            for job in inbox {
                let tag = match &job {
                    Job::Ensure(tag, _)
                    | Job::Remove(tag, ..)
                    | Job::Integrate(tag, _)
                    | Job::Clean(tag, _) => tag.clone(),
                };
                if skip.lock().unwrap_or_else(|e| e.into_inner()).remove(&tag) {
                    continue; // no worktree made or set up for a chain that stopped
                }
                // A command waits for its place only while it runs, and doesn't run if the
                // job was cancelled while it waited.
                let gate = Gate {
                    cap: cap.as_ref(),
                    cancelled: Some((&*skip, &tag)),
                };
                let answer = match &job {
                    Job::Ensure(_, req) => WorktreeAnswer::Ready(ensure_gated(&tools, req, &gate)),
                    Job::Remove(_, r) => WorktreeAnswer::Removed(
                        remove_gated(&tools, r, &gate).map(|(path, _)| path),
                    ),
                    Job::Integrate(_, r) => {
                        WorktreeAnswer::Integrated(integrate_gated(&tools, r, &gate))
                    }
                    Job::Clean(_, r) => WorktreeAnswer::Cleaned(clean(&tools, r, &gate)),
                };
                // Cancelled while it went: its answer is for a chain that stopped.
                skip.lock().unwrap_or_else(|e| e.into_inner()).remove(&tag);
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
    pub fn remove(&self, tag: String, removal: Removal) {
        let _ = self.jobs.send(Job::Remove(tag, removal));
    }

    /// `/pipeline clean`; the answer comes back the same way.
    pub fn clean(&self, tag: String, request: CleanRequest) {
        let _ = self.jobs.send(Job::Clean(tag, request));
    }

    /// Integrates a stage's tickets ([`integrate`]); the answer comes back the same way.
    pub fn integrate(&self, tag: String, request: IntegrateRequest) {
        let _ = self.jobs.send(Job::Integrate(tag, request));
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
            teardown: None,
            env: Vec::new(),
            probe: None,
            branch: None,
        }
    }

    /// Why `ensure` failed, when it failed with an error (not a busy port).
    fn failed(r: Result<Ready, Failure>) -> String {
        match r {
            Err(Failure::Error(e)) => e,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn removal(project: &Path, path: &Path) -> Removal {
        Removal {
            project: project.to_path_buf(),
            path: path.to_path_buf(),
            teardown: None,
            env: Vec::new(),
            force: false,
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
        let w = Worktrees::with_cap(tools(), None);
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
        fs::remove_file(set_up_marker(&tools(), &wt).unwrap()).unwrap();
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
        let err = failed(ensure(&tools(), &req));
        assert!(err.starts_with("setup '"), "{err}");
        assert!(err.contains("installing / no such package"), "{err}");
        // A setup that asks a question gets no answer instead of the terminal.
        let req = WorktreeRequest {
            setup: Some("read answer || { echo 'no input'; exit 1; }".into()),
            ..request(&project, 9)
        };
        assert!(failed(ensure(&tools(), &req)).contains("no input"));

        fs::create_dir_all(project.join(".worktrees/issue-6")).unwrap();
        fs::write(project.join(".worktrees/issue-6/mine.txt"), "").unwrap();
        let err = failed(ensure(&tools(), &request(&project, 6)));
        assert!(err.contains("is in the way"), "{err}");

        // No origin: only a stage that doesn't ship may start from HEAD.
        let local = temp_dir("local");
        git(&local, &["init", "-q", "-b", "main"]);
        commit(&local, "README", "first");
        let err = failed(ensure(&tools(), &request(&local, 1)));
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
    fn ticket_env_fills_in_the_table_and_the_projects_own_variables() {
        let cfg = WorktreesConfig {
            env: vec![
                (
                    "DATABASE_URL".into(),
                    "postgres://localhost/{db_name}".into(),
                ),
                ("APP_PORT".into(), "{port_base}".into()),
                ("COMPOSE_PROJECT_NAME".into(), "web-{ticket}-{slot}".into()),
            ],
            ..WorktreesConfig::default()
        };
        let path = Path::new("/home/me/My App/.worktrees/issue-12");
        let env = ticket_env(&cfg, Path::new("/home/me/My App"), 12, 2, path).unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or_else(|| panic!("no {k} in {env:?}"))
        };
        assert_eq!(get("HAKONIWA_TICKET"), "12");
        assert_eq!(get("HAKONIWA_BRANCH"), "hakoniwa/issue-12");
        assert_eq!(
            get("HAKONIWA_WORKTREE"),
            "/home/me/My App/.worktrees/issue-12"
        );
        assert_eq!(get("HAKONIWA_SLOT"), "2");
        assert_eq!(get("HAKONIWA_PORT_BASE"), "20020");
        assert_eq!(get("HAKONIWA_PORT_COUNT"), "10");
        assert_eq!(get("HAKONIWA_DB_NAME"), "my_app_issue_12");
        assert_eq!(get("DATABASE_URL"), "postgres://localhost/my_app_issue_12");
        assert_eq!(get("APP_PORT"), "20020");
        assert_eq!(
            get("COMPOSE_PROJECT_NAME"),
            "web-12-2",
            "the project's own wins"
        );
        assert_eq!(
            env.iter()
                .filter(|(k, _)| k == "COMPOSE_PROJECT_NAME")
                .count(),
            1
        );
        assert!(
            !env.iter().any(|(k, _)| k == "PORT"),
            "PORT is the project's to set"
        );

        let plain = ticket_env(
            &WorktreesConfig::default(),
            Path::new("/x/.Web_App"),
            3,
            0,
            path,
        );
        let plain = plain.unwrap();
        assert!(plain.contains(&("COMPOSE_PROJECT_NAME".into(), "web_app-issue-3".into())));
        assert!(plain.contains(&("HAKONIWA_DB_NAME".into(), "web_app_issue_3".into())));

        // A slot past port 65535 has no block.
        let high = WorktreesConfig {
            port_base: 65_000,
            ..WorktreesConfig::default()
        };
        assert_eq!(slot_ports(&high, 52), Some(65_520), "ports 65520-65529");
        assert_eq!(slot_ports(&high, 53), None, "would need 65530-65539");
        assert!(ticket_env(&high, Path::new("/p"), 1, 53, path).is_none());
    }

    #[test]
    fn integration_merges_in_order_stops_at_a_conflict_and_starts_again_from_the_base() {
        let (dir, project) = project("integrate");
        let mut tickets = Vec::new();
        for n in [1, 2, 3] {
            let req = WorktreeRequest {
                setup: None,
                ..request(&project, n)
            };
            tickets.push((n, ensure(&tools(), &req).unwrap().path));
        }
        commit(&tickets[0].1, "a.txt", "one");
        // #2 left its work uncommitted, on a detached HEAD: it is committed on its branch
        // before the merge.
        git(&tickets[1].1, &["switch", "--quiet", "--detach"]);
        fs::write(tickets[1].1.join("b.txt"), "two").unwrap();
        // #3 adds the same file as #1, differently.
        commit(&tickets[2].1, "a.txt", "three");
        let req = IntegrateRequest {
            worktree: WorktreeRequest {
                path: project.join(".worktrees/integration"),
                branch: Some(INTEGRATION_BRANCH.into()),
                // Setup sees the merged tickets, and what it makes is there for the suite.
                setup: Some("test -f a.txt && test -f b.txt && touch set-up".into()),
                env: vec![("HAKONIWA_TICKET".into(), "integration".into())],
                ..request(&project, 0)
            },
            tickets: tickets.clone(),
            test: Some("test -f set-up && echo \"$HAKONIWA_TICKET\" > tested".into()),
        };
        let wt = req.worktree.path.clone();

        let done = integrate(&tools(), &req).unwrap();
        assert_eq!(done.merged, [1, 2]);
        assert_eq!(
            done.conflict,
            Some(crate::pipeline::Conflict {
                ticket: 3,
                paths: vec!["a.txt".into()]
            })
        );
        assert_eq!(done.test, None, "no setup or suite on a conflict");
        assert!(!req.worktree.path.join("set-up").exists());
        assert_eq!(
            git(&tickets[1].1, &["branch", "--show-current"]),
            "hakoniwa/issue-2"
        );
        assert!(
            done.ready
                .notes
                .contains(&"committed what #2 left uncommitted".to_string()),
            "{:?}",
            done.ready.notes
        );
        assert_eq!(git(&tickets[1].1, &["status", "--porcelain"]), "");
        assert_eq!(
            git(&wt, &["status", "--porcelain"]),
            "",
            "the merge was aborted"
        );
        assert_eq!(git(&wt, &["branch", "--show-current"]), INTEGRATION_BRANCH);
        assert_eq!(done.sha, git(&wt, &["rev-parse", "HEAD"]));

        // Without #3: from the base again, so each ticket is merged once.
        let req = IntegrateRequest {
            tickets: tickets[..2].to_vec(),
            ..req
        };
        let done = integrate(&tools(), &req).unwrap();
        assert_eq!((done.merged.as_slice(), done.conflict), (&[1, 2][..], None));
        assert_eq!(done.test, Some(Ok(())));
        assert_eq!(
            fs::read_to_string(wt.join("tested")).unwrap(),
            "integration\n"
        );
        let merges = git(&wt, &["log", "--merges", "--format=%s"]);
        assert_eq!(
            merges.lines().collect::<Vec<_>>(),
            ["Merge #2 (hakoniwa/issue-2)", "Merge #1 (hakoniwa/issue-1)"]
        );

        let req = IntegrateRequest {
            test: Some("echo nope; exit 3".into()),
            ..req
        };
        let done = integrate(&tools(), &req).unwrap();
        let failed = done.test.unwrap().unwrap_err();
        assert!(
            failed.starts_with("test 'echo nope; exit 3' failed"),
            "{failed}"
        );
        assert!(failed.ends_with("nope"), "{failed}");

        // A ticket left out is gone from the branch: each run starts from the base.
        let req = IntegrateRequest {
            tickets: tickets[1..2].to_vec(),
            test: None,
            worktree: WorktreeRequest {
                setup: None,
                ..req.worktree
            },
        };
        integrate(&tools(), &req).unwrap();
        let merges = git(&wt, &["log", "--merges", "--format=%s"]);
        assert_eq!(merges, "Merge #2 (hakoniwa/issue-2)");
        assert!(!wt.join("a.txt").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn clean_removes_hakoniwas_worktrees_keeps_changed_ones_unless_forced_and_leaves_branches() {
        let (dir, project) = project("clean");
        let marker = dir.join("torn-down");
        for n in [1, 2] {
            let req = WorktreeRequest {
                setup: None,
                env: vec![("HAKONIWA_TICKET".into(), n.to_string())],
                ..request(&project, n)
            };
            ensure(&tools(), &req).unwrap();
        }
        // #2 has work nobody committed.
        fs::write(project.join(".worktrees/issue-2/draft.txt"), "wip").unwrap();
        // Not Hakoniwa's: left alone.
        let mine = project.join(".worktrees/mine");
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "mine",
                mine.to_str().unwrap(),
            ],
        );
        let req = CleanRequest {
            project: project.clone(),
            dir: PathBuf::from(".worktrees"),
            teardown: Some(format!(
                "true || true; echo \"$HAKONIWA_TICKET\" >> '{}' # done",
                marker.display()
            )),
            force: false,
        };
        let done = clean_now(&tools(), &req).unwrap();
        assert_eq!(done.removed, [project.join(".worktrees/issue-1")]);
        assert_eq!(done.kept.len(), 1, "{:?}", done.kept);
        assert!(done.kept[0].starts_with(&format!(
            "kept {}",
            project.join(".worktrees/issue-2").display()
        )));
        assert!(project.join(".worktrees/issue-2/draft.txt").exists());
        assert!(mine.exists());
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "1\n2\n",
            "each with its own env"
        );

        // A failed teardown keeps it, unless forced.
        let failing = CleanRequest {
            teardown: Some("exit 1".into()),
            ..req.clone()
        };
        let done = clean_now(&tools(), &failing).unwrap();
        assert!(done.removed.is_empty() && done.kept.len() == 1, "{done:?}");
        assert!(
            done.kept[0].contains("teardown 'exit 1' failed"),
            "{done:?}"
        );
        // Opened through a symlink (as temp folders are on macOS), git lists the resolved
        // path; the answer still names it as the project was opened.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let forced = CleanRequest {
            project: link.clone(),
            force: true,
            ..failing
        };
        let done = clean_now(&tools(), &forced).unwrap();
        assert_eq!(done.removed, [link.join(".worktrees/issue-2")]);
        assert_eq!(done.warnings.len(), 1);
        assert!(
            done.warnings[0].starts_with("removed issue-2, but teardown 'exit 1' failed"),
            "{:?}",
            done.warnings
        );
        assert!(done.kept.is_empty());
        assert!(mine.exists());
        let branches = git(&project, &["branch", "--list", "hakoniwa/*"]);
        assert!(branches.contains("hakoniwa/issue-1") && branches.contains("hakoniwa/issue-2"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_identity_is_lent_unless_both_name_and_email_are_set() {
        let (dir, project) = project("identity");
        git(&project, &["config", "user.name", "Someone"]);
        git(&project, &["config", "user.email", "someone@example.com"]);
        assert!(identity(&tools(), &project).is_empty());
        // An email without a name still can't commit.
        git(&project, &["config", "user.name", ""]);
        assert!(identity(&tools(), &project).contains(&"user.name=Hakoniwa"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn work_left_in_a_worktree_by_an_earlier_chain_is_kept_on_its_branch() {
        let (dir, project) = project("leftwork");
        // A new chain knows nothing of the last one's setup.
        let req = WorktreeRequest {
            setup: None,
            ..request(&project, 7)
        };
        let wt = ensure(&tools(), &req).unwrap().path;
        fs::write(wt.join("fix.txt"), "uncommitted").unwrap();
        let again = ensure(&tools(), &req).unwrap();
        assert_eq!(
            fs::read_to_string(wt.join("fix.txt")).unwrap(),
            "uncommitted"
        );
        assert_eq!(git(&wt, &["status", "--porcelain"]), "");
        assert!(
            again.notes.contains(
                &"left by an earlier run, so it was made again; its work is on hakoniwa/issue-7"
                    .to_string()
            ),
            "{:?}",
            again.notes
        );

        // Commits made on a detached HEAD come along too.
        git(&wt, &["switch", "--quiet", "--detach"]);
        commit(&wt, "detached.txt", "detached");
        ensure(&tools(), &req).unwrap();
        assert!(wt.join("detached.txt").exists() && wt.join("fix.txt").exists());

        // An unfinished merge isn't committed with its conflict markers: it stays as it is.
        git(&wt, &["branch", "other", "HEAD"]);
        commit(&wt, "fix.txt", "ours");
        git(&wt, &["switch", "--quiet", "other"]);
        commit(&wt, "fix.txt", "theirs");
        git(&wt, &["switch", "--quiet", "hakoniwa/issue-7"]);
        // With an identity, so it is the conflict that stops it.
        let merge = [
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "merge",
            "other",
        ];
        assert!(run(Path::new("git"), &wt, &merge).is_err());
        let before = fs::read_to_string(wt.join("fix.txt")).unwrap();
        assert!(before.contains("<<<<<<<"), "{before}");
        let Err(Failure::Error(e)) = ensure(&tools(), &req) else {
            panic!("made again over an unfinished merge");
        };
        assert_eq!(e, "it holds an unfinished merge; finish or abort it there");
        assert!(e.len() <= 72, "the log cuts it there");
        assert_eq!(fs::read_to_string(wt.join("fix.txt")).unwrap(), before);

        // Nor once its conflicts are resolved and staged, or in a rebase or cherry-pick.
        let refused = |what: &str| match ensure(&tools(), &req) {
            Err(Failure::Error(e)) => {
                assert_eq!(
                    e,
                    format!("it holds an unfinished {what}; finish or abort it there")
                );
            }
            other => panic!("{what}: {other:?}"),
        };
        fs::write(wt.join("fix.txt"), "resolved").unwrap();
        git(&wt, &["add", "fix.txt"]);
        refused("merge");
        assert_eq!(git(&wt, &["diff", "--cached", "--name-only"]), "fix.txt");
        git(&wt, &["merge", "--abort"]);
        for (what, args) in [
            ("rebase", ["rebase", "other"]),
            ("cherry-pick", ["cherry-pick", "other"]),
        ] {
            let id = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
            assert!(run(Path::new("git"), &wt, &[&id[..], &args[..]].concat()).is_err());
            fs::write(wt.join("fix.txt"), "resolved").unwrap();
            git(&wt, &["add", "fix.txt"]);
            refused(what);
            git(&wt, &[what, "--abort"]);
        }

        // Nor is the branch moved back over commits only it has.
        let tip = git(&wt, &["rev-parse", "HEAD"]);
        git(&wt, &["switch", "--quiet", "--detach", "HEAD~1"]);
        fs::write(wt.join("draft.txt"), "wip").unwrap();
        let Err(Failure::Error(e)) = ensure(&tools(), &req) else {
            panic!("made again from behind its branch");
        };
        assert_eq!(
            e,
            "it holds unsaved work off its branch; commit or discard it"
        );
        assert!(wt.join("draft.txt").exists());
        assert_eq!(git(&project, &["rev-parse", "hakoniwa/issue-7"]), tip);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_leftover_worktree_is_torn_down_with_the_env_it_was_set_up_with() {
        let (dir, project) = project("oldenv");
        let marker = dir.join("torn-down");
        let on = |slot: &str| WorktreeRequest {
            setup: None,
            teardown: Some(format!("echo \"$HAKONIWA_SLOT\" >> '{}'", marker.display())),
            env: vec![("HAKONIWA_SLOT".into(), slot.into())],
            ..request(&project, 9)
        };
        ensure(&tools(), &on("0")).unwrap();
        ensure(&tools(), &on("3")).unwrap();
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "0\n",
            "not the new slot"
        );
        let env = project.join(".worktrees/issue-9").join(TICKET_ENV_FILE);
        assert!(
            fs::read_to_string(env)
                .unwrap()
                .contains("HAKONIWA_SLOT='3'")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn what_a_setup_that_never_finished_left_is_not_committed() {
        let (dir, project) = project("halfsetup");
        let failing = WorktreeRequest {
            setup: Some("touch half-installed; exit 1".into()),
            ..request(&project, 8)
        };
        assert!(ensure(&tools(), &failing).is_err());
        let wt = project.join(".worktrees/issue-8");
        assert!(wt.join("half-installed").exists());
        let again = WorktreeRequest {
            setup: None,
            ..failing
        };
        ensure(&tools(), &again).unwrap();
        assert!(!wt.join("half-installed").exists());
        assert_eq!(git(&wt, &["log", "--format=%s"]), "first");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_port_checks_both_loopbacks_and_an_empty_block() {
        assert_eq!(busy_port(20_000, 0), None, "no ports, nothing busy");
        let v4 = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = v4.local_addr().unwrap().port();
        assert_eq!(busy_port(p, 1), Some(p));
        drop(v4);
        // Only where the machine has IPv6.
        if let Ok(v6) = std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) {
            let p = v6.local_addr().unwrap().port();
            assert_eq!(busy_port(p, 1), Some(p), "a server on ::1 alone is found");
        }
    }

    #[test]
    fn a_reused_worktree_keeps_its_ticket_env_out_of_git() {
        let (dir, project) = project("reuse-env");
        // A worktree made before ticket.env was excluded.
        let wt = project.join(".worktrees/issue-6");
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "hakoniwa/issue-6",
                wt.to_str().unwrap(),
            ],
        );
        let req = WorktreeRequest {
            setup_completed: true,
            env: vec![("DATABASE_URL".into(), "postgres://secret".into())],
            ..request(&project, 6)
        };
        ensure(&tools(), &req).unwrap();
        assert!(wt.join(TICKET_ENV_FILE).exists());
        assert_eq!(
            git(&wt, &["status", "--porcelain", "--untracked-files=all"]),
            "",
            "its ticket.env can't be committed"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_busy_port_is_found_before_setup_and_the_env_reaches_setup_and_its_file() {
        let (dir, project) = project("ports");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let env = vec![
            ("HAKONIWA_TICKET".to_string(), "4".to_string()),
            ("NOTE".to_string(), "it's $HOME".to_string()),
        ];
        let req = WorktreeRequest {
            setup: Some("echo \"$HAKONIWA_TICKET\" > setup-saw".into()),
            env: env.clone(),
            probe: Some((port, 1)),
            ..request(&project, 4)
        };
        let teardown = WorktreeRequest {
            teardown: Some("echo torn >> ../../torn-down".into()),
            ..req.clone()
        };
        assert_eq!(ensure(&tools(), &teardown), Err(Failure::PortBusy(port)));
        assert!(
            !req.path.exists(),
            "a busy slot touches no git: no worktree made"
        );
        assert!(!git(&project, &["worktree", "list"]).contains("issue-4"));

        drop(listener);
        let ready = ensure(&tools(), &teardown).unwrap();
        assert!(
            !project.join("torn-down").exists(),
            "nothing to tear down after a busy slot"
        );
        assert!(
            !ready.notes.iter().any(|n| n.contains("made again")),
            "{:?}",
            ready.notes
        );
        assert_eq!(
            fs::read_to_string(ready.path.join("setup-saw")).unwrap(),
            "4\n"
        );
        // The file gives a shell exactly the same values, quotes and all.
        let out = Command::new("sh")
            .args([
                "-c",
                ". ./.hakoniwa/ticket.env && printf '%s|%s' \"$HAKONIWA_TICKET\" \"$NOTE\"",
            ])
            .current_dir(&ready.path)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "4|it's $HOME");
        assert_eq!(
            git(
                &ready.path,
                &["status", "--porcelain", "--untracked-files=all"]
            ),
            "?? setup-saw",
            "ticket.env stays out of git"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_teardown_waits_for_a_place_under_the_run_cap() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-wt-cap-{}", std::process::id()));
        let cap = crate::dispatch::RunCap::new(1);
        let place = cap.take();
        let w = Worktrees::with_cap(tools(), Some(cap.clone()));
        let mut r = removal(&dir, &dir.join("gone"));
        r.teardown = Some("true".into());
        w.remove("t".into(), r);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(w.poll().is_empty(), "a run holds the only place");
        drop(place);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some((tag, _)) = w.poll().pop() {
                assert_eq!(tag, "t");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "never ran");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(cap.used(), 0, "given back once done");
    }

    #[test]
    fn a_job_cancelled_while_waiting_for_a_place_runs_no_setup_and_one_without_commands_doesnt_wait()
     {
        let (dir, project) = project("cap-cancel");
        let cap = crate::dispatch::RunCap::new(1);
        let place = cap.take();
        let w = Worktrees::with_cap(tools(), Some(cap.clone()));
        let answer = |w: &Worktrees| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(a) = w.poll().pop() {
                    return a;
                }
                assert!(std::time::Instant::now() < deadline, "no answer");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        // No setup: made at once, though a run holds the only place.
        let plain = WorktreeRequest {
            setup: None,
            ..request(&project, 1)
        };
        w.ensure("plain".into(), plain);
        let (tag, a) = answer(&w);
        assert_eq!(tag, "plain");
        assert!(matches!(a, WorktreeAnswer::Ready(Ok(_))), "{a:?}");

        // With setup: it waits for the place, and is cancelled meanwhile.
        let req = request(&project, 2);
        let setup_ran = req.path.join("setup-ran");
        w.ensure("t".into(), req);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(w.poll().is_empty(), "waiting for the place");
        w.cancel("t".into());
        drop(place);
        let (tag, a) = answer(&w);
        assert_eq!(tag, "t");
        assert!(
            matches!(&a, WorktreeAnswer::Ready(Err(Failure::Error(e))) if e.contains("cancelled")),
            "{a:?}"
        );
        assert!(!setup_ran.exists(), "no setup for a chain that stopped");
        assert_eq!(cap.used(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn teardown_runs_before_a_worktree_goes_and_a_failed_one_keeps_it() {
        let (dir, project) = project("teardown");
        let env = vec![("HAKONIWA_TICKET".to_string(), "5".to_string())];
        let marker = dir.join("torn-down");
        let teardown = format!("echo \"$HAKONIWA_TICKET\" >> '{}'", marker.display());
        let req = WorktreeRequest {
            setup: None,
            teardown: Some(teardown.clone()),
            env: env.clone(),
            ..request(&project, 5)
        };
        let wt = ensure(&tools(), &req).unwrap().path;

        // A setup cut short: torn down before it is made again.
        ensure(&tools(), &req).unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "5\n");

        let failing = Removal {
            teardown: Some("echo 'compose: no such service' >&2; exit 3".into()),
            env: env.clone(),
            ..removal(&project, &wt)
        };
        let err = remove(&tools(), &failing).unwrap_err();
        assert!(err.contains("teardown"), "{err}");
        assert!(err.contains("no such service"), "{err}");
        assert!(
            wt.exists(),
            "kept, so what it left running can be stopped by hand"
        );

        let ok = Removal {
            teardown: Some(teardown),
            env,
            ..removal(&project, &wt)
        };
        assert_eq!(remove(&tools(), &ok).unwrap(), wt);
        assert!(!wt.exists(), "removed, ticket.env and all");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "5\n5\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_clean_worktree_is_removed_and_one_with_changes_is_kept() {
        let (dir, project) = project("remove");
        let clean = ensure(&tools(), &request(&project, 1)).unwrap().path;
        fs::remove_file(clean.join("setup-ran")).unwrap();
        assert_eq!(remove(&tools(), &removal(&project, &clean)).unwrap(), clean);
        assert!(!clean.exists());
        assert!(
            git(&project, &["branch", "--list", "hakoniwa/issue-1"]).contains("issue-1"),
            "the branch stays"
        );

        let dirty = ensure(&tools(), &request(&project, 2)).unwrap().path;
        let err = remove(&tools(), &removal(&project, &dirty)).unwrap_err();
        assert!(err.starts_with("kept "), "{err}");
        assert!(dirty.join("setup-ran").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
