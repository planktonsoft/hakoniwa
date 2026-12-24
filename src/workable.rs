//! Decides whether a named issue with no `ready-for-agent` ticket could be worked on its
//! own, and if not, why (#165).
//!
//! An issue can be worked when it is open, a real issue and not a pull request, never split
//! into sub-issues, nothing open is filed under it, nothing blocks it, and triage didn't
//! label it `wontfix`, `needs-info` or `ready-for-human`. Whatever Hakoniwa can't tell, it
//! refuses: a list cut short, a failed lookup, a field `gh` didn't give.

use std::collections::BTreeMap;

use crate::issues::parents_in;
use crate::pipeline::{Skip, Ticket};

/// Labels that say triage decided the issue isn't for an agent now. `needs-triage` isn't one:
/// naming the issue triages it.
const BLOCKING_LABELS: [&str; 3] = ["wontfix", "needs-info", "ready-for-human"];

/// An open issue, as `gh issue list` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    /// Its native parent, when `gh` is new enough to say.
    pub parent: Option<u64>,
}

impl OpenIssue {
    /// The issues it was filed under: its native parent, and those its body names.
    pub fn parents(&self) -> Vec<u64> {
        self.parent
            .into_iter()
            .chain(parents_in(&self.body))
            .collect()
    }

    fn ticket(&self) -> Ticket {
        Ticket {
            number: self.number,
            title: self.title.clone(),
            parents: self.parents(),
            unlabelled: false,
        }
    }
}

/// Every open issue, and whether the list stopped at its limit and so may lack some.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenList {
    pub issues: Vec<OpenIssue>,
    pub cut_short: bool,
}

/// What `gh api repos/{owner}/{repo}/issues/<n>` says about an issue. `None` is a field the
/// server didn't send (an older GitHub Enterprise), which can't be taken as zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub pull_request: bool,
    /// `sub_issues_summary.total`: closed ones count too.
    pub sub_issues: Option<u64>,
    /// `issue_dependencies_summary.blocked_by`: the open issues blocking it.
    pub blocked_by: Option<u64>,
}

/// For each `missing` named issue, in order: its ticket when it could be worked on its own,
/// else why not. `records` holds the REST lookup of each issue [`to_look_up`] named.
pub fn decide(
    missing: &[u64],
    open: &Result<OpenList, String>,
    records: &BTreeMap<u64, Result<Record, String>>,
) -> Vec<Result<Ticket, Skip>> {
    let judge = |&n: &u64| {
        let checked = listed(n, open).and_then(|ticket| {
            looked_up(n, records.get(&n))?;
            Ok(ticket)
        });
        checked.map_err(|reason| Skip { number: n, reason })
    };
    missing.iter().map(judge).collect()
}

/// The `missing` issues worth a REST lookup: those the open list doesn't already refuse.
pub fn to_look_up(missing: &[u64], open: &Result<OpenList, String>) -> Vec<u64> {
    let candidate = |n: &&u64| listed(**n, open).is_ok();
    missing.iter().filter(candidate).copied().collect()
}

/// A guard on what the open list says about issue `n`: an `Err` says why it's refused.
type ListGuard = fn(u64, &OpenIssue, &OpenList) -> Result<(), String>;
/// The open list's guards, after finding the issue, in the order they're checked.
const LIST_GUARDS: [ListGuard; 2] = [no_open_child, not_triaged_away];

/// A guard on issue `n`'s REST record.
type RecordGuard = fn(u64, &Record) -> Result<(), String>;
const RECORD_GUARDS: [RecordGuard; 3] = [not_a_pull_request, never_split, unblocked];

/// The guards the open list can answer, in order; passing gives the issue's ticket.
fn listed(n: u64, open: &Result<OpenList, String>) -> Result<Ticket, String> {
    let open = open.as_ref().map_err(|e| {
        format!(
            "couldn't list the open issues to check #{n}: {}",
            first_line(e)
        )
    })?;
    let issue = find_open(n, open)?;
    LIST_GUARDS
        .iter()
        .try_for_each(|guard| guard(n, issue, open))?;
    Ok(issue.ticket())
}

/// Issue `n` in the open list, which must be the whole list.
fn find_open(n: u64, open: &OpenList) -> Result<&OpenIssue, String> {
    if open.cut_short {
        return Err(format!(
            "couldn't check #{n}: couldn't see every open issue (1000 or more)"
        ));
    }
    let issue = open.issues.iter().find(|i| i.number == n);
    issue.ok_or_else(|| format!("#{n} is closed, a pull request, or not found"))
}

/// An open child, natively or in its text, means `n` is a spec whose tickets aren't ready.
fn no_open_child(n: u64, _: &OpenIssue, open: &OpenList) -> Result<(), String> {
    let child = open.issues.iter().any(|i| i.parents().contains(&n));
    refuse_if(child, || {
        format!("#{n} has open sub-issues, none labelled ready-for-agent")
    })
}

fn not_triaged_away(n: u64, issue: &OpenIssue, _: &OpenList) -> Result<(), String> {
    let blocking = |l: &&String| BLOCKING_LABELS.contains(&l.as_str());
    match issue.labels.iter().find(blocking) {
        Some(label) => Err(format!("#{n} is labelled {label}")),
        None => Ok(()),
    }
}

/// The guards the REST lookup answers, in order.
fn looked_up(n: u64, record: Option<&Result<Record, String>>) -> Result<(), String> {
    let record = record.ok_or_else(|| format!("couldn't look up #{n}"))?;
    let record = record
        .as_ref()
        .map_err(|e| format!("couldn't look up #{n}: {}", first_line(e)))?;
    RECORD_GUARDS.iter().try_for_each(|guard| guard(n, record))
}

fn not_a_pull_request(n: u64, record: &Record) -> Result<(), String> {
    refuse_if(record.pull_request, || format!("#{n} is a pull request"))
}

/// Closed sub-issues count: a finished spec still isn't one ticket.
fn never_split(n: u64, record: &Record) -> Result<(), String> {
    none_counted(
        record.sub_issues,
        || format!("couldn't tell whether #{n} has sub-issues"),
        |k| format!("#{n} has or had sub-issues ({k} total)"),
    )
}

fn unblocked(n: u64, record: &Record) -> Result<(), String> {
    none_counted(
        record.blocked_by,
        || format!("couldn't tell whether #{n} is blocked"),
        |k| format!("#{n} is blocked by {k} open issue{}", plural(k)),
    )
}

fn refuse_if(refused: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    if refused { Err(why()) } else { Ok(()) }
}

/// Passes only a `count` known to be zero; an unknown one can't be taken as zero.
fn none_counted(
    count: Option<u64>,
    unknown: impl FnOnce() -> String,
    counted: impl FnOnce(u64) -> String,
) -> Result<(), String> {
    match count {
        None => Err(unknown()),
        Some(0) => Ok(()),
        Some(k) => Err(counted(k)),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

fn plural(k: u64) -> &'static str {
    if k == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u64, labels: &[&str]) -> OpenIssue {
        OpenIssue {
            number,
            title: format!("Issue {number}"),
            body: String::new(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            parent: None,
        }
    }

    fn open(issues: Vec<OpenIssue>) -> Result<OpenList, String> {
        Ok(OpenList {
            issues,
            cut_short: false,
        })
    }

    const STANDALONE: Record = Record {
        pull_request: false,
        sub_issues: Some(0),
        blocked_by: Some(0),
    };

    /// The reason #42 is refused, or `None` when it could be worked.
    fn refusal(
        open: &Result<OpenList, String>,
        record: Option<Result<Record, String>>,
    ) -> Option<String> {
        let records = record.into_iter().map(|r| (42, r)).collect();
        match decide(&[42], open, &records).pop().unwrap() {
            Ok(_) => None,
            Err(skip) => Some(skip.reason),
        }
    }

    #[test]
    fn each_refusal_says_why_with_the_issues_number() {
        let with = |record: Record| refusal(&open(vec![issue(42, &[])]), Some(Ok(record)));
        let cases = [
            (
                refusal(
                    &Ok(OpenList {
                        issues: vec![issue(42, &[])],
                        cut_short: true,
                    }),
                    Some(Ok(STANDALONE)),
                ),
                "couldn't check #42: couldn't see every open issue (1000 or more)",
            ),
            (
                refusal(&open(vec![issue(7, &[])]), Some(Ok(STANDALONE))),
                "#42 is closed, a pull request, or not found",
            ),
            (
                refusal(
                    &open(vec![
                        issue(42, &[]),
                        OpenIssue {
                            parent: Some(42),
                            ..issue(50, &[])
                        },
                    ]),
                    Some(Ok(STANDALONE)),
                ),
                "#42 has open sub-issues, none labelled ready-for-agent",
            ),
            (
                refusal(
                    &open(vec![
                        issue(42, &[]),
                        OpenIssue {
                            body: "## Parent\n\n#42\n".into(),
                            ..issue(51, &[])
                        },
                    ]),
                    Some(Ok(STANDALONE)),
                ),
                "#42 has open sub-issues, none labelled ready-for-agent",
            ),
            (
                refusal(
                    &open(vec![issue(42, &["bug", "needs-info"])]),
                    Some(Ok(STANDALONE)),
                ),
                "#42 is labelled needs-info",
            ),
            (
                refusal(
                    &open(vec![issue(42, &[])]),
                    Some(Err("HTTP 502: Bad Gateway\nmore".into())),
                ),
                "couldn't look up #42: HTTP 502: Bad Gateway",
            ),
            (
                refusal(&open(vec![issue(42, &[])]), None),
                "couldn't look up #42",
            ),
            (
                with(Record {
                    pull_request: true,
                    ..STANDALONE
                }),
                "#42 is a pull request",
            ),
            (
                // A finished spec: every sub-issue is done, and it still isn't one ticket.
                with(Record {
                    sub_issues: Some(4),
                    ..STANDALONE
                }),
                "#42 has or had sub-issues (4 total)",
            ),
            (
                with(Record {
                    sub_issues: None,
                    ..STANDALONE
                }),
                "couldn't tell whether #42 has sub-issues",
            ),
            (
                with(Record {
                    blocked_by: Some(1),
                    ..STANDALONE
                }),
                "#42 is blocked by 1 open issue",
            ),
            (
                with(Record {
                    blocked_by: Some(2),
                    ..STANDALONE
                }),
                "#42 is blocked by 2 open issues",
            ),
            (
                with(Record {
                    blocked_by: None,
                    ..STANDALONE
                }),
                "couldn't tell whether #42 is blocked",
            ),
            (
                refusal(&Err("gh: rate limit\nmore".into()), None),
                "couldn't list the open issues to check #42: gh: rate limit",
            ),
        ];
        for (got, want) in cases {
            assert_eq!(got.as_deref(), Some(want));
        }
    }

    #[test]
    fn a_standalone_open_issue_becomes_its_own_ticket() {
        let mut needs_triage = issue(42, &["needs-triage"]);
        needs_triage.body = "Part of #9\n".into();
        needs_triage.parent = Some(3);
        let records = [(42, Ok(STANDALONE))].into();
        let decided = decide(&[42], &open(vec![needs_triage]), &records);
        assert_eq!(
            decided,
            [Ok(Ticket {
                number: 42,
                title: "Issue 42".into(),
                parents: vec![3, 9],
                unlabelled: false,
            })]
        );
    }

    /// Every yes/no fact the guards look at, for issue #42.
    #[derive(Clone, Copy, Debug)]
    struct Facts {
        cut_short: bool,
        in_list: bool,
        child_by_parent: bool,
        child_by_body: bool,
        wontfix: bool,
        needs_info: bool,
        ready_for_human: bool,
        needs_triage: bool,
        record: bool,
        pull_request: bool,
        summary: bool,
        had_sub_issues: bool,
        dependencies: bool,
        blocked: bool,
    }

    const FACTS: u32 = 14;

    impl Facts {
        fn from_bits(b: u32) -> Self {
            let bit = |i: u32| b >> i & 1 == 1;
            Self {
                cut_short: bit(0),
                in_list: bit(1),
                child_by_parent: bit(2),
                child_by_body: bit(3),
                wontfix: bit(4),
                needs_info: bit(5),
                ready_for_human: bit(6),
                needs_triage: bit(7),
                record: bit(8),
                pull_request: bit(9),
                summary: bit(10),
                had_sub_issues: bit(11),
                dependencies: bit(12),
                blocked: bit(13),
            }
        }

        /// The spec's rule: a ticket only when every guard holds.
        fn workable(&self) -> bool {
            !self.cut_short
                && self.in_list
                && !self.child_by_parent
                && !self.child_by_body
                && !self.wontfix
                && !self.needs_info
                && !self.ready_for_human
                && self.record
                && !self.pull_request
                && self.summary
                && !self.had_sub_issues
                && self.dependencies
                && !self.blocked
        }

        fn open(&self) -> Result<OpenList, String> {
            let flags = [
                (self.wontfix, "wontfix"),
                (self.needs_info, "needs-info"),
                (self.ready_for_human, "ready-for-human"),
                (self.needs_triage, "needs-triage"),
            ];
            let labels: Vec<&str> = flags.iter().filter(|f| f.0).map(|f| f.1).collect();
            let mut issues = vec![issue(7, &["ready-for-human"])];
            if self.in_list {
                issues.push(issue(42, &labels));
            }
            if self.child_by_parent {
                issues.push(OpenIssue {
                    parent: Some(42),
                    ..issue(50, &[])
                });
            }
            if self.child_by_body {
                issues.push(OpenIssue {
                    body: "Part of #42 (Piece a of 2)".into(),
                    ..issue(51, &[])
                });
            }
            Ok(OpenList {
                issues,
                cut_short: self.cut_short,
            })
        }

        fn records(&self) -> BTreeMap<u64, Result<Record, String>> {
            let record = Record {
                pull_request: self.pull_request,
                sub_issues: self.summary.then_some(u64::from(self.had_sub_issues) * 3),
                blocked_by: self.dependencies.then_some(u64::from(self.blocked)),
            };
            let record = if self.record {
                Ok(record)
            } else {
                Err("HTTP 404: Not Found".into())
            };
            [(42, record)].into()
        }

        fn decide(&self) -> Vec<Result<Ticket, Skip>> {
            decide(&[42], &self.open(), &self.records())
        }
    }

    fn every_combination() -> impl Iterator<Item = Facts> {
        (0..1 << FACTS).map(Facts::from_bits)
    }

    #[test]
    fn each_missing_issue_becomes_exactly_one_ticket_or_one_skip() {
        for facts in every_combination() {
            let decided = facts.decide();
            assert_eq!(decided.len(), 1, "{facts:?}");
            let number = match &decided[0] {
                Ok(ticket) => ticket.number,
                Err(skip) => skip.number,
            };
            assert_eq!(number, 42, "{facts:?}");
        }
        let records = BTreeMap::new();
        let decided = decide(&[3, 42, 9], &open(vec![issue(42, &[])]), &records);
        let numbers: Vec<u64> = decided
            .iter()
            .map(|d| d.as_ref().map_or_else(|s| s.number, |t| t.number))
            .collect();
        assert_eq!(numbers, [3, 42, 9]);
    }

    #[test]
    fn an_issue_is_a_ticket_only_when_every_guard_holds() {
        for facts in every_combination() {
            assert_eq!(facts.decide()[0].is_ok(), facts.workable(), "{facts:?}");
        }
    }

    #[test]
    fn needs_triage_never_changes_the_outcome() {
        for facts in every_combination().filter(|f| !f.needs_triage) {
            let triaged = Facts {
                needs_triage: true,
                ..facts
            };
            assert_eq!(facts.decide(), triaged.decide(), "{facts:?}");
        }
    }

    #[test]
    fn nothing_missing_decides_nothing() {
        for facts in every_combination() {
            assert!(decide(&[], &facts.open(), &facts.records()).is_empty());
        }
        assert!(decide(&[], &Err("gh failed".into()), &BTreeMap::new()).is_empty());
    }

    #[test]
    fn only_issues_that_pass_the_open_list_are_looked_up() {
        let list = open(vec![issue(42, &[]), issue(9, &["wontfix"])]);
        assert_eq!(to_look_up(&[3, 42, 9], &list), [42]);
        assert!(to_look_up(&[42], &Err("gh failed".into())).is_empty());
    }
}
