//! Ticket worktrees: with `[worktrees]`, each `per_ticket` ticket is worked in a git
//! worktree of its own, `<dir>/issue-<n>` on branch `hakoniwa/issue-<n>`. A local ticket's are
//! `<dir>/plan-<feature>-<n>` and `hakoniwa/plan-<feature>-<n>`, as every feature has a ticket 1.
//!
//! The app core never touches git. It asks with
//! [`crate::app::WorktreeAction::Prepare`] and [`crate::app::WorktreeAction::Remove`];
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
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use crate::config::WorktreesConfig;
use crate::pipeline::{Conflict, TicketRef};
use crate::plans::Feature;
use crate::ship::{Tools, run};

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
    /// The feature the ticket (or, for an integration, each of its tickets) belongs to, when
    /// it is local.
    pub feature: Option<String>,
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
    /// The branch, when not the ticket's own ([`TicketRef::branch`]): the integration's.
    pub branch: Option<String>,
}

impl WorktreeRequest {
    /// Ticket `number`, of the feature this is for.
    fn ticket_named(&self, number: u64) -> TicketRef<'_> {
        TicketRef {
            feature: self.feature.as_deref(),
            number,
        }
    }

    fn name(&self) -> TicketRef<'_> {
        self.ticket_named(self.ticket)
    }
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
pub fn ticket_env<'a>(
    cfg: &WorktreesConfig,
    project: &Path,
    ticket: impl Into<TicketRef<'a>>,
    slot: u32,
    path: &Path,
) -> Option<Vec<(String, String)>> {
    let ticket = ticket.into();
    let (id, unit) = (ticket.number.to_string(), ticket.unit());
    unit_env(cfg, project, (&id, &unit, &ticket.branch()), slot, path)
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
    let mut making = Making {
        tools,
        req,
        gate,
        path: req.path.to_string_lossy().into_owned(),
        branch: req.branch.clone().unwrap_or_else(|| req.name().branch()),
        notes: Vec::new(),
    };
    let default_branch = making.prepare()?;
    making.bring_up(default_branch.as_deref())?;
    mark_set_up(tools, &req.path)?;
    Ok(Ready {
        path: req.path.clone(),
        default_branch,
        notes: making.notes,
    })
}

/// A worktree being got ready.
struct Making<'a> {
    tools: &'a Tools,
    req: &'a WorktreeRequest,
    gate: &'a Gate<'a>,
    /// `req.path`, for git.
    path: String,
    branch: String,
    /// What was done, for the log.
    notes: Vec<String>,
}

impl Making<'_> {
    /// Runs git in the main checkout.
    fn git(&self, args: &[&str]) -> Result<String, String> {
        run(&self.tools.git, &self.req.project, args)
    }

    /// What comes before the worktree is touched. Returns origin's default branch, if the
    /// worktree starts from it.
    fn prepare(&self) -> Result<Option<String>, String> {
        self.git(&["worktree", "prune"])?;
        let default_branch = self.default_branch()?;
        self.hide_from_git()?;
        Ok(default_branch)
    }

    fn default_branch(&self) -> Result<Option<String>, String> {
        let Base::Default { or_head } = self.req.base else {
            return Ok(None);
        };
        let head = self.git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]);
        if or_head && head.is_err() {
            return Ok(None);
        }
        head.map(|h| Some(h.strip_prefix("origin/").unwrap_or(&h).to_string()))
            .map_err(|e| {
                format!(
                    "couldn't tell origin's default branch ({e}); run git remote set-head origin --auto"
                )
            })
    }

    /// Keeps the worktrees out of the main checkout's `git status`, and each worktree's
    /// ticket.env (which can hold secrets from [worktrees.env]) out of its own, before
    /// anything is written.
    fn hide_from_git(&self) -> Result<(), String> {
        let project = &self.req.project;
        let mut patterns = vec![format!("/{TICKET_ENV_FILE}")];
        if let Some(parent) = self.req.path.parent() {
            patterns.extend(exclude_pattern(project, parent));
        }
        crate::dispatch::exclude_from_git(project, &patterns).map_err(|e| e.to_string())
    }

    /// Uses the worktree as it is, or makes it, by the module's table.
    fn bring_up(&mut self, default_branch: Option<&str>) -> Result<(), Failure> {
        let is_worktree = self.req.path.join(".git").exists();
        if is_worktree && self.req.setup_completed {
            return Ok(write_env(&self.req.path, &self.req.env)?);
        }
        self.clear_the_way(is_worktree)?;
        self.make(default_branch)
    }

    /// Leaves nothing at the worktree's path, on disk or in git's list.
    fn clear_the_way(&mut self, is_worktree: bool) -> Result<(), String> {
        if is_worktree {
            return self.take_down();
        }
        self.remove_empty_folder()?;
        self.forget_deleted()?;
        if self.req.setup_completed {
            self.notes.push(
                "its folder was gone, so it was made again on its branch; what wasn't committed is lost"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// A deleted worktree that was locked stays registered until it is unlocked.
    fn forget_deleted(&self) -> Result<(), String> {
        if self.git(&["worktree", "unlock", &self.path]).is_ok() {
            self.git(&["worktree", "prune"])?;
        }
        Ok(())
    }

    /// Removes a worktree whose setup was cut short, or that an earlier chain left (a failed
    /// ticket, one that conflicted): start again rather than trust it, after stopping
    /// whatever it started. Once it was set up it may hold work, which goes on its branch
    /// first.
    fn take_down(&mut self) -> Result<(), String> {
        let note = self.save_work()?;
        self.tear_down();
        let _ = self.git(&["worktree", "unlock", &self.path]);
        self.git(&["worktree", "remove", "--force", &self.path])?;
        self.git(&["worktree", "prune"])?;
        self.notes.push(note);
        Ok(())
    }

    /// Puts the work the worktree may hold on its branch. Returns why it is made again.
    fn save_work(&self) -> Result<String, String> {
        if !self.may_hold_work()? {
            return Ok("its setup hadn't finished, so it was made again".to_string());
        }
        keep_work(self.tools, &self.req.path, self.req.name())?;
        Ok(format!(
            "left by an earlier run, so it was made again; its work is on {}",
            self.branch
        ))
    }

    /// The integration worktree is made from the tickets' branches each time, so it holds
    /// none.
    fn may_hold_work(&self) -> Result<bool, String> {
        Ok(self.req.branch.is_none() && set_up_marker(self.tools, &self.req.path)?.exists())
    }

    /// Stops what the setup started. A failure is only noted.
    fn tear_down(&mut self) {
        let Some(teardown) = &self.req.teardown else {
            return;
        };
        // With the env it was set up with: a new chain may have given it another slot.
        let run = with_own_env(&self.req.path, teardown);
        if let Err(e) = shell("teardown", &run, &self.req.path, &self.req.env, self.gate) {
            self.notes.push(e.replace(&run, teardown));
        }
    }

    /// Removes the folder at the worktree's path, if there is one. Fails when it holds
    /// anything.
    fn remove_empty_folder(&self) -> Result<(), String> {
        let folder = &self.req.path;
        if !folder.exists() {
            return Ok(());
        }
        let empty = fs::read_dir(folder).is_ok_and(|mut d| d.next().is_none());
        if !empty {
            return Err(format!(
                "{} is in the way: it is there but isn't a git worktree",
                self.path
            ));
        }
        fs::remove_dir(folder).map_err(|e| format!("{}: {e}", self.path))
    }

    /// Makes the worktree and gets it set up.
    fn make(&mut self, default_branch: Option<&str>) -> Result<(), Failure> {
        // A new slot's ports are checked before git is touched, so a busy one costs nothing.
        let busy = |(first, count)| busy_port(first, count);
        if let Some(port) = self.req.probe.and_then(busy) {
            return Err(Failure::PortBusy(port));
        }
        create_parent(&self.req.path)?;
        self.add(default_branch)?;
        Ok(self.fill()?)
    }

    /// `git worktree add`, on the ticket's branch when that exists, or else on a new one.
    fn add(&mut self, default_branch: Option<&str>) -> Result<(), String> {
        let (path, branch) = (&self.path, &self.branch);
        let who = self.req.branch.clone();
        let reason = format!(
            "hakoniwa {}",
            who.unwrap_or_else(|| self.req.name().label())
        );
        let add = ["worktree", "add", "--quiet", "--lock", "--reason", &reason];
        let local = format!("refs/heads/{branch}");
        let note = if self
            .git(&["rev-parse", "--verify", "--quiet", &local])
            .is_ok()
        {
            self.git(&[&add[..], &[path, branch]].concat())?;
            format!("made on its branch {branch}")
        } else {
            let start = fetch_base(
                self.tools,
                &self.req.project,
                &self.req.base,
                default_branch,
            )?
            .unwrap_or_else(|| "HEAD".to_string());
            self.git(&[&add[..], &["-b", branch, path, &start]].concat())?;
            format!("made on a new branch {branch} from {start}")
        };
        self.notes.push(note);
        Ok(())
    }

    /// Puts into the new worktree what git doesn't: its env, the copied files, and whatever
    /// the setup makes.
    fn fill(&mut self) -> Result<(), String> {
        write_env(&self.req.path, &self.req.env)?;
        for file in &self.req.copy {
            let note = self.copy_in(file)?;
            self.notes.push(note);
        }
        set_up(self.req, self.gate, &mut self.notes)
    }

    /// Copies `file` from the project, and says so, or why not.
    fn copy_in(&self, file: &str) -> Result<String, String> {
        let from = self.req.project.join(file);
        if !from.is_file() {
            return Ok(format!("{file} isn't in the project, so it wasn't copied"));
        }
        // A file git doesn't ignore would be committed with the ticket's work, and would
        // keep its worktree from being removed: a `.env` must never end up in a commit.
        let ignored = ["check-ignore", "-q", "--", file];
        if run(&self.tools.git, &self.req.path, &ignored).is_err() {
            return Ok(format!(
                "{file} wasn't copied: git doesn't ignore it, so it would be committed; \
                 add it to .gitignore"
            ));
        }
        let to = self.req.path.join(file);
        create_parent(&to)?;
        fs::copy(&from, &to).map_err(|e| format!("couldn't copy {file}: {e}"))?;
        Ok(format!("copied {file}"))
    }
}

/// Runs the request's setup, if it has one, in its worktree.
fn set_up(req: &WorktreeRequest, gate: &Gate, notes: &mut Vec<String>) -> Result<(), String> {
    if let Some(setup) = &req.setup {
        shell("setup", setup, &req.path, &req.env, gate)?;
        notes.push(format!("set up with '{setup}'"));
    }
    Ok(())
}

/// The commit to start from for `base`, brought up to date by git in `dir`. `None` when
/// that is the project's `HEAD`.
fn fetch_base(
    tools: &Tools,
    dir: &Path,
    base: &Base,
    default_branch: Option<&str>,
) -> Result<Option<String>, String> {
    match (base, default_branch) {
        (Base::Branch(b), _) => Ok(Some(b.clone())),
        (Base::Default { .. }, Some(d)) => {
            run(&tools.git, dir, &["fetch", "--quiet", "origin", d])?;
            Ok(Some(format!("origin/{d}")))
        }
        (Base::Default { .. }, None) => Ok(None),
    }
}

fn create_parent(path: &Path) -> Result<(), String> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))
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

/// Puts what a worktree about to be made again holds on `ticket`'s branch. An error means
/// it couldn't without losing or garbling something: the worktree must then stay.
fn keep_work(tools: &Tools, path: &Path, ticket: TicketRef) -> Result<(), String> {
    check_nothing_unfinished(tools, path)?;
    // Moving the branch to where the worktree is must not drop commits the branch has.
    let git = |args: &[&str]| run(&tools.git, path, args);
    let local = format!("refs/heads/{}", ticket.branch());
    if git(&["rev-parse", "--verify", "--quiet", &local]).is_ok()
        && git(&["merge-base", "--is-ancestor", &local, "HEAD"]).is_err()
    {
        return Err(unsaved_work("off its branch"));
    }
    commit_leftovers(tools, path, ticket)
        .map(|_| ())
        .map_err(|e| format!("{}\n{e}", unsaved_work("git couldn't commit")))
}

/// Committing in the middle of a rebase would drop the rest of it, and in a merge finish it
/// behind your back.
fn check_nothing_unfinished(tools: &Tools, path: &Path) -> Result<(), String> {
    if let Some(what) = unfinished(tools, path)? {
        return Err(format!(
            "it holds an unfinished {what}; finish or abort it there"
        ));
    }
    if !conflicted_paths(tools, path)?.is_empty() {
        return Err(unsaved_work("and unresolved conflicts"));
    }
    Ok(())
}

/// Why a worktree stays. The log shows the first line, up to 72 characters.
fn unsaved_work(why: &str) -> String {
    format!("it holds unsaved work {why}; commit or discard it")
}

fn conflicted_paths(tools: &Tools, dir: &Path) -> Result<String, String> {
    run(&tools.git, dir, &["diff", "--name-only", "--diff-filter=U"])
}

/// Writes the ticket's env to [`TICKET_ENV_FILE`] in its worktree.
fn write_env(path: &Path, env: &[(String, String)]) -> Result<(), String> {
    if env.is_empty() {
        return Ok(());
    }
    let file = path.join(TICKET_ENV_FILE);
    create_parent(&file)?;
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
    let git = |args: &[&str]| run(&tools.git, &r.project, args);
    let p = r.path.to_string_lossy();
    let failed = tear_down(r, gate).map_err(|e| format!("kept {p}: {e}"))?;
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
    Ok((r.path.clone(), failed))
}

/// Runs the removal's teardown. A failure is an error, or with `force` returned as text; a
/// cancelled one is always an error.
fn tear_down(r: &Removal, gate: &Gate) -> Result<Option<String>, String> {
    let run = |teardown| shell("teardown", teardown, &r.path, &r.env, gate);
    let Err(e) = r.teardown.as_deref().map_or(Ok(()), run) else {
        return Ok(None);
    };
    if r.force && !e.starts_with("cancelled") {
        return Ok(Some(e));
    }
    Err(e)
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

/// Removes every Hakoniwa worktree (`issue-<n>`, `plan-<feature>-<n>`, `integration`) under the request's `dir`,
/// each after its teardown, which gets the worktree's own env from its `ticket.env`. One
/// with changes, or whose teardown failed, is kept unless `force`. Branches stay.
#[cfg(test)]
pub fn clean_now(tools: &Tools, req: &CleanRequest) -> Result<Cleaned, String> {
    clean(tools, req, &Gate::default())
}

fn clean(tools: &Tools, req: &CleanRequest, gate: &Gate) -> Result<Cleaned, String> {
    run(&tools.git, &req.project, &["worktree", "prune"])?;
    let list = run(
        &tools.git,
        &req.project,
        &["worktree", "list", "--porcelain"],
    )?;
    // Git lists resolved paths; the project may have been opened through a symlink.
    let dir = req.project.join(&req.dir);
    let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    let mut out = Cleaned::default();
    for path in list.lines().filter_map(|l| l.strip_prefix("worktree ")) {
        if let Some(name) = our_worktree(Path::new(path), &resolved) {
            // Named as the project was opened, like every other path Hakoniwa shows.
            clean_one(tools, req, gate, dir.join(name), &mut out);
        }
    }
    Ok(out)
}

/// The folder name of the worktree at `path`, if it is one Hakoniwa makes in `dir`.
fn our_worktree<'a>(path: &'a Path, dir: &Path) -> Option<&'a str> {
    let name = path.file_name()?.to_str()?;
    (path.parent() == Some(dir) && is_our_name(name)).then_some(name)
}

/// `integration`, or a ticket's [`TicketRef::unit`].
fn is_our_name(name: &str) -> bool {
    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let is_issue = name.strip_prefix("issue-").is_some_and(is_number);
    let plan = name.strip_prefix("plan-").and_then(|p| p.rsplit_once('-'));
    let is_feature = |name: &str| Feature::parse(name).is_some();
    let is_local = plan.is_some_and(|(feature, n)| is_feature(feature) && is_number(n));
    is_issue || is_local || name == "integration"
}

/// Removes the worktree at `path`, and notes in `out` how that went.
fn clean_one(tools: &Tools, req: &CleanRequest, gate: &Gate, path: PathBuf, out: &mut Cleaned) {
    let own = req.teardown.as_deref().unwrap_or_default();
    // With the worktree's own env, as its runs had it.
    let run = with_own_env(&path, own);
    // Failures name the teardown as it was written, not with the env in front.
    let plain = |e: String| e.replace(&run, own);
    let name = path.file_name().unwrap_or_default().to_os_string();
    let removal = Removal {
        project: req.project.clone(),
        path,
        teardown: req.teardown.as_ref().map(|_| run.clone()),
        env: Vec::new(),
        force: req.force,
    };
    match remove_gated(tools, &removal, gate) {
        Ok((path, failed)) => {
            let warning = |e| format!("removed {}, but {}", name.to_string_lossy(), plain(e));
            out.warnings.extend(failed.map(warning));
            out.removed.push(path);
        }
        Err(e) => out.kept.push(plain(e)),
    }
}

/// The stage's tickets to integrate, in the order they are merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrateRequest {
    /// The integration worktree, on [`INTEGRATION_BRANCH`].
    pub worktree: WorktreeRequest,
    /// Each ticket's number and worktree: what it left uncommitted is committed before the merge.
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
    pub conflict: Option<Conflict>,
    /// The suite's outcome, when it ran (every ticket merged and `test` is set).
    pub test: Option<Result<(), String>>,
    /// Where the integration branch ended.
    pub sha: String,
}

/// `-c` options naming Hakoniwa as the committer, when git has no identity in `dir` (a
/// fresh machine or CI): a merge commit can't be made without one.
pub(crate) fn identity(tools: &Tools, dir: &Path) -> Vec<&'static str> {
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

/// Commits what `ticket` left uncommitted in its worktree, on its branch. `true` when
/// there was some. If its agent left the worktree on another branch or a detached HEAD,
/// the ticket's branch is moved there first, as shipping does: that is where its work is.
fn commit_leftovers(tools: &Tools, dir: &Path, ticket: TicketRef) -> Result<bool, String> {
    if !dir.join(".git").exists() {
        return Ok(false); // its folder is gone; its branch has what was committed
    }
    let git = |args: &[&str]| run(&tools.git, dir, args);
    let branch = ticket.branch();
    let current = git(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    if current.as_ref() != Ok(&branch) {
        git(&["switch", "--quiet", "-C", &branch])?;
    }
    commit_everything(tools, dir, ticket)
}

/// Commits everything uncommitted in `ticket`'s worktree where it is. `false` when there
/// was nothing.
fn commit_everything(tools: &Tools, dir: &Path, ticket: TicketRef) -> Result<bool, String> {
    let git = |args: &[&str]| run(&tools.git, dir, args);
    git(&["add", "--all"])?;
    if git(&["diff", "--cached", "--quiet"]).is_ok() {
        return Ok(false);
    }
    let refs = ticket.trailer();
    let msg = format!("Work on {} left uncommitted", ticket.label());
    let args = [
        &identity(tools, dir)[..],
        &["commit", "--quiet", "-m", &msg, "-m", &refs],
    ]
    .concat();
    git(&args)?;
    Ok(true)
}

/// Integrates a stage's tickets: gets the integration worktree ready and resets it to its
/// base, commits what each ticket left uncommitted, merges the ticket branches in order
/// (stopping at the first conflict, which is aborted), then runs the suite. Safe to repeat:
/// each time starts again from the base.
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
    let mut ready = start_integration(tools, req, gate)?;
    let (merged, conflict) = merge_tickets(tools, &ready.path, req)?;
    let test = test_merged(req, conflict.as_ref(), gate, &mut ready.notes)?;
    let sha = run(&tools.git, &ready.path, &["rev-parse", "HEAD"])?;
    Ok(Integrated {
        ready,
        merged,
        conflict,
        test,
        sha,
    })
}

/// Gets the integration worktree ready on its base, and commits what each ticket left
/// uncommitted.
fn start_integration(tools: &Tools, req: &IntegrateRequest, gate: &Gate) -> Result<Ready, Failure> {
    // Setup runs once the tickets are merged, so it sees what they changed (dependencies,
    // migrations) and `git clean` doesn't undo it.
    let made = WorktreeRequest {
        setup: None,
        ..req.worktree.clone()
    };
    let mut ready = ensure_gated(tools, &made, gate)?;
    reset_to_base(tools, &req.worktree, ready.default_branch.as_deref())?;
    // Not before the worktree is ready: when its slot's port is busy, all this is done again
    // on the next slot, and a commit made the first time would never be logged.
    ready.notes.extend(commit_tickets(tools, req)?);
    Ok(ready)
}

/// Commits what each ticket left uncommitted, and says for which there was some.
fn commit_tickets(tools: &Tools, req: &IntegrateRequest) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    for (n, dir) in &req.tickets {
        let ticket = req.worktree.ticket_named(*n);
        if commit_leftovers(tools, dir, ticket)? {
            notes.push(format!(
                "committed what {} left uncommitted",
                ticket.label()
            ));
        }
    }
    Ok(notes)
}

/// Each integration starts again from the base. Ignored files (installed dependencies,
/// ticket.env, copied files) stay.
fn reset_to_base(
    tools: &Tools,
    req: &WorktreeRequest,
    default_branch: Option<&str>,
) -> Result<(), String> {
    let git = |args: &[&str]| run(&tools.git, &req.path, args);
    let head = || run(&tools.git, &req.project, &["rev-parse", "HEAD"]);
    let start = fetch_base(tools, &req.path, &req.base, default_branch)?.map_or_else(head, Ok)?;
    let _ = git(&["merge", "--abort"]);
    git(&["reset", "--quiet", "--hard", &start])?;
    git(&["clean", "--quiet", "-fd"]).map(|_| ())
}

/// Merges the tickets' branches in order, up to the first that conflicts: those merged, and
/// that conflict.
fn merge_tickets(
    tools: &Tools,
    dir: &Path,
    req: &IntegrateRequest,
) -> Result<(Vec<u64>, Option<Conflict>), String> {
    let id = identity(tools, dir);
    let mut merged = Vec::new();
    for (n, _) in &req.tickets {
        let conflict = merge_ticket(tools, dir, &id, req.worktree.ticket_named(*n))?;
        if conflict.is_some() {
            return Ok((merged, conflict));
        }
        merged.push(*n);
    }
    Ok((merged, None))
}

/// Merges `ticket`'s branch. A merge that conflicts is aborted.
fn merge_ticket(
    tools: &Tools,
    dir: &Path,
    id: &[&str],
    ticket: TicketRef,
) -> Result<Option<Conflict>, String> {
    let (label, branch) = (ticket.label(), ticket.branch());
    let msg = format!("Merge {label} ({branch})");
    let merge = [
        "merge",
        "--quiet",
        "--no-ff",
        "--no-edit",
        "-m",
        &msg,
        &branch,
    ];
    let Err(e) = run(&tools.git, dir, &[id, &merge[..]].concat()) else {
        return Ok(None);
    };
    let paths: Vec<String> = conflicted_paths(tools, dir)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let _ = run(&tools.git, dir, &["merge", "--abort"]);
    if paths.is_empty() {
        return Err(format!("couldn't merge {label}: {e}"));
    }
    Ok(Some(Conflict {
        ticket: ticket.number,
        paths,
    }))
}

/// Sets the integration worktree up, then runs the suite, if there is one. Does nothing
/// after a conflict.
fn test_merged(
    req: &IntegrateRequest,
    conflict: Option<&Conflict>,
    gate: &Gate,
    notes: &mut Vec<String>,
) -> Result<Option<Result<(), String>>, String> {
    if conflict.is_some() {
        return Ok(None);
    }
    let worktree = &req.worktree;
    set_up(worktree, gate, notes)?;
    let test = req.test.as_deref().map(str::trim).filter(|t| !t.is_empty());
    Ok(test.map(|cmd| shell("test", cmd, &worktree.path, &worktree.env, gate)))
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
    let rel = dir.strip_prefix(project).ok()?;
    let parts = rel.components().try_fold(Vec::new(), step_into)?;
    (!parts.is_empty()).then(|| format!("/{}/", parts.join("/")))
}

/// Follows `part` from the folder `at`, given as its names. `None` when that leaves where
/// the path began.
fn step_into(mut at: Vec<String>, part: Component) -> Option<Vec<String>> {
    match part {
        Component::Normal(name) => at.push(name.to_string_lossy().into_owned()),
        Component::ParentDir => {
            at.pop()?;
        }
        _ => {}
    }
    Some(at)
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
            glab: PathBuf::from("glab"),
        }
    }

    fn request(project: &Path, ticket: u64) -> WorktreeRequest {
        WorktreeRequest {
            project: project.to_path_buf(),
            ticket,
            feature: None,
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
    fn a_cleanup_takes_only_the_worktrees_hakoniwa_names() {
        let ours =
            |name: &str| our_worktree(&Path::new("/w").join(name), Path::new("/w")).is_some();
        for name in ["issue-12", "plan-auth-2", "plan-add-2fa-1", "integration"] {
            assert!(ours(name), "{name}");
        }
        for name in [
            "team",
            "issue-",
            "issue-x",
            "plan-2",
            "plan-auth",
            "plan-Auth-2",
            "plan--2",
        ] {
            assert!(!ours(name), "{name}");
        }
    }

    #[test]
    fn an_integrated_ticket_ships_with_its_why_in_the_commit_made_for_it() {
        let (dir, project) = project("integrate-why");
        let worktree = WorktreeRequest {
            setup: None,
            ..request(&project, 2)
        };
        let ticket = ensure(&tools(), &worktree).unwrap().path;
        fs::write(ticket.join("b.txt"), "two").unwrap();
        // git knows nobody to commit as: an integration works then, so shipping must too.
        for key in ["user.name", "user.email"] {
            git(&project, &["config", key, ""]);
        }
        let req = IntegrateRequest {
            worktree: WorktreeRequest {
                path: project.join(".worktrees/integration"),
                branch: Some(INTEGRATION_BRANCH.into()),
                ..worktree
            },
            tickets: vec![(2, ticket.clone())],
            test: None,
        };
        assert_eq!(integrate(&tools(), &req).unwrap().merged, [2]);

        let issue = crate::pipeline::Ticket {
            number: 2,
            title: "Two".into(),
            parents: vec![],
            unlabelled: true,
            open_blockers: Some(Default::default()),
            local: None,
        };
        let why = crate::why::Reason::Given("Goal: b.".into());
        let ship = crate::ship::ShipRequest::new(
            crate::forge::Forge::Github,
            &issue,
            String::new(),
            &why,
            "main".into(),
        );
        let with_gh = Tools {
            gh: crate::tickets::tests::fake_gh(&dir, "exit 0"),
            ..tools()
        };
        crate::ship::ship(&with_gh, &ticket, &ship).unwrap();
        assert_eq!(
            git(&project, &["log", "-1", "--format=%B", "hakoniwa/issue-2"]),
            "Work on #2 left uncommitted\n\nGoal: b.\n\nRefs #2"
        );
        let _ = fs::remove_dir_all(&dir);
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
