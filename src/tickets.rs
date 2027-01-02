//! Lists the tickets a `per_ticket` pipeline stage works through (#33): the project's open
//! issues labelled `ready-for-agent`, on GitHub through `gh` and on GitLab through
//! [`crate::gitlab`]. When the chain's input names an issue none of them covers, it also looks
//! that issue up, to say why it can't be worked (#165, decided by [`crate::guards`]). With `tickets = "local"` it lists ticket files instead,
//! which [`crate::plans`] reads.
//!
//! The app core never runs either. It asks for a list with
//! [`crate::app::TicketAction::List`]; the shell calls [`Lister::request`], and hands
//! each answer back with [`crate::app::App::apply_ticket_list`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use serde::Deserialize;

use crate::app::first_line;
use crate::forge::Forge;
use crate::guards::{Decision, OPEN_LIMIT, OpenIssue, Record, Skip};
use crate::issues::parents_of;
use crate::pipeline::{OpenBlockers, Ticket, choose_tickets, without_tickets};
use crate::ship::Tools;

/// Overrides the `gh` program Hakoniwa lists tickets with.
pub const GH_BIN_ENV: &str = "HAKONIWA_GH_BIN";
/// The label that marks an issue as ready for an agent.
pub const READY_LABEL: &str = "ready-for-agent";

/// The `gh` to run: `HAKONIWA_GH_BIN`, else `gh` on the `PATH`.
pub fn gh_bin() -> PathBuf {
    program(GH_BIN_ENV, "gh")
}

/// The program the environment variable `var` names, else `name` on the `PATH`.
pub(crate) fn program(var: &str, name: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(name), PathBuf::from)
}

/// What to ask `gh` about each issue. `blockedBy` comes with the list, so a large backlog
/// costs no request per ticket.
const FIELDS: &str = "number,title,body,parent,url,blockedBy";
/// The same for a `gh` older than issue dependencies, then for one older than sub-issues too:
/// each refuses a field it doesn't know.
const OLDER_FIELDS: [&str; 2] = ["number,title,body,parent", "number,title,body"];
/// What to ask about each open issue when looking up named ones, and for an older `gh`.
const OPEN_FIELDS: &str = "number,title,body,labels,parent";
const OLD_OPEN_FIELDS: &str = "number,title,body,labels";

/// The arguments for listing the ready tickets, with these JSON `fields`.
fn gh_args(fields: &str) -> Vec<String> {
    let args = ["issue", "list", "--state", "open", "--label", READY_LABEL];
    let rest = ["--json", fields, "--limit", "200"];
    args.into_iter().chain(rest).map(String::from).collect()
}

/// The arguments for listing every open issue, with these JSON `fields`.
fn open_args(fields: &str) -> Vec<String> {
    let limit = OPEN_LIMIT.to_string();
    let args = [
        "issue", "list", "--state", "open", "--json", fields, "--limit", &limit,
    ];
    args.into_iter().map(String::from).collect()
}

/// What a `per_ticket` stage was given to work: the `ready-for-agent` tickets, any named
/// issue that passed the guards as an unlabelled ticket, and the named issues it can't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TicketList {
    pub tickets: Vec<Ticket>,
    pub skips: Vec<Skip>,
    /// With local tickets: what the input named (`auth`), or `None` when it named none.
    pub about: Option<String>,
    /// With local tickets, and none named: why each feature that was passed over can't be read.
    pub unread: Vec<String>,
}

/// A list of only these ready tickets, as tests hand the app.
#[cfg(test)]
impl From<Vec<Ticket>> for TicketList {
    fn from(tickets: Vec<Ticket>) -> Self {
        Self {
            tickets,
            ..Self::default()
        }
    }
}

/// The ticket list a stage is given from the issues of `project` on `forge`.
pub fn list_issues(
    tools: &Tools,
    forge: Forge,
    project: &Path,
    named: &BTreeSet<u64>,
) -> Result<TicketList, String> {
    match forge {
        Forge::Github => list_tickets(&tools.gh, project, named),
        Forge::Gitlab => crate::gitlab::list_tickets(&tools.glab, project, named),
    }
}

/// The ticket list a stage is given on GitHub: the ready tickets, plus what the guards decided
/// about each of the `named` issues that none of them is or belongs to. Only a failed ready list
/// is an error: a failed look-up skips the issues it concerns.
pub fn list_tickets(
    gh: &Path,
    project: &Path,
    named: &BTreeSet<u64>,
) -> Result<TicketList, String> {
    let look_up = |missing: &[u64]| look_up(gh, project, missing);
    Ok(with_named(list_ready(gh, project)?, named, look_up))
}

/// The `ready` tickets, plus what `look_up` decides about each of the `named` issues that none of
/// them is or belongs to. It isn't asked when there is none.
pub(crate) fn with_named(
    mut ready: Vec<Ticket>,
    named: &BTreeSet<u64>,
    look_up: impl FnOnce(&[u64]) -> Decision,
) -> TicketList {
    let missing = without_tickets(named, &choose_tickets(ready.clone(), named));
    let decision = if missing.is_empty() {
        Decision::default()
    } else {
        look_up(&missing)
    };
    ready.extend(decision.tickets);
    TicketList {
        tickets: ready,
        skips: decision.skips,
        ..TicketList::default()
    }
}

/// What the guards decide about the `missing` issues, from what `gh` says about them.
fn look_up(gh: &Path, project: &Path, missing: &[u64]) -> Decision {
    let open = match list_open(gh, project) {
        Ok(open) => open,
        Err(e) => {
            let skip = |number| Skip {
                number,
                reason: e.about_list(number),
            };
            return Decision {
                tickets: Vec::new(),
                skips: missing.iter().copied().map(skip).collect(),
            };
        }
    };
    let cut_short = open.len() >= OPEN_LIMIT;
    let records: BTreeMap<u64, Result<Record, String>> =
        crate::guards::candidates(missing, &open, cut_short)
            .into_iter()
            .map(|n| (n, record(gh, project, n).map_err(|e| e.about_record(n))))
            .collect();
    crate::guards::decide(missing, &open, cut_short, &records)
}

/// Why `gh` gave no answer: it failed, saying this, or answered with what couldn't be read.
enum GhError {
    Failed(String),
    Unreadable(String),
}

impl GhError {
    /// The reason issue `n` is skipped when the open list is this.
    fn about_list(&self, n: u64) -> String {
        match self {
            Self::Failed(e) => format!(
                "couldn't list the open issues to check #{n}: {}",
                first_line(e)
            ),
            Self::Unreadable(e) => {
                format!(
                    "couldn't read gh's open issue list to check #{n}: {}",
                    first_line(e)
                )
            }
        }
    }

    /// The reason issue `n` is skipped when its REST record is this.
    fn about_record(&self, n: u64) -> String {
        match self {
            Self::Failed(e) => format!("couldn't look up #{n} with gh api: {}", first_line(e)),
            Self::Unreadable(e) => format!("couldn't read gh's record of #{n}: {}", first_line(e)),
        }
    }
}

/// Every open issue, falling back to the fields an older `gh` knows.
fn list_open(gh: &Path, project: &Path) -> Result<Vec<OpenIssue>, GhError> {
    let json = match run_gh(gh, project, &open_args(OPEN_FIELDS)) {
        Err(e) if e.contains("Unknown JSON field") => {
            run_gh(gh, project, &open_args(OLD_OPEN_FIELDS))
        }
        listed => listed,
    }
    .map_err(GhError::Failed)?;
    parse_open(&json).map_err(GhError::Unreadable)
}

/// `gh issue list --json` output, with [`OPEN_FIELDS`] or [`OLD_OPEN_FIELDS`].
fn parse_open(json: &str) -> Result<Vec<OpenIssue>, String> {
    #[derive(Deserialize)]
    struct Number {
        number: u64,
    }
    #[derive(Deserialize)]
    struct Label {
        name: String,
    }
    #[derive(Deserialize)]
    struct Issue {
        number: u64,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        labels: Vec<Label>,
        #[serde(default)]
        parent: Option<Number>,
    }
    let issues: Vec<Issue> = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(issues
        .into_iter()
        .map(|i| OpenIssue {
            number: i.number,
            title: i.title,
            body: i.body,
            labels: i.labels.into_iter().map(|l| l.name).collect(),
            parent: i.parent.map(|p| p.number),
        })
        .collect())
}

/// Issue `n`'s REST record. `gh issue list` has no sub-issue or blocker counts, and `gh
/// issue view` on `gh` 2.89 has no sub-issue summary, so it comes from the REST API.
fn record(gh: &Path, project: &Path, n: u64) -> Result<Record, GhError> {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{n}");
    let json = run_gh(gh, project, &["api".into(), path]).map_err(GhError::Failed)?;
    parse_record(&json).map_err(GhError::Unreadable)
}

/// `gh api repos/…/issues/<n>` output.
fn parse_record(json: &str) -> Result<Record, String> {
    #[derive(Deserialize)]
    struct SubIssues {
        total: u64,
    }
    #[derive(Deserialize)]
    struct Dependencies {
        blocked_by: u64,
    }
    #[derive(Deserialize)]
    struct Rest {
        #[serde(default)]
        pull_request: Option<serde_json::Value>,
        #[serde(default)]
        sub_issues_summary: Option<SubIssues>,
        #[serde(default)]
        issue_dependencies_summary: Option<Dependencies>,
    }
    let rest: Rest = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(Record {
        pull_request: rest.pull_request.is_some(),
        sub_issues: rest.sub_issues_summary.map(|s| s.total),
        blocked_by: rest.issue_dependencies_summary.map(|d| d.blocked_by),
    })
}

/// Lists the open `ready-for-agent` issues of the repo in `project`. An error carries
/// `gh`'s own message (not installed, not logged in, not a GitHub repo, …).
pub fn list_ready(gh: &Path, project: &Path) -> Result<Vec<Ticket>, String> {
    let mut listed = run_gh(gh, project, &gh_args(FIELDS));
    for fields in OLDER_FIELDS {
        if listed.as_ref().is_err_and(|e| lacks_field(e)) {
            listed = run_gh(gh, project, &gh_args(fields));
        }
    }
    parse_list(&listed?)
}

/// Whether `gh` failed over a field that it, or the GitHub server it asked, is too old for.
fn lacks_field(error: &str) -> bool {
    ["Unknown JSON field", "doesn't exist on type"]
        .iter()
        .any(|m| error.contains(m))
}

/// What `gh` printed for `args`, or its message when it failed.
fn run_gh(gh: &Path, project: &Path, args: &[String]) -> Result<String, String> {
    let out = Command::new(gh)
        .args(args)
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
            format!("gh {} failed ({})", args[..2].join(" "), out.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `gh issue list --json` output, with [`FIELDS`] or one of the [`OLDER_FIELDS`].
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
        #[serde(default)]
        url: String,
        #[serde(default, rename = "blockedBy")]
        blocked_by: Option<Blockers>,
    }
    let issues: Vec<Issue> =
        serde_json::from_str(json).map_err(|e| format!("couldn't read gh's issue list: {e}"))?;
    Ok(issues
        .into_iter()
        .map(|i| Ticket {
            number: i.number,
            title: i.title,
            parents: parents_of(i.parent.map(|p| p.number), &i.body),
            unlabelled: false,
            open_blockers: i.blocked_by.map(|b| open_blockers(&i.url, &b.nodes)),
            local: None,
        })
        .collect())
}

/// An issue's `blockedBy` in `gh`'s JSON: closed blockers are in it too. `gh` asks for 50,
/// the most GitHub lets an issue have.
#[derive(Deserialize)]
struct Blockers {
    nodes: Vec<Blocker>,
}

#[derive(Deserialize)]
struct Blocker {
    number: u64,
    state: String,
    url: String,
}

/// The open ones of the `blockers` of the issue at `url`.
fn open_blockers(url: &str, blockers: &[Blocker]) -> OpenBlockers {
    let repo = |url: &str| url.rsplit_once("/issues/").map(|(r, _)| r.to_lowercase());
    let open = blockers.iter().filter(|b| b.state != "CLOSED");
    let (here, elsewhere): (Vec<&Blocker>, Vec<&Blocker>) =
        open.partition(|b| repo(&b.url) == repo(url));
    OpenBlockers {
        here: here.iter().map(|b| b.number).collect(),
        elsewhere: elsewhere.len(),
    }
}

/// Lists tickets off the UI thread, from the forge or from files.
pub struct Lister {
    tools: Tools,
    project: PathBuf,
    tx: mpsc::Sender<(String, Result<TicketList, String>)>,
    rx: mpsc::Receiver<(String, Result<TicketList, String>)>,
}

impl Lister {
    pub fn new(tools: Tools, project: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tools,
            project,
            tx,
            rx,
        }
    }

    /// Starts listing the issues on `forge`, with what became of the `named` ones no ready
    /// ticket covers; the answer comes back from [`Lister::poll`] with `tag`.
    pub fn request(&self, tag: String, forge: Forge, named: BTreeSet<u64>) {
        let (tools, project, tx) = (self.tools.clone(), self.project.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((tag, list_issues(&tools, forge, &project, &named)));
        });
    }

    /// Starts listing the ticket files `query` is about, as [`Lister::request`] does issues.
    pub fn request_local(&self, tag: String, query: crate::plans::Query) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((tag, crate::plans::list_kept(&query)));
        });
    }

    /// The lists that came back since the last call.
    pub fn poll(&self) -> Vec<(String, Result<TicketList, String>)> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;
    use std::time::{Duration, Instant};

    /// A stand-in for `gh` that records its arguments and folder, then runs `body`.
    pub(crate) fn fake_gh(dir: &Path, body: &str) -> PathBuf {
        fake_cli(dir, "gh", body)
    }

    /// A stand-in for the program `name`, as [`fake_gh`] is for `gh`.
    pub(crate) fn fake_cli(dir: &Path, name: &str, body: &str) -> PathBuf {
        let bin = dir.join(format!("fake-{name}"));
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             {{ printf 'cwd=%s\\n' \"$(pwd)\"; for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; }} > \"$(dirname \"$0\")/{name}.log\"\n{body}\n"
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
                    unlabelled: false,
                    open_blockers: None,
                    local: None,
                },
                Ticket {
                    number: 9,
                    title: "Fix login".into(),
                    parents: vec![],
                    unlabelled: false,
                    open_blockers: None,
                    local: None,
                },
            ]
        );
        let log = fs::read_to_string(dir.join("gh.log")).unwrap();
        let args: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("arg=")).collect();
        assert_eq!(
            args,
            gh_args(FIELDS)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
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
    fn a_ready_tickets_open_blockers_come_with_the_list() {
        let blockers = |issue: &str| {
            parse_list(&format!("[{issue}]")).unwrap()[0]
                .open_blockers
                .clone()
        };
        let blocked_by = |nodes: &str| {
            blockers(&format!(
                r#"{{"number":1,"title":"T","url":"https://github.com/o/r/issues/1","blockedBy":{{"nodes":[{nodes}],"totalCount":1}}}}"#
            ))
        };
        let of = |here: &[u64], elsewhere| {
            Some(OpenBlockers {
                here: here.to_vec(),
                elsewhere,
            })
        };
        let node = |n: u64, state: &str, repo: &str| {
            format!(
                r#"{{"number":{n},"state":"{state}","url":"https://github.com/{repo}/issues/{n}"}}"#
            )
        };
        assert_eq!(blocked_by(""), of(&[], 0));
        assert_eq!(blocked_by(&node(5, "OPEN", "o/r")), of(&[5], 0));
        assert_eq!(blocked_by(&node(5, "CLOSED", "o/r")), of(&[], 0));
        // Another repository's #5 isn't this one's.
        assert_eq!(blocked_by(&node(5, "OPEN", "o/other")), of(&[], 1));
        assert_eq!(blockers(r#"{"number":1,"title":"T"}"#), None);
    }

    #[test]
    fn a_gh_or_server_too_old_for_blockers_still_gives_parents() {
        for error in [
            r#"Unknown JSON field: "blockedBy""#,
            "GraphQL: Field 'blockedBy' doesn't exist on type 'Issue'",
        ] {
            let dir = temp_dir("no-blockers");
            let ready = format!(
                r##"case "$*" in *blockedBy*) echo "{}" >&2; exit 1;; esac
echo '[{{"number":12,"title":"T","parent":{{"number":7}}}}]'"##,
                error.replace('"', r#"\""#)
            );
            let gh = recording_gh(&dir, &ready, "exit 1", "exit 1");
            let tickets = list_ready(&gh, &dir).unwrap();
            assert_eq!(tickets[0].parents, [7], "{error}");
            assert_eq!(tickets[0].open_blockers, None, "{error}");
            assert_eq!(calls(&dir).len(), 2, "{error}");
            let _ = fs::remove_dir_all(&dir);
        }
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

    /// A stand-in `gh` that records every call in `calls.log` and answers the ready list
    /// with `ready`, the open list with `open`, and `gh api` with `api`: each a shell command.
    fn recording_gh(dir: &Path, ready: &str, open: &str, api: &str) -> PathBuf {
        fake_gh(
            dir,
            &format!(
                r#"echo "$*" >> "$(dirname "$0")/calls.log"
case "$*" in
  *--label*) {ready};;
  "issue list"*) {open};;
  api*) {api};;
esac"#
            ),
        )
    }

    fn calls(dir: &Path) -> Vec<String> {
        let log = fs::read_to_string(dir.join("calls.log")).unwrap_or_default();
        log.lines().map(String::from).collect()
    }

    fn named(issues: &[u64]) -> BTreeSet<u64> {
        issues.iter().copied().collect()
    }

    fn reasons(list: &TicketList) -> Vec<(u64, &str)> {
        list.skips
            .iter()
            .map(|s| (s.number, s.reason.as_str()))
            .collect()
    }

    const READY_12: &str = r#"echo '[{"number":12,"title":"T","body":"Part of #7"}]'"#;
    // `printf`, as the `echo` of some `sh` turns the body's `\n` into a line break.
    const OPEN_5: &str = r###"printf '%s' '[{"number":5,"title":"Fix login","body":"## Parent\n\n#2","labels":[{"name":"needs-triage"}]}]'"###;
    const CLEAN_RECORD: &str = r#"echo '{"number":5,"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}'"#;

    #[test]
    fn covered_or_no_named_issues_make_no_extra_calls() {
        let dir = temp_dir("covered");
        let gh = recording_gh(&dir, READY_12, "exit 1", "exit 1");
        let ready = list_ready(&gh, &dir).unwrap();
        for issues in [&[][..], &[12], &[7], &[7, 12]] {
            let _ = fs::remove_file(dir.join("calls.log"));
            let list = list_tickets(&gh, &dir, &named(issues)).unwrap();
            assert_eq!(list.tickets, ready, "{issues:?}");
            assert!(list.skips.is_empty(), "{issues:?}");
            assert_eq!(calls(&dir), [gh_args(FIELDS).join(" ")], "{issues:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_named_issue_is_looked_up_and_may_become_an_unlabelled_ticket() {
        let dir = temp_dir("missing");
        let gh = recording_gh(&dir, READY_12, OPEN_5, CLEAN_RECORD);
        let list = list_tickets(&gh, &dir, &named(&[5, 12])).unwrap();
        assert_eq!(list.tickets[0].number, 12);
        assert_eq!(
            list.tickets[1],
            Ticket {
                number: 5,
                title: "Fix login".into(),
                parents: vec![2],
                unlabelled: true,
                open_blockers: Some(OpenBlockers::default()),
                local: None,
            }
        );
        assert!(list.skips.is_empty());
        assert_eq!(
            calls(&dir)[1..],
            [
                "issue list --state open --json number,title,body,labels,parent --limit 1000",
                "api repos/{owner}/{repo}/issues/5",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_list_from_a_gh_too_old_to_know_parents_uses_the_text() {
        let dir = temp_dir("old-open");
        let open = r#"case "$*" in *parent*) echo 'Unknown JSON field: "parent"' >&2; exit 1;; esac
echo '[{"number":5,"title":"Spec","labels":[]},{"number":8,"title":"Child","body":"Part of #5","labels":[]}]'"#;
        let gh = recording_gh(&dir, "echo '[]'", open, CLEAN_RECORD);
        let list = list_tickets(&gh, &dir, &named(&[5])).unwrap();
        assert_eq!(
            reasons(&list),
            [(5, "#5 has open sub-issues, none labelled ready-for-agent")]
        );
        assert_eq!(
            calls(&dir)[2],
            "issue list --state open --json number,title,body,labels --limit 1000"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The reasons #5 is skipped when `gh` answers the open list with `open` and #5's REST
    /// record with `record`, both JSON.
    fn skips_of_5(name: &str, open: &str, record: &str) -> Vec<(u64, String)> {
        let dir = temp_dir(name);
        let answer = |json: &str| format!("printf '%s' '{json}'");
        let gh = recording_gh(&dir, "echo '[]'", &answer(open), &answer(record));
        let list = list_tickets(&gh, &dir, &named(&[5])).unwrap();
        let _ = fs::remove_dir_all(&dir);
        list.skips
            .into_iter()
            .map(|s| (s.number, s.reason))
            .collect()
    }

    const OPEN_5_BARE: &str = r#"[{"number":5,"title":"T","labels":[],"parent":null}]"#;
    const CLEAN: &str =
        r#"{"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}"#;

    #[test]
    fn the_open_list_gives_each_issue_its_labels_and_native_parent() {
        let cases = [
            (OPEN_5_BARE, None),
            (
                r#"[{"number":5,"title":"T","labels":[{"name":"bug"},{"name":"Wontfix"}]}]"#,
                Some("#5 is labelled wontfix"),
            ),
            (
                r#"[{"number":5,"title":"T","labels":[{"name":"ready-for-agent"}]}]"#,
                Some("#5 is labelled ready-for-agent but wasn't in the ready list; try again"),
            ),
            (
                r#"[{"number":5,"title":"T","labels":[]},{"number":8,"title":"C","labels":[],"parent":{"number":5}}]"#,
                Some("#5 has open sub-issues, none labelled ready-for-agent"),
            ),
        ];
        for (open, why) in cases {
            let want: Vec<(u64, String)> = why.map(|w| (5, w.to_string())).into_iter().collect();
            assert_eq!(skips_of_5("open-fields", open, CLEAN), want, "{open}");
        }
    }

    #[test]
    fn the_rest_record_gives_pull_request_sub_issue_and_blocker_facts() {
        let cases = [
            (CLEAN, None),
            (
                r#"{"pull_request":null,"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}"#,
                None,
            ),
            (
                r#"{"pull_request":{"url":"u"},"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}"#,
                Some("#5 is a pull request"),
            ),
            (
                r#"{"sub_issues_summary":{"total":3},"issue_dependencies_summary":{"blocked_by":0}}"#,
                Some("#5 has or had sub-issues (3 total)"),
            ),
            (
                r#"{"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":2}}"#,
                Some("#5 is blocked by 2 open issues"),
            ),
            (
                r#"{"issue_dependencies_summary":{"blocked_by":0}}"#,
                Some("couldn't tell whether #5 has sub-issues"),
            ),
            (
                r#"{"sub_issues_summary":null,"issue_dependencies_summary":{"blocked_by":0}}"#,
                Some("couldn't tell whether #5 has sub-issues"),
            ),
            (
                r#"{"sub_issues_summary":{"total":0}}"#,
                Some("couldn't tell whether #5 is blocked"),
            ),
            (
                r#"{"sub_issues_summary":{"total":0},"issue_dependencies_summary":null}"#,
                Some("couldn't tell whether #5 is blocked"),
            ),
        ];
        for (record, why) in cases {
            let want: Vec<(u64, String)> = why.map(|w| (5, w.to_string())).into_iter().collect();
            assert_eq!(
                skips_of_5("record-fields", OPEN_5_BARE, record),
                want,
                "{record}"
            );
        }
    }

    #[test]
    fn a_cut_short_open_list_looks_nothing_up() {
        let dir = temp_dir("cut-short");
        let issues: Vec<String> = (1..=1000)
            .map(|n| format!(r#"{{"number":{n},"title":"T","labels":[]}}"#))
            .collect();
        fs::write(dir.join("open.json"), format!("[{}]", issues.join(","))).unwrap();
        let open = r#"cat "$(dirname "$0")/open.json""#;
        let gh = recording_gh(&dir, "echo '[]'", open, CLEAN_RECORD);
        let list = list_tickets(&gh, &dir, &named(&[5])).unwrap();
        assert_eq!(
            reasons(&list),
            [(
                5,
                "couldn't check #5: couldn't see every open issue (1000 or more)"
            )]
        );
        assert!(
            !calls(&dir).iter().any(|c| c.starts_with("api")),
            "{:?}",
            calls(&dir)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_or_unreadable_answer_skips_only_the_issues_it_concerns() {
        let dir = temp_dir("failures");
        let failed = "echo 'HTTP 502: Bad Gateway' >&2; echo 'try later' >&2; exit 1";
        let cases = [
            (
                failed,
                CLEAN_RECORD,
                "couldn't list the open issues to check #5: HTTP 502: Bad Gateway",
            ),
            (
                "echo 'not json'",
                CLEAN_RECORD,
                "couldn't read gh's open issue list to check #5: expected ident at line 1 column 2",
            ),
            (
                OPEN_5,
                failed,
                "couldn't look up #5 with gh api: HTTP 502: Bad Gateway",
            ),
            (
                OPEN_5,
                "echo 'not json'",
                "couldn't read gh's record of #5: expected ident at line 1 column 2",
            ),
        ];
        for (open, api, why) in cases {
            let gh = recording_gh(&dir, READY_12, open, api);
            let list = list_tickets(&gh, &dir, &named(&[5, 7])).unwrap();
            assert_eq!(reasons(&list), [(5, why)]);
            assert_eq!(
                list.tickets.len(),
                1,
                "the ready ticket for #7 is still listed"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lister_answers_with_the_requests_tag() {
        let dir = temp_dir("lister");
        let gh = fake_gh(&dir, r#"echo '[{"number":3,"title":"T"}]'"#);
        let tools = Tools {
            git: "/no/git".into(),
            gh,
            glab: "/no/glab".into(),
        };
        let lister = Lister::new(tools, dir.clone());
        lister.request("pipeline:1:4".into(), Forge::Github, BTreeSet::new());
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
        assert_eq!(answers[0].1.as_ref().unwrap().tickets[0].number, 3);
        let _ = fs::remove_dir_all(&dir);
    }
}
