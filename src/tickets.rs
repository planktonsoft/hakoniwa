//! Lists the tickets a `per_ticket` pipeline stage works through (#33): the project's open
//! GitHub issues labelled `ready-for-agent`, and named issues that could be worked without
//! the label (#166), through `gh`.
//!
//! The app core never runs `gh`. It asks for a list with
//! [`crate::app::TicketAction::List`]; the shell calls [`Lister::request`], and hands
//! each answer back with [`crate::app::App::apply_ticket_list`].

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use serde::Deserialize;

use crate::issues::parents_in;
use std::collections::BTreeSet;

use crate::pipeline::{Skip, Ticket, TicketList, choose_tickets, without_tickets};
use crate::workable::{OpenIssue, OpenList, Record, decide, to_look_up};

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
    let list = |fields| run_gh(gh, project, &gh_args(fields));
    parse_list(&with_old_fields(list, FIELDS, OLD_FIELDS)?)
}

/// `list` with `fields`, or with `old` on a `gh` that doesn't know some of them.
fn with_old_fields<'a>(
    list: impl Fn(&'a str) -> Result<String, String>,
    fields: &'a str,
    old: &'a str,
) -> Result<String, String> {
    match list(fields) {
        Err(e) if e.contains("Unknown JSON field") => list(old),
        listed => listed,
    }
}

/// Lists the ready tickets, plus each of the `named` issues that has no ready ticket of its
/// own, neither itself nor a child: as an unlabelled ticket when it could be worked on its
/// own, else with why not. Only such an issue costs extra calls, and a failed one refuses
/// only the issues it concerns.
pub fn list_tickets(
    gh: &Path,
    project: &Path,
    named: &BTreeSet<u64>,
) -> Result<TicketList, String> {
    let mut tickets = list_ready(gh, project)?;
    let missing = without_tickets(named, &choose_tickets(tickets.clone(), named));
    if missing.is_empty() {
        return Ok(tickets.into());
    }
    let (unlabelled, skips) = look_into(gh, project, &missing);
    tickets.extend(unlabelled);
    Ok(TicketList { tickets, skips })
}

/// Each `missing` named issue as an unlabelled ticket, or why it can't be worked.
fn look_into(gh: &Path, project: &Path, missing: &[u64]) -> (Vec<Ticket>, Vec<Skip>) {
    let open = list_open(gh, project);
    let look_up = |n: u64| (n, look_up(gh, project, n));
    let records = to_look_up(missing, &open)
        .into_iter()
        .map(look_up)
        .collect();
    let mut unlabelled = Vec::new();
    let mut skips = Vec::new();
    for decided in decide(missing, &open, &records) {
        match decided {
            Ok(ticket) => unlabelled.push(Ticket {
                unlabelled: true,
                ..ticket
            }),
            Err(skip) => skips.push(skip),
        }
    }
    (unlabelled, skips)
}

/// What to ask `gh` about every open issue, and the same for a `gh` older than sub-issues.
const OPEN_FIELDS: &str = "number,title,body,labels,parent";
const OLD_OPEN_FIELDS: &str = "number,title,body,labels";
/// How many open issues to list; a list this long may lack some.
const OPEN_LIMIT: usize = 1000;

/// Every open issue of the repo, whatever its labels. `gh issue list` gives no pull requests.
fn list_open(gh: &Path, project: &Path) -> Result<OpenList, String> {
    let limit = OPEN_LIMIT.to_string();
    let list = |fields| {
        let args = ["issue", "list", "--state", "open", "--json", fields];
        run_gh(gh, project, &[&args[..], &["--limit", &limit]].concat())
    };
    parse_open(&with_old_fields(list, OPEN_FIELDS, OLD_OPEN_FIELDS)?)
}

/// `gh issue list --json` output, with [`OPEN_FIELDS`] or [`OLD_OPEN_FIELDS`].
fn parse_open(json: &str) -> Result<OpenList, String> {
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
    let issues: Vec<Issue> = serde_json::from_str(json)
        .map_err(|e| format!("couldn't read gh's list of open issues: {e}"))?;
    let open = |i: Issue| OpenIssue {
        number: i.number,
        title: i.title,
        body: i.body,
        labels: i.labels.into_iter().map(|l| l.name).collect(),
        parent: i.parent.map(|p| p.number),
    };
    Ok(OpenList {
        cut_short: issues.len() >= OPEN_LIMIT,
        issues: issues.into_iter().map(open).collect(),
    })
}

/// Issue `n`'s REST record: unlike the issue list, it has sub-issue and blocker counts.
fn look_up(gh: &Path, project: &Path, n: u64) -> Result<Record, String> {
    let path = format!("repos/{{owner}}/{{repo}}/issues/{n}");
    let json = run_gh(gh, project, &["api", &path])?;
    parse_record(&json).map_err(|e| format!("couldn't read gh's issue #{n}: {e}"))
}

fn parse_record(json: &str) -> Result<Record, serde_json::Error> {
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
        pull_request: Option<serde::de::IgnoredAny>,
        #[serde(default)]
        sub_issues_summary: Option<SubIssues>,
        #[serde(default)]
        issue_dependencies_summary: Option<Dependencies>,
    }
    let rest: Rest = serde_json::from_str(json)?;
    Ok(Record {
        pull_request: rest.pull_request.is_some(),
        sub_issues: rest.sub_issues_summary.map(|s| s.total),
        blocked_by: rest.issue_dependencies_summary.map(|d| d.blocked_by),
    })
}

/// An issue as `gh` names another: `{"number": 67}`.
#[derive(Deserialize)]
struct Number {
    number: u64,
}

/// What `gh` printed for `args`, or what went wrong.
fn run_gh(gh: &Path, project: &Path, args: &[&str]) -> Result<String, String> {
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

/// `gh issue list --json` output, with [`FIELDS`] or [`OLD_FIELDS`].
fn parse_list(json: &str) -> Result<Vec<Ticket>, String> {
    #[derive(Deserialize)]
    struct Issue {
        number: u64,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        parent: Option<Number>,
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
            unlabelled: false,
        })
        .collect())
}

/// Lists tickets off the UI thread.
pub struct Lister {
    gh: PathBuf,
    project: PathBuf,
    tx: mpsc::Sender<(String, Result<TicketList, String>)>,
    rx: mpsc::Receiver<(String, Result<TicketList, String>)>,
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
    pub fn request(&self, tag: String, named: BTreeSet<u64>) {
        let (gh, project, tx) = (self.gh.clone(), self.project.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((tag, list_tickets(&gh, &project, &named)));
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
                    unlabelled: false,
                },
                Ticket {
                    number: 9,
                    title: "Fix login".into(),
                    parents: vec![],
                    unlabelled: false,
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

    /// A stand-in `gh` that logs every call to `calls.log` and answers: the ready list with
    /// `ready`, the open list with `open`, and the REST lookup of each issue with `record`.
    /// An answer of `fail` fails that call.
    fn stand_in_gh(dir: &Path, ready: &str, open: &str, record: &str) -> PathBuf {
        let answer = |json: &str| {
            if json == "fail" {
                "echo 'HTTP 502: Bad Gateway' >&2; exit 1".to_string()
            } else {
                format!("echo '{json}'")
            }
        };
        fake_gh(
            dir,
            &format!(
                r#"echo "$*" >> "$(dirname "$0")/calls.log"
case "$*" in
  *--label*) {};;
  "issue list"*) {};;
  "api repos/{{owner}}/{{repo}}/issues/"*) {};;
esac"#,
                answer(ready),
                answer(open),
                answer(record)
            ),
        )
    }

    fn calls(dir: &Path) -> Vec<String> {
        let log = fs::read_to_string(dir.join("calls.log")).unwrap_or_default();
        log.lines().map(String::from).collect()
    }

    const READY_CALL: &str = "issue list --state open --label ready-for-agent --json number,title,body,parent --limit 200";
    const OPEN_CALL: &str =
        "issue list --state open --json number,title,body,labels,parent --limit 1000";
    /// A standalone issue's REST record, as GitHub sends it.
    const STANDALONE: &str = r#"{"sub_issues_summary":{"total":0,"completed":0},"issue_dependencies_summary":{"blocked_by":0,"total_blocked_by":0}}"#;

    fn named(issues: &[u64]) -> BTreeSet<u64> {
        issues.iter().copied().collect()
    }

    fn reasons(list: &TicketList) -> Vec<&str> {
        list.skips.iter().map(|s| s.reason.as_str()).collect()
    }

    #[test]
    fn named_issues_with_ready_tickets_make_no_extra_calls() {
        let dir = temp_dir("covered");
        let ready = r#"[{"number":9,"title":"A"},{"number":12,"title":"B","body":"Part of #67"}]"#;
        let gh = stand_in_gh(&dir, ready, "fail", "fail");
        for issues in [&[][..], &[9], &[67], &[9, 67]] {
            let _ = fs::remove_file(dir.join("calls.log"));
            let list = list_tickets(&gh, &dir, &named(issues)).unwrap();
            assert_eq!(list.tickets.len(), 2, "{issues:?}");
            assert!(list.skips.is_empty(), "{issues:?}");
            assert_eq!(calls(&dir), [READY_CALL], "{issues:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_named_issue_without_a_ready_ticket_is_looked_up_and_offered_or_refused() {
        let dir = temp_dir("lookup");
        let ready = r#"[{"number":9,"title":"A"}]"#;
        let open = r#"[{"number":9,"title":"A","labels":[{"name":"ready-for-agent"}]},{"number":42,"title":"Fix the login","body":"","labels":[{"name":"needs-triage"}]},{"number":43,"title":"T","labels":[{"name":"wontfix"}]}]"#;
        let gh = stand_in_gh(&dir, ready, open, STANDALONE);
        let list = list_tickets(&gh, &dir, &named(&[9, 42, 43, 44])).unwrap();
        let tickets: Vec<_> = list
            .tickets
            .iter()
            .map(|t| (t.number, t.unlabelled))
            .collect();
        assert_eq!(
            tickets,
            [(9, false), (42, true)],
            "#42 only lacks the label"
        );
        assert_eq!(list.tickets[1].title, "Fix the login");
        assert_eq!(
            list.skips,
            [
                Skip {
                    number: 43,
                    reason: "#43 is labelled wontfix".into()
                },
                Skip {
                    number: 44,
                    reason: "#44 is closed, a pull request, or not found".into()
                },
            ]
        );
        // Only the issue the open list doesn't refuse is looked up.
        assert_eq!(
            calls(&dir),
            [READY_CALL, OPEN_CALL, "api repos/{owner}/{repo}/issues/42"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_spec_is_refused_for_having_had_sub_issues() {
        let dir = temp_dir("spec");
        let open = r#"[{"number":143,"title":"Spec","labels":[]}]"#;
        let record = r#"{"sub_issues_summary":{"total":4,"completed":4},"issue_dependencies_summary":{"blocked_by":0}}"#;
        let gh = stand_in_gh(&dir, "[]", open, record);
        let list = list_tickets(&gh, &dir, &named(&[143])).unwrap();
        assert_eq!(reasons(&list), ["#143 has or had sub-issues (4 total)"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pull_request_or_a_record_without_summaries_is_refused() {
        let dir = temp_dir("record");
        let open = r#"[{"number":5,"title":"T","labels":[]}]"#;
        let pr = r#"{"pull_request":{"url":"u"},"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}"#;
        for (record, reason) in [
            (pr, "#5 is a pull request"),
            (
                r#"{"issue_dependencies_summary":{"blocked_by":0}}"#,
                "couldn't tell whether #5 has sub-issues",
            ),
            (
                r#"{"sub_issues_summary":{"total":0}}"#,
                "couldn't tell whether #5 is blocked",
            ),
            (
                r#"{"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":2}}"#,
                "#5 is blocked by 2 open issues",
            ),
            ("fail", "couldn't look up #5: HTTP 502: Bad Gateway"),
            (
                "not json",
                "couldn't look up #5: couldn't read gh's issue #5",
            ),
        ] {
            let gh = stand_in_gh(&dir, "[]", open, record);
            let list = list_tickets(&gh, &dir, &named(&[5])).unwrap();
            let got = reasons(&list);
            assert!(got.len() == 1 && got[0].starts_with(reason), "{got:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_open_list_refuses_only_the_issues_it_concerns() {
        let dir = temp_dir("open-fails");
        let gh = stand_in_gh(&dir, r#"[{"number":9,"title":"A"}]"#, "fail", "fail");
        let list = list_tickets(&gh, &dir, &named(&[9, 42])).unwrap();
        assert_eq!(list.tickets.len(), 1);
        assert_eq!(
            reasons(&list),
            ["couldn't list the open issues to check #42: HTTP 502: Bad Gateway"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_list_at_its_limit_refuses() {
        let dir = temp_dir("limit");
        let gh = fake_gh(
            &dir,
            r#"case "$*" in
  *--label*) echo '[]';;
  "issue list"*) seq 1 1000 | awk 'BEGIN{printf "["} NR>1{printf ","} {printf "{\"number\":%d,\"title\":\"T\",\"labels\":[]}", $1} END{print "]"}';;
  *) echo '{"sub_issues_summary":{"total":0},"issue_dependencies_summary":{"blocked_by":0}}';;
esac"#,
        );
        let list = list_tickets(&gh, &dir, &named(&[42])).unwrap();
        assert_eq!(
            reasons(&list),
            ["couldn't check #42: couldn't see every open issue (1000 or more)"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_gh_too_old_to_know_parents_still_finds_open_children_by_their_text() {
        let dir = temp_dir("old-open");
        let gh = fake_gh(
            &dir,
            r###"case "$*" in *parent*) echo 'Unknown JSON field: "parent"' >&2; exit 1;; esac
case "$*" in
  *--label*) echo '[]';;
  "issue list --state open --json number,title,body,labels --limit 1000") printf '%s\n' '[{"number":150,"title":"Spec","labels":[]},{"number":151,"title":"T","body":"## Parent\n\n#150","labels":[]}]';;
esac"###,
        );
        let list = list_tickets(&gh, &dir, &named(&[150])).unwrap();
        assert_eq!(
            reasons(&list),
            ["#150 has open sub-issues, none labelled ready-for-agent"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lister_answers_with_the_requests_tag() {
        let dir = temp_dir("lister");
        let gh = fake_gh(&dir, r#"echo '[{"number":3,"title":"T"}]'"#);
        let lister = Lister::new(gh, dir.clone());
        lister.request("pipeline:1:4".into(), BTreeSet::new());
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
