//! Decides which issues a `per_ticket` stage may work, or why not: whether each named issue
//! without a `ready-for-agent` ticket could be worked anyway (#165, [`decide`]), and which of
//! the tickets chosen for the stage an open blocker keeps from starting ([`startable`]).

use std::collections::BTreeMap;

use crate::pipeline::{OpenBlockers, Ticket, labels};

/// An open issue, as `gh issue list` describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    /// Its native parent, from a `gh` new enough to know sub-issues.
    pub parent: Option<u64>,
}

/// What else the forge says about an issue: its REST record on GitHub, each summary only when
/// GitHub sent it. [`crate::gitlab`] fills it in from GitLab's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub pull_request: bool,
    /// `sub_issues_summary.total`.
    pub sub_issues: Option<u64>,
    /// `issue_dependencies_summary.blocked_by`.
    pub blocked_by: Option<u64>,
}

/// An issue that won't be worked, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    pub number: u64,
    pub reason: String,
}

/// What became of the issues asked about: those to work, and those not to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    pub tickets: Vec<Ticket>,
    pub skips: Vec<Skip>,
}

/// How many open issues the lister asks `gh` for. A list this long may have been cut short.
pub const OPEN_LIMIT: usize = 1000;

/// The labels that say an issue isn't for an agent, in the order their reason is given.
const BLOCKING_LABELS: [&str; 3] = ["wontfix", "needs-info", "ready-for-human"];

/// Decides, for each `missing` named issue (one no chosen `ready-for-agent` ticket is or
/// belongs to), whether it may become an unlabelled ticket or why it is skipped.
///
/// An issue may be worked only when it is an open issue Hakoniwa could fully see, has no
/// sub-issues, isn't labelled as not for an agent, and isn't blocked. Readings chosen:
/// - "has sub-issues" means native sub-issues, open or closed (the REST record's
///   `sub_issues_summary.total`), or an open issue linking it as its parent in text
///   (`## Parent`, `Part of #n`) or by `parent`. An issue naming itself doesn't count.
/// - the open list is "cut short" when it holds [`OPEN_LIMIT`] (1000) or more issues; then
///   every missing issue is refused, as its children may be among those not seen.
/// - labels are compared without regard to case. `ready-for-agent` is refused, as an issue
///   carrying it should have been in the ready list (it was labelled since; try again). The
///   [`BLOCKING_LABELS`] are refused. `needs-triage` and every other label are allowed.
/// - an issue gets the reason of the first guard it fails, in [`GUARDS`] order.
///
/// `open` is the open-issue list, and `records` each candidate's REST record or `gh`'s
/// message saying why there is none (see [`candidates`]).
pub fn decide(
    missing: &[u64],
    open: &[OpenIssue],
    cut_short: bool,
    records: &BTreeMap<u64, Result<Record, String>>,
) -> Decision {
    let mut decision = Decision::default();
    for &number in missing {
        let facts = Facts::new(number, open, cut_short, records.get(&number));
        match first_failure(&facts, GUARDS.iter()) {
            Some(reason) => decision.skips.push(Skip { number, reason }),
            None => decision.tickets.extend(facts.issue.map(ticket)),
        }
    }
    decision
}

/// The `missing` issues that pass every guard the open list can check, so whose REST
/// record is worth fetching.
pub fn candidates(missing: &[u64], open: &[OpenIssue], cut_short: bool) -> Vec<u64> {
    let listed = GUARDS.iter().take_while(|g| !g.reads_record);
    let passes = |n: &u64| {
        let facts = Facts::new(*n, open, cut_short, None);
        first_failure(&facts, listed.clone()).is_none()
    };
    missing.iter().copied().filter(passes).collect()
}

/// Splits the tickets `chosen` for a stage, in the order they will run, into those it starts
/// and those an open blocker keeps from starting.
///
/// A ticket is started only when nothing open blocks it, except tickets this stage starts
/// before it and whose work it builds on. Readings chosen:
/// - "blocks" means GitHub's native issue dependencies. A `Blocked by #n` in the text doesn't
///   count. For a local ticket it means what its file's `Blocked by:` names (see
///   [`crate::plans`]).
/// - `stacks` says whether each ticket starts from the work of those before it. Where they
///   don't (a pool, or a worktree each without `ship`), a blocker started by the same stage
///   still blocks: its work isn't there to build on.
/// - "before" is the order of `chosen`. A blocker that runs later, or that is itself kept
///   from starting, still blocks. Tickets aren't put in another order to suit their blockers.
/// - when it isn't known what blocks a ticket (an older `gh`, or a labelled issue on GitLab), it is
///   started: its label is a person's word that it is ready. [`unknown_blockers`] warns of it.
///   (A named issue without the label is refused then, by [`decide`].)
/// - the reason counts every open blocker, as GitHub does, also those that would be done.
pub fn startable(chosen: Vec<Ticket>, stacks: bool) -> Decision {
    let mut decision = Decision::default();
    for ticket in chosen {
        match still_blocked(&ticket, stacks, &decision.tickets) {
            Some(reason) => decision.skips.push(Skip {
                number: ticket.number,
                reason,
            }),
            None => decision.tickets.push(ticket),
        }
    }
    decision
}

/// Why `ticket` can't start after the tickets started `before` it, or `None` when it can.
fn still_blocked(ticket: &Ticket, stacks: bool, before: &[Ticket]) -> Option<String> {
    let blockers = ticket.open_blockers.as_ref()?;
    let done = |n: &u64| stacks && before.iter().any(|t| t.number == *n);
    let clear = blockers.elsewhere == 0 && blockers.here.iter().all(done);
    (!clear).then(|| match &ticket.local {
        Some(local) => format!("{} is blocked by {}", ticket.label(), local.waits_for),
        None => blocked_by(ticket.number, blockers.count()),
    })
}

/// The warning about the `tickets` whose blockers aren't known, when there are any.
pub fn unknown_blockers(tickets: &[Ticket]) -> Option<String> {
    let unknown = tickets.iter().filter(|t| t.open_blockers.is_none());
    let unknown: Vec<Ticket> = unknown.cloned().collect();
    let (is, it) = match unknown.len() {
        0 => return None,
        1 => ("is", "it"),
        _ => ("are", "them"),
    };
    let named = labels(&unknown);
    Some(format!(
        "couldn't tell whether {named} {is} blocked; working {it} anyway"
    ))
}

fn blocked_by(n: u64, open: usize) -> String {
    let s = crate::app::plural(open);
    format!("#{n} is blocked by {open} open issue{s}")
}

/// An issue that passed every guard, as a ticket picked up without the label.
fn ticket(issue: &OpenIssue) -> Ticket {
    Ticket {
        number: issue.number,
        title: issue.title.clone(),
        // An issue naming itself as its parent isn't filed under anything by that.
        parents: crate::issues::parents_of(issue.parent, &issue.body)
            .into_iter()
            .filter(|&p| p != issue.number)
            .collect(),
        unlabelled: true,
        // `isnt_blocked` passed it.
        open_blockers: Some(OpenBlockers::default()),
        local: None,
    }
}

/// What the guards know about one missing named issue.
struct Facts<'a> {
    number: u64,
    cut_short: bool,
    open: &'a [OpenIssue],
    /// Its entry in the open list.
    issue: Option<&'a OpenIssue>,
    /// Its REST record, or why there is none; `None` when it wasn't looked up.
    record: Option<&'a Result<Record, String>>,
}

impl<'a> Facts<'a> {
    fn new(
        number: u64,
        open: &'a [OpenIssue],
        cut_short: bool,
        record: Option<&'a Result<Record, String>>,
    ) -> Self {
        let issue = open.iter().find(|i| i.number == number);
        Self {
            number,
            cut_short,
            open,
            issue,
            record,
        }
    }

    /// The REST record, when there is one.
    fn found(&self) -> Option<&'a Record> {
        self.record.and_then(|r| r.as_ref().ok())
    }

    /// Whether the issue has a label, whatever its case.
    fn labelled(&self, label: &str) -> bool {
        self.issue
            .is_some_and(|i| i.labels.iter().any(|l| l.eq_ignore_ascii_case(label)))
    }
}

/// One check an issue must pass to be worked.
struct Guard {
    /// Whether it needs the REST record. These come after every guard that doesn't, so the
    /// record is fetched only for issues that passed those.
    reads_record: bool,
    /// Why the issue fails it, or `None` when it holds.
    check: fn(&Facts) -> Option<String>,
}

/// The guards, in the order their reasons are given.
const GUARDS: [Guard; 9] = [
    Guard {
        reads_record: false,
        check: sees_every_open_issue,
    },
    Guard {
        reads_record: false,
        check: is_open_issue,
    },
    Guard {
        reads_record: false,
        check: has_no_open_child,
    },
    Guard {
        reads_record: false,
        check: isnt_labelled_ready,
    },
    Guard {
        reads_record: false,
        check: has_no_blocking_label,
    },
    Guard {
        reads_record: true,
        check: has_record,
    },
    Guard {
        reads_record: true,
        check: isnt_pull_request,
    },
    Guard {
        reads_record: true,
        check: never_had_sub_issues,
    },
    Guard {
        reads_record: true,
        check: isnt_blocked,
    },
];

/// The reason of the first of `guards` that `facts` fails.
fn first_failure<'g>(facts: &Facts, mut guards: impl Iterator<Item = &'g Guard>) -> Option<String> {
    guards.find_map(|g| (g.check)(facts))
}

fn sees_every_open_issue(f: &Facts) -> Option<String> {
    let n = f.number;
    f.cut_short.then(|| {
        format!("couldn't check #{n}: couldn't see every open issue ({OPEN_LIMIT} or more)")
    })
}

fn is_open_issue(f: &Facts) -> Option<String> {
    let n = f.number;
    f.issue
        .is_none()
        .then(|| format!("#{n} is closed, a pull request, or not found"))
}

fn has_no_open_child(f: &Facts) -> Option<String> {
    let n = f.number;
    let child =
        |i: &OpenIssue| i.number != n && crate::issues::parents_of(i.parent, &i.body).contains(&n);
    f.open
        .iter()
        .any(child)
        .then(|| format!("#{n} has open sub-issues, none labelled ready-for-agent"))
}

fn isnt_labelled_ready(f: &Facts) -> Option<String> {
    let n = f.number;
    f.labelled(crate::tickets::READY_LABEL).then(|| {
        format!("#{n} is labelled ready-for-agent but wasn't in the ready list; try again")
    })
}

fn has_no_blocking_label(f: &Facts) -> Option<String> {
    let n = f.number;
    BLOCKING_LABELS
        .iter()
        .find(|l| f.labelled(l))
        .map(|l| format!("#{n} is labelled {l}"))
}

fn has_record(f: &Facts) -> Option<String> {
    match f.record {
        None => Some(format!("#{} wasn't looked up", f.number)),
        Some(Err(why)) => Some(why.clone()),
        Some(Ok(_)) => None,
    }
}

fn isnt_pull_request(f: &Facts) -> Option<String> {
    let n = f.number;
    f.found()
        .filter(|r| r.pull_request)
        .map(|_| format!("#{n} is a pull request"))
}

fn never_had_sub_issues(f: &Facts) -> Option<String> {
    let n = f.number;
    match f.found()?.sub_issues {
        None => Some(format!("couldn't tell whether #{n} has sub-issues")),
        Some(0) => None,
        Some(k) => Some(format!("#{n} has or had sub-issues ({k} total)")),
    }
}

fn isnt_blocked(f: &Facts) -> Option<String> {
    let n = f.number;
    match f.found()?.blocked_by {
        None => Some(format!("couldn't tell whether #{n} is blocked")),
        Some(0) => None,
        Some(k) => Some(blocked_by(n, k as usize)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasons(d: &Decision) -> Vec<&str> {
        d.skips.iter().map(|s| s.reason.as_str()).collect()
    }

    // The yes/no facts the guards read about issue #5, by their bit in a `Case`.
    const IN_LIST: usize = 0;
    const CHILD_BY_PARENT: usize = 1;
    const CHILD_BY_BODY: usize = 2;
    const NAMES_ITSELF: usize = 3;
    const READY: usize = 4;
    const WONTFIX: usize = 5;
    const NEEDS_INFO: usize = 6;
    const FOR_HUMAN: usize = 7;
    const UPPER_CASE: usize = 8;
    const NEEDS_TRIAGE: usize = 9;
    const RECORD: usize = 10;
    const PULL_REQUEST: usize = 11;
    const SUB_SUMMARY: usize = 12;
    const SUB_TOTAL: usize = 13;
    const BLOCK_SUMMARY: usize = 14;
    const BLOCKED: usize = 15;
    const CUT_SHORT: usize = 16;
    const FACTS: usize = 17;

    const GH_FAILED: &str = "gh api repos/{owner}/{repo}/issues/5 failed: HTTP 502";

    /// One combination of the facts.
    #[derive(Clone, Copy, Debug)]
    struct Case([bool; FACTS]);

    /// What a `Case` stands for: the open list and #5's REST record.
    struct Scene {
        open: Vec<OpenIssue>,
        records: BTreeMap<u64, Result<Record, String>>,
        cut_short: bool,
    }

    impl Case {
        fn all() -> impl Iterator<Item = Case> {
            (0..1u32 << FACTS).map(|bits| Case(std::array::from_fn(|i| bits >> i & 1 == 1)))
        }

        fn flipped(mut self, fact: usize) -> Case {
            self.0[fact] = !self.0[fact];
            self
        }

        fn scene(self) -> Scene {
            let c = self.0;
            let label = |name: &str| match c[UPPER_CASE] {
                true => name.to_uppercase(),
                false => name.to_string(),
            };
            let labels = [
                (READY, "ready-for-agent"),
                (WONTFIX, "wontfix"),
                (NEEDS_INFO, "needs-info"),
                (FOR_HUMAN, "ready-for-human"),
                (NEEDS_TRIAGE, "needs-triage"),
            ];
            let issue = OpenIssue {
                number: 5,
                title: "Fix login".into(),
                body: if c[NAMES_ITSELF] { "Part of #5" } else { "" }.into(),
                labels: labels
                    .iter()
                    .filter(|(fact, _)| c[*fact])
                    .map(|(_, name)| label(name))
                    .collect(),
                parent: None,
            };
            let by_parent = OpenIssue {
                number: 6,
                parent: Some(5),
                ..Default::default()
            };
            let by_body = OpenIssue {
                number: 7,
                body: "## Parent\n\n#5".into(),
                ..Default::default()
            };
            let open = [
                (IN_LIST, issue),
                (CHILD_BY_PARENT, by_parent),
                (CHILD_BY_BODY, by_body),
            ]
            .into_iter()
            .filter(|(fact, _)| c[*fact])
            .map(|(_, i)| i)
            .collect();
            let count =
                |summary: usize, above: usize| c[summary].then_some(if c[above] { 3 } else { 0 });
            let record = match c[RECORD] {
                true => Ok(Record {
                    pull_request: c[PULL_REQUEST],
                    sub_issues: count(SUB_SUMMARY, SUB_TOTAL),
                    blocked_by: count(BLOCK_SUMMARY, BLOCKED),
                }),
                false => Err(GH_FAILED.into()),
            };
            Scene {
                open,
                records: BTreeMap::from([(5, record)]),
                cut_short: c[CUT_SHORT],
            }
        }

        fn decide(self) -> Decision {
            let s = self.scene();
            decide(&[5], &s.open, s.cut_short, &s.records)
        }

        /// The guards' order, restated plainly from #177: why #5 is skipped, if it is.
        fn expected(self) -> Option<&'static str> {
            let c = self.0;
            let checks = [
                (
                    c[CUT_SHORT],
                    "couldn't check #5: couldn't see every open issue (1000 or more)",
                ),
                (!c[IN_LIST], "#5 is closed, a pull request, or not found"),
                (
                    c[CHILD_BY_PARENT] || c[CHILD_BY_BODY],
                    "#5 has open sub-issues, none labelled ready-for-agent",
                ),
                (
                    c[READY],
                    "#5 is labelled ready-for-agent but wasn't in the ready list; try again",
                ),
                (c[WONTFIX], "#5 is labelled wontfix"),
                (c[NEEDS_INFO], "#5 is labelled needs-info"),
                (c[FOR_HUMAN], "#5 is labelled ready-for-human"),
                (!c[RECORD], GH_FAILED),
                (c[PULL_REQUEST], "#5 is a pull request"),
                (!c[SUB_SUMMARY], "couldn't tell whether #5 has sub-issues"),
                (c[SUB_TOTAL], "#5 has or had sub-issues (3 total)"),
                (!c[BLOCK_SUMMARY], "couldn't tell whether #5 is blocked"),
                (c[BLOCKED], "#5 is blocked by 3 open issues"),
            ];
            checks.iter().find(|(fails, _)| *fails).map(|(_, why)| *why)
        }

        /// Whether #5 passes every guard the open list alone can check.
        fn listed_fine(self) -> bool {
            let c = self.0;
            let labelled = [READY, WONTFIX, NEEDS_INFO, FOR_HUMAN]
                .iter()
                .any(|f| c[*f]);
            !c[CUT_SHORT] && c[IN_LIST] && !c[CHILD_BY_PARENT] && !c[CHILD_BY_BODY] && !labelled
        }
    }

    #[test]
    fn the_guards_obey_their_laws_over_every_combination() {
        for case in Case::all() {
            let d = case.decide();
            // Exactly one ticket or one skip, never both or neither.
            assert_eq!(d.tickets.len() + d.skips.len(), 1, "{case:?}");
            // A ticket only when every guard holds; else the first failing guard's reason.
            match case.expected() {
                None => assert_eq!(d.tickets[0].number, 5, "{case:?}"),
                Some(why) => assert_eq!(reasons(&d), [why], "{case:?}"),
            }
            // `needs-triage`, a label's case and naming itself as parent change nothing.
            for fact in [NEEDS_TRIAGE, UPPER_CASE, NAMES_ITSELF] {
                assert_eq!(case.flipped(fact).decide(), d, "{case:?} {fact}");
            }
        }
    }

    #[test]
    fn only_issues_passing_the_open_lists_guards_are_looked_up() {
        for case in Case::all() {
            let s = case.scene();
            let looked_up = candidates(&[5], &s.open, s.cut_short) == [5];
            assert_eq!(looked_up, case.listed_fine(), "{case:?}");
        }
    }

    #[test]
    fn no_missing_issues_decide_nothing() {
        let open = [OpenIssue {
            number: 5,
            ..Default::default()
        }];
        assert_eq!(
            decide(&[], &open, true, &BTreeMap::new()),
            Decision::default()
        );
        assert!(candidates(&[], &open, false).is_empty());
    }

    #[test]
    fn one_open_or_blocking_issue_reads_in_the_singular() {
        let open = [OpenIssue {
            number: 5,
            ..Default::default()
        }];
        let record = |blocked_by| Record {
            sub_issues: Some(0),
            blocked_by: Some(blocked_by),
            ..Default::default()
        };
        let records = BTreeMap::from([(5, Ok(record(1)))]);
        let d = decide(&[5], &open, false, &records);
        assert_eq!(reasons(&d), ["#5 is blocked by 1 open issue"]);
    }

    #[test]
    fn an_issue_not_in_the_open_list_is_refused() {
        let other = OpenIssue {
            number: 9,
            title: "T".into(),
            ..Default::default()
        };
        let d = decide(&[5], &[other], false, &BTreeMap::new());
        assert_eq!(reasons(&d), ["#5 is closed, a pull request, or not found"]);
        assert!(d.tickets.is_empty());
    }

    #[test]
    fn an_issue_that_passes_every_guard_becomes_an_unlabelled_ticket() {
        let open = OpenIssue {
            number: 5,
            title: "Fix login".into(),
            body: "## Parent\n\n#2".into(),
            labels: vec!["needs-triage".into()],
            parent: Some(1),
        };
        let record = Record {
            pull_request: false,
            sub_issues: Some(0),
            blocked_by: Some(0),
        };
        let d = decide(&[5], &[open], false, &BTreeMap::from([(5, Ok(record))]));
        assert!(d.skips.is_empty(), "{:?}", d.skips);
        assert_eq!(
            d.tickets,
            [Ticket {
                number: 5,
                title: "Fix login".into(),
                parents: vec![1, 2],
                unlabelled: true,
                open_blockers: Some(Default::default()),
                local: None,
            }]
        );
    }

    /// Ticket `number`, with these open blockers.
    fn labelled(number: u64, open_blockers: Option<OpenBlockers>) -> Ticket {
        Ticket {
            number,
            title: "T".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers,
            local: None,
        }
    }

    fn by(here: &[u64], elsewhere: usize) -> Option<OpenBlockers> {
        Some(OpenBlockers {
            here: here.to_vec(),
            elsewhere,
        })
    }

    #[test]
    fn what_keeps_a_ticket_from_starting() {
        // #12's blockers, chosen with #9 before it and #15 after it: why it isn't started
        // where tickets stack, and where they don't.
        let one = Some("#12 is blocked by 1 open issue");
        let two = Some("#12 is blocked by 2 open issues");
        let cases = [
            (by(&[], 0), None, None),
            (None, None, None),
            (by(&[9], 0), None, one),
            (by(&[15], 0), one, one),
            (by(&[99], 0), one, one),
            (by(&[9, 99], 0), two, two),
            (by(&[], 1), one, one),
            (by(&[9], 1), two, two),
        ];
        for (blockers, stacked, apart) in cases {
            for (stacks, why) in [(true, stacked), (false, apart)] {
                let chosen = vec![
                    labelled(9, by(&[], 0)),
                    labelled(12, blockers.clone()),
                    labelled(15, by(&[], 0)),
                ];
                let d = startable(chosen, stacks);
                let want: Vec<&str> = why.into_iter().collect();
                assert_eq!(reasons(&d), want, "{blockers:?}, stacks {stacks}");
            }
        }
    }

    #[test]
    fn a_ticket_behind_a_blocked_one_is_blocked_too() {
        let chosen = vec![labelled(1, by(&[99], 0)), labelled(2, by(&[1], 0))];
        let d = startable(chosen, true);
        assert!(d.tickets.is_empty());
        assert_eq!(
            reasons(&d),
            [
                "#1 is blocked by 1 open issue",
                "#2 is blocked by 1 open issue"
            ]
        );
    }

    /// Every way #1, #2 and #3 can be blocked by each other, by #9 (never chosen) and by an
    /// issue in another repository, or not be known to be.
    fn every_backlog() -> impl Iterator<Item = Vec<Ticket>> {
        let blockers = |bits: usize| {
            let here = [1, 2, 3, 9].into_iter().enumerate();
            let here = here.filter(|(i, _)| bits >> i & 1 == 1).map(|(_, n)| n);
            (bits < 32).then(|| OpenBlockers {
                here: here.collect(),
                elsewhere: bits >> 4,
            })
        };
        (0..33usize.pow(3)).map(move |i| {
            let bits = [i % 33, i / 33 % 33, i / 33 / 33];
            (1..)
                .zip(bits)
                .map(|(n, b)| labelled(n, blockers(b)))
                .collect()
        })
    }

    #[test]
    fn starting_tickets_obeys_its_laws_over_every_small_backlog() {
        let numbers = |ts: &[Ticket]| ts.iter().map(|t| t.number).collect::<Vec<_>>();
        for chosen in every_backlog() {
            let stacked = startable(chosen.clone(), true);
            let apart = startable(chosen.clone(), false);
            for d in [&stacked, &apart] {
                // Each ticket is started or skipped, never both or neither, in order.
                let skipped = |t: &&Ticket| d.skips.iter().any(|s| s.number == t.number);
                let (out, kept): (Vec<&Ticket>, Vec<&Ticket>) = chosen.iter().partition(skipped);
                assert_eq!(out.len(), d.skips.len(), "{chosen:?}");
                assert_eq!(kept, d.tickets.iter().collect::<Vec<_>>(), "{chosen:?}");
            }
            // Every known blocker of a started ticket was started before it.
            for (i, t) in stacked.tickets.iter().enumerate() {
                let b = t.open_blockers.clone().unwrap_or_default();
                let before = numbers(&stacked.tickets[..i]);
                assert!(
                    b.elsewhere == 0 && b.here.iter().all(|n| before.contains(n)),
                    "{chosen:?}"
                );
            }
            // Without stacking, exactly those with no known blocker start; stacking only adds.
            let free = |t: &&Ticket| t.open_blockers.as_ref().is_none_or(|b| b.count() == 0);
            let free: Vec<u64> = chosen.iter().filter(free).map(|t| t.number).collect();
            assert_eq!(numbers(&apart.tickets), free, "{chosen:?}");
            assert!(
                free.iter().all(|n| numbers(&stacked.tickets).contains(n)),
                "{chosen:?}"
            );
            // Deciding again about those started changes nothing, as after your Y.
            let again = startable(stacked.tickets.clone(), true);
            assert_eq!(
                (again.tickets, again.skips),
                (stacked.tickets, vec![]),
                "{chosen:?}"
            );
        }
    }

    #[test]
    fn unknown_blockers_name_only_the_tickets_not_known() {
        let (known, a, b) = (
            labelled(1, by(&[], 0)),
            labelled(2, None),
            labelled(3, None),
        );
        assert_eq!(unknown_blockers(std::slice::from_ref(&known)), None);
        assert_eq!(
            unknown_blockers(&[known, a, b]).unwrap(),
            "couldn't tell whether #2, #3 are blocked; working them anyway"
        );
    }
}
