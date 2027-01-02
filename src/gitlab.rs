//! Works with a project on GitLab through `glab`: what [`crate::tickets`] and [`crate::ship`] ask
//! of `gh` on GitHub.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::guards::Skip;
use crate::pipeline::{Ticket, choose_tickets, without_tickets};
use crate::ship::ShipRequest;
use crate::tickets::{READY_LABEL, TicketList};

/// Overrides the `glab` program Hakoniwa works a GitLab project with.
pub const GLAB_BIN_ENV: &str = "HAKONIWA_GLAB_BIN";

/// The `glab` to run: `HAKONIWA_GLAB_BIN`, else `glab` on the `PATH`.
pub fn glab_bin() -> PathBuf {
    crate::tickets::program(GLAB_BIN_ENV, "glab")
}

/// The most issues GitLab puts on one page, whatever is asked for.
const PER_PAGE: usize = 100;
/// How many pages are read before giving up. Far more than a backlog has, it stops a `glab`
/// that never runs out of them.
const MAX_PAGES: usize = 20;

/// The ticket list a stage is given: the ready issues, with a refusal of each `named` one that
/// none of them is or belongs to. Unlike on GitHub, that one is never looked up.
pub fn list_tickets(
    glab: &Path,
    project: &Path,
    named: &BTreeSet<u64>,
) -> Result<TicketList, String> {
    let tickets = list_ready(glab, project)?;
    let missing = without_tickets(named, &choose_tickets(tickets.clone(), named));
    Ok(TicketList {
        tickets,
        skips: missing.into_iter().map(refused).collect(),
        ..TicketList::default()
    })
}

/// The refusal of issue `number`, which has no ready ticket.
fn refused(number: u64) -> Skip {
    Skip {
        number,
        reason: format!(
            "#{number} isn't an open issue labelled {READY_LABEL} and no such issue is filed \
             under it: on GitLab, Hakoniwa works only labelled ones"
        ),
    }
}

/// Every open `ready-for-agent` issue of the project, once each. The list ends at an empty page,
/// not at a short one: GitLab leaves out of a page the issues you may not see. A list that goes
/// on past `MAX_PAGES` is an error: working part of a backlog would look like working all of it.
fn list_ready(glab: &Path, project: &Path) -> Result<Vec<Ticket>, String> {
    let mut tickets = Vec::new();
    // One page more than is worked, to see that nothing is on it.
    for page in 1..=MAX_PAGES + 1 {
        let found = list_page(glab, project, page)?;
        if found.is_empty() {
            return Ok(without_repeats(tickets));
        }
        tickets.extend(found);
    }
    Err(format!(
        "glab issue list still gave {READY_LABEL} issues after {MAX_PAGES} pages of {PER_PAGE}, \
         too many to work: take the label off some"
    ))
}

/// One page of the open `ready-for-agent` issues.
fn list_page(glab: &Path, project: &Path, page: usize) -> Result<Vec<Ticket>, String> {
    let (per_page, page) = (PER_PAGE.to_string(), page.to_string());
    // Open is the default. For this command `-F` isn't the JSON flag it is for `glab mr list`.
    let args = [
        "--label",
        READY_LABEL,
        "-O",
        "json",
        "--per-page",
        &per_page,
        "--page",
        &page,
    ];
    let json = run(glab, project, ["issue", "list"], &args)?;
    parse_issues(&json).map_err(|e| format!("couldn't read page {page} of glab's issue list: {e}"))
}

/// `glab issue list -O json` output.
fn parse_issues(json: &str) -> Result<Vec<Ticket>, serde_json::Error> {
    // An issue's epic is left out on purpose: epics are numbered per group, so its number would
    // be another issue's here.
    #[derive(Deserialize)]
    struct Issue {
        iid: u64,
        title: String,
        /// `null` for an issue without one.
        #[serde(default)]
        description: Option<String>,
    }
    let issues: Vec<Issue> = serde_json::from_str(json)?;
    Ok(issues
        .into_iter()
        .map(|i| Ticket {
            number: i.iid,
            title: i.title,
            parents: crate::issues::parents_in(i.description.as_deref().unwrap_or_default()),
            unlabelled: false,
            open_blockers: None,
            local: None,
        })
        .collect())
}

/// The first of each issue in `tickets`: one moves to the next page when a new issue comes
/// while they are read.
fn without_repeats(mut tickets: Vec<Ticket>) -> Vec<Ticket> {
    let mut seen = BTreeSet::new();
    tickets.retain(|t| seen.insert(t.number));
    tickets
}

/// The link to the branch's open merge request, or to a new one that says `body`.
pub fn merge_request(
    glab: &Path,
    dir: &Path,
    req: &ShipRequest,
    body: &str,
) -> Result<String, String> {
    let branch = &req.branch;
    // Open is the default, and there is no `--state`.
    let list = ["--source-branch", branch, "-F", "json"];
    let listed = run(glab, dir, ["mr", "list"], &list)?;
    let open = first_link(&listed)
        .map_err(|e| format!("couldn't read what glab mr list says about {branch}: {e}"))?;
    match open {
        Some(link) => Ok(link),
        None => create(glab, dir, req, body),
    }
}

/// The link to the first merge request in `glab mr list -F json`.
fn first_link(json: &str) -> Result<Option<String>, serde_json::Error> {
    #[derive(Deserialize)]
    struct MergeRequest {
        web_url: String,
    }
    let open: Vec<MergeRequest> = serde_json::from_str(json)?;
    Ok(open.into_iter().next().map(|mr| mr.web_url))
}

/// Opens a merge request that says `body`, and returns its link.
fn create(glab: &Path, dir: &Path, req: &ShipRequest, body: &str) -> Result<String, String> {
    let description = without_slash_commands(body);
    let args = [
        "--source-branch",
        &req.branch,
        "--target-branch",
        &req.base_branch,
        "--title",
        &req.title,
        "--description",
        // Cut last, as the escaping makes it longer.
        crate::ship::as_argument(&description),
        // GitLab moves the merge request stacked on this one only when the merge itself
        // deletes the branch.
        "--remove-source-branch",
        "--yes",
    ];
    let out = run(glab, dir, ["mr", "create"], &args)?;
    let link = out
        .lines()
        .last()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    link.map(str::to_string).ok_or_else(|| {
        format!(
            "glab mr create printed no link to the merge request from {}",
            req.branch
        )
    })
}

/// Takes `label` off `issue`.
pub fn remove_label(glab: &Path, dir: &Path, issue: &str, label: &str) -> Result<String, String> {
    run(glab, dir, ["issue", "update"], &[issue, "--unlabel", label])
}

/// What `glab <command> <args>` printed, trimmed, or an error with `glab`'s own message.
fn run(glab: &Path, dir: &Path, command: [&str; 2], args: &[&str]) -> Result<String, String> {
    let out = Command::new(glab)
        .args(command)
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => format!(
                "couldn't find '{}': install glab, the GitLab CLI, or set {GLAB_BIN_ENV}",
                glab.display()
            ),
            _ => format!("couldn't start glab ('{}'): {e}", glab.display()),
        })?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let why = if said.is_empty() {
        out.status.to_string()
    } else {
        said
    };
    Err(format!("glab {} failed: {why}", command.join(" ")))
}

/// `text` with a `\` before the `/` of every line that starts with one, after spaces or not:
/// GitLab runs such a line (`/merge`, `/approve`, `/close`) as a command of whoever opened the
/// merge request. It reads the same, except in a code block, where the `\` shows.
fn without_slash_commands(text: &str) -> String {
    text.split_inclusive(['\n', '\r']).map(escaped).collect()
}

/// `line` with a `\` before the `/` it starts with, if it does.
fn escaped(line: &str) -> String {
    let words = line.trim_start();
    let indent = &line[..line.len() - words.len()];
    let mark = if words.starts_with('/') { "\\" } else { "" };
    format!("{indent}{mark}{words}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{forge::Forge, ship::Afterwards};
    use std::fs;

    /// A stand-in for `glab` in `dir` that runs `first`, then knows only the flags of the real
    /// `glab mr list`, `mr create`, `issue list` and `issue update` (1.141.0), and no other
    /// command. It logs each call, keeps the merge requests it opens, and lists those that are
    /// open. Page `n` of the issues is what [`put_page`] wrote, or empty.
    pub(crate) fn fake_glab(dir: &Path, first: &str) -> PathBuf {
        let script = r#"
here="$(dirname "$0")"
printf '%s\n' "$*" >> "$here/glab-calls.log"
command="$1 $2"
[ $# -ge 2 ] && shift 2
case "$command" in
  'mr list')
    switches='--all -A --closed -c --draft -d --merged -M --not-draft'
    values='--assignee -a --author --group -g --jq --label -l --milestone -m --not-label
      --order -o --output -F --page -p --per-page -P --repo -R --reviewer -r --search --sort -S
      --source-branch -s --target-branch -t' ;;
  'mr create')
    switches='--allow-collaboration --auto-merge --copy-issue-labels --create-source-branch
      --draft --fill -f --fill-commit-body --no-editor --push --recover --remove-source-branch
      --signoff --squash-before-merge --web -w --wip --yes -y'
    values='--assignee -a --description -d --head -H --label -l --milestone -m --related-issue -i
      --repo -R --reviewer --source-branch -s --target-branch -b --template --title -t' ;;
  'issue list')
    switches='--all -A --closed -c --confidential -C'
    values='--assignee -a --author --created-after --created-before --epic -e --group -g --in
      --issue-type -t --iteration -i --jq --label -l --milestone -m --not-assignee --not-author
      --not-label --order --output -O --output-format -F --page -p --per-page -P --repo -R
      --search --sort -s --updated-after --updated-before' ;;
  'issue update')
    case "$1" in ''|*[!0-9]*) echo 'Accepts 1 arg(s), the issue' >&2; exit 1 ;; esac
    shift
    switches='--confidential -c --lock-discussion --public -p --remove-estimate
      --remove-time-spent --unassign --unlock-discussion'
    values='--assignee -a --attach --description -d --description-file --due-date --estimate
      --label -l --milestone -m --repo -R --spend --title -t --unlabel -u --weight -w' ;;
  *) echo "Unknown command: $command" >&2; exit 1 ;;
esac
has() { for known in $2; do [ "$known" = "$1" ] && return 0; done; return 1; }
source='' output='' body='' removes='' page=1
while [ $# -gt 0 ]; do
  if has "$1" "$switches"; then
    [ "$1" = --remove-source-branch ] && removes=yes
    shift
  elif has "$1" "$values"; then
    [ $# -ge 2 ] || { echo "Flag needs an argument: $1" >&2; exit 1; }
    case "$1" in
      --source-branch|-s) source="$2" ;;
      --output) output="$2" ;;
      -F) [ "$command" = 'issue list' ] || output="$2" ;;
      -O) output="$2" ;;
      --page) page="$2" ;;
      --description|-d) body="$2" ;;
    esac
    shift 2
  else
    echo "Unknown flag: $1" >&2; exit 1
  fi
done
case "$command" in
  'issue update') exit 0 ;;
  'issue list')
    if [ "$output" != json ]; then echo 'Showing issues'
    elif [ -e "$here/issues-$page.json" ]; then cat "$here/issues-$page.json"
    else echo '[]'; fi
    exit 0 ;;
esac
n="${source##*-}"
url="https://gitlab.example.org/o/r/-/merge_requests/$n"
if [ "$command" = 'mr list' ]; then
  if [ "$output" != json ]; then echo 'No open merge requests'
  elif [ -e "$here/open-$n" ]; then echo "[{\"iid\":$n,\"web_url\":\"$url\"}]"
  else echo '[]'; fi
else
  [ -e "$here/open-$n" ] && { echo 'Another open merge request already exists' >&2; exit 1; }
  [ "$removes" = yes ] || { echo 'the branch would stay' >&2; exit 1; }
  printf '%s' "$body" > "$here/open-$n"
  echo "Creating merge request for $source" >&2
  echo "$url"
fi"#;
        crate::tickets::tests::fake_cli(dir, "glab", &format!("{first}{script}"))
    }

    /// Has the [`fake_glab`] in `dir` answer page `page` of the issues with `json`.
    pub(crate) fn put_page(dir: &Path, page: usize, json: &str) {
        fs::write(dir.join(format!("issues-{page}.json")), json).unwrap();
    }

    /// Issues `numbers` as `glab issue list -O json` gives them.
    fn page(numbers: std::ops::RangeInclusive<u64>) -> String {
        let issue = |n| format!(r#"{{"iid":{n},"title":"T{n}","description":""}}"#);
        format!("[{}]", numbers.map(issue).collect::<Vec<_>>().join(","))
    }

    fn numbers(list: &TicketList) -> Vec<u64> {
        list.tickets.iter().map(|t| t.number).collect()
    }

    fn calls(dir: &Path) -> Vec<String> {
        let log = fs::read_to_string(dir.join("glab-calls.log")).unwrap();
        log.lines().map(String::from).collect()
    }

    #[test]
    fn every_page_of_ready_issues_is_listed_and_each_issue_once() {
        let dir = temp_dir("pages");
        let glab = fake_glab(&dir, "");
        put_page(&dir, 1, &page(1..=100));
        // Issue 100 moved to the next page, as a new one came while the first was read.
        put_page(&dir, 2, &page(100..=199));
        put_page(&dir, 3, &page(200..=201));
        let list = list_tickets(&glab, &dir, &BTreeSet::new()).unwrap();
        assert_eq!(numbers(&list), Vec::from_iter(1..=201));
        let call = |page: usize| {
            format!("issue list --label ready-for-agent -O json --per-page 100 --page {page}")
        };
        assert_eq!(calls(&dir), [call(1), call(2), call(3), call(4)]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_short_page_is_not_taken_for_the_last() {
        let dir = temp_dir("short-page");
        let glab = fake_glab(&dir, "");
        // GitLab left out an issue of the first page that you may not see.
        put_page(&dir, 1, &page(1..=99));
        put_page(&dir, 2, &page(150..=150));
        let list = list_tickets(&glab, &dir, &[150].into()).unwrap();
        assert_eq!(numbers(&list), Vec::from_iter((1..=99).chain([150])));
        assert_eq!(list.skips, []);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_list_that_reaches_the_page_limit_is_an_error_not_a_cut_off_list() {
        let dir = temp_dir("too-many");
        let glab = fake_glab(&dir, "");
        for n in 1..=20 {
            put_page(&dir, n as usize, &page(n * 100 - 99..=n * 100));
        }
        let list = list_tickets(&glab, &dir, &BTreeSet::new()).unwrap();
        assert_eq!(list.tickets.len(), 2000);
        put_page(&dir, 21, &page(2001..=2001));
        assert_eq!(
            list_tickets(&glab, &dir, &BTreeSet::new()).unwrap_err(),
            "glab issue list still gave ready-for-agent issues after 20 pages of 100, too many \
             to work: take the label off some"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_issue_may_have_no_description_and_its_epic_is_no_parent() {
        let dir = temp_dir("fields");
        let glab = fake_glab(&dir, "");
        put_page(
            &dir,
            1,
            r###"[{"iid":3,"title":"A","description":null,"epic_iid":7,"epic":{"iid":7}},
                {"iid":4,"title":"B","description":""},
                {"iid":5,"title":"C","description":"## Parent\n\nhttps://gitlab.com/g/r/-/work_items/2\n"},
                {"iid":6,"title":"D"}]"###,
        );
        let list = list_tickets(&glab, &dir, &BTreeSet::new()).unwrap();
        let ticket = |number, title: &str, parents: &[u64]| Ticket {
            number,
            title: title.into(),
            parents: parents.into(),
            unlabelled: false,
            open_blockers: None,
            local: None,
        };
        let listed = [
            ticket(3, "A", &[]),
            ticket(4, "B", &[]),
            ticket(5, "C", &[2]),
            ticket(6, "D", &[]),
        ];
        assert_eq!(list.tickets, listed);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_named_issue_that_no_ready_one_is_or_belongs_to_is_refused_without_a_look_up() {
        let dir = temp_dir("refused");
        let glab = fake_glab(&dir, "");
        put_page(
            &dir,
            1,
            r#"[{"iid":4,"title":"B","description":"Part of #2"}]"#,
        );
        let list = list_tickets(&glab, &dir, &[2, 4, 9].into()).unwrap();
        assert_eq!(numbers(&list), [4]);
        let reason = "#9 isn't an open issue labelled ready-for-agent and no such issue is \
                      filed under it: on GitLab, Hakoniwa works only labelled ones";
        assert_eq!(
            list.skips,
            [Skip {
                number: 9,
                reason: reason.into()
            }]
        );
        assert!(calls(&dir).iter().all(|c| c.starts_with("issue list ")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_listing_that_fails_names_glab() {
        let dir = temp_dir("unlisted");
        let error = |glab: &Path| list_tickets(glab, &dir, &BTreeSet::new()).unwrap_err();
        assert!(error(Path::new("/no/such/glab")).contains("install glab, the GitLab CLI"));
        let refused = fake_glab(&dir, "echo '401 Unauthorized' >&2; exit 1");
        assert_eq!(error(&refused), "glab issue list failed: 401 Unauthorized");
        let unread = error(&fake_glab(&dir, "echo '<html>'; exit 0"));
        let why = "couldn't read page 1 of glab's issue list: expected value";
        assert!(unread.starts_with(why), "{unread}");
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hakoniwa-gitlab-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request() -> ShipRequest {
        ShipRequest {
            forge: Forge::Gitlab,
            ticket: "ticket 2".into(),
            branch: "hakoniwa/plan-auth-2".into(),
            trailer: "Plan: auth ticket 2".into(),
            title: "Add retry".into(),
            why: None,
            body: String::new(),
            base_branch: "hakoniwa/plan-auth-1".into(),
            afterwards: Afterwards::KeepLabels,
        }
    }

    #[test]
    fn a_merge_request_is_opened_once_and_removes_its_branch_when_it_merges() {
        let dir = temp_dir("open");
        let glab = fake_glab(&dir, "");
        let open = || merge_request(&glab, &dir, &request(), "Done.\n/merge");
        let url = "https://gitlab.example.org/o/r/-/merge_requests/2";
        assert_eq!(open().as_deref(), Ok(url));
        assert_eq!(open().as_deref(), Ok(url), "the open one is found");
        let list = "mr list --source-branch hakoniwa/plan-auth-2 -F json";
        let create = "mr create --source-branch hakoniwa/plan-auth-2 --target-branch \
                      hakoniwa/plan-auth-1 --title Add retry --description Done.\n\\/merge \
                      --remove-source-branch --yes";
        assert_eq!(
            fs::read_to_string(dir.join("glab-calls.log")).unwrap(),
            format!("{list}\n{create}\n{list}\n")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_link_is_the_last_line_glab_prints_without_the_spaces_around_it() {
        let dir = temp_dir("indented");
        let said = "[ \"$2\" = create ] && { printf 'Opened:\\n  https://x.org/2 \\n'; exit 0; }";
        let link = merge_request(&fake_glab(&dir, said), &dir, &request(), "Done.");
        assert_eq!(link.as_deref(), Ok("https://x.org/2"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn no_command_in_a_result_a_review_or_a_ticket_reaches_gitlab() {
        use crate::pipeline::{LocalTicket, Ticket, TicketRun, pr_body};
        let mut run = TicketRun::new(Ticket {
            number: 2,
            title: "Add retry".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: Some(LocalTicket {
                feature: "auth".into(),
                file: "/p/.scratch/auth/issues/02-add-retry.md".into(),
                text: "/merge\n  /approve\n/close".into(),
                waits_for: String::new(),
            }),
        });
        run.result = Some("/close\nDone.\n\t/merge\n/approve".into());
        run.review.findings = vec![("Ren".into(), "/approve\n /close\n/merge".into())];
        let body = pr_body(
            Forge::Gitlab,
            &run,
            "auth",
            &crate::why::Reason::NotAsked,
            None,
        );
        let starts = |text: &str| {
            let lines = text.lines().map(str::trim_start);
            lines.filter(|l| l.starts_with('/')).count()
        };
        assert_eq!(starts(&body), 9);

        let dir = temp_dir("commands");
        merge_request(&fake_glab(&dir, ""), &dir, &request(), &body).unwrap();
        let description = fs::read_to_string(dir.join("open-2")).unwrap();
        assert_eq!(starts(&description), 0, "{description}");
        for command in ["merge", "approve", "close"] {
            let escaped = format!("\\/{command}");
            assert_eq!(description.matches(&escaped).count(), 3, "{description}");
        }
        assert_eq!(description.replace('\\', ""), body);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_fake_glab_refuses_what_the_real_one_doesnt_know() {
        let dir = temp_dir("strict");
        let glab = fake_glab(&dir, "");
        for args in [
            &["mr", "list", "--state", "open"][..],
            &["mr", "list", "--json", "url"],
            &["mr", "create", "--body", "x"],
            &["mr", "create", "--base", "main"],
            &["issue", "list", "--state", "opened"],
            &["issue", "list", "--json", "iid"],
            &["issue", "edit", "5"],
            &["issue", "update", "--unlabel", "x"],
            &["issue", "update", "5", "--remove-label", "x"],
        ] {
            let out = Command::new(&glab).args(args).output().unwrap();
            assert!(!out.status.success(), "{args:?}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_error_names_glab_and_keeps_its_own_words() {
        let dir = temp_dir("errors");
        let open = |glab: &Path| merge_request(glab, &dir, &request(), "Done.").unwrap_err();
        assert_eq!(
            open(Path::new("/no/such/glab")),
            "couldn't find '/no/such/glab': install glab, the GitLab CLI, or set HAKONIWA_GLAB_BIN"
        );
        let cant_run = dir.join("notes.txt");
        fs::write(&cant_run, "").unwrap();
        let why = open(&cant_run);
        assert!(why.starts_with("couldn't start glab ('"), "{why}");

        for (first, error) in [
            (
                "echo 'none of the git remotes point to GitLab' >&2; exit 1",
                "glab mr list failed: none of the git remotes point to GitLab",
            ),
            ("exit 3", "glab mr list failed: exit status: 3"),
            (
                "[ \"$2\" = create ] && { echo '403 Forbidden' >&2; exit 1; }",
                "glab mr create failed: 403 Forbidden",
            ),
            (
                "[ \"$2\" = create ] && exit 0",
                "glab mr create printed no link to the merge request from hakoniwa/plan-auth-2",
            ),
        ] {
            assert_eq!(open(&fake_glab(&dir, first)), error);
        }
        let why = open(&fake_glab(&dir, "echo '<html>'; exit 0"));
        let unread = "couldn't read what glab mr list says about hakoniwa/plan-auth-2: ";
        assert!(why.starts_with(unread), "{why}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slash_at_the_start_of_a_line_is_escaped_and_nothing_else_changes() {
        for (text, safe) in [
            ("/merge", "\\/merge"),
            ("Done.\n/approve\n", "Done.\n\\/approve\n"),
            ("a\r\n \t/close now", "a\r\n \t\\/close now"),
            ("a\n\n  /a/b", "a\n\n  \\/a/b"),
            ("see src/a.rs, or /tmp\n- /x", "see src/a.rs, or /tmp\n- /x"),
            ("\\/merge", "\\/merge"),
            ("", ""),
        ] {
            assert_eq!(without_slash_commands(text), safe, "{text:?}");
        }
    }

    #[test]
    fn no_line_of_any_text_starts_with_a_slash_and_taking_the_marks_out_gives_it_back() {
        const PARTS: &[&str] = &[
            "/", "/merge", "/approve", "/close", "\n", "\r\n", "\r", " ", "\t", "\u{a0}",
            "\u{3000}", "a", "é", "- ", "> ", "```",
        ];
        // A small seeded generator (xorshift), so the law needs no new dependency.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..5_000 {
            let text: String = (0..below(12)).map(|_| PARTS[below(PARTS.len())]).collect();
            let safe = without_slash_commands(&text);
            let mut lines = safe.split(['\n', '\r']);
            assert!(!lines.any(|l| l.trim_start().starts_with('/')), "{safe:?}");
            assert_eq!(safe.replace('\\', ""), text);
            assert_eq!(
                without_slash_commands(&safe),
                safe,
                "nothing left to escape"
            );
        }
    }
}
