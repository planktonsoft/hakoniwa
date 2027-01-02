//! The `/pipeline` chain's saved state and the prompts its stages get.
//!
//! [`crate::app::App`] runs the chain: it starts each stage's run, waits for the result,
//! runs the stage's reviewers, asks for a Y/N at gates, and moves on. The state is saved
//! after every step, so a restart picks up at the stage it stopped at.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, Harness, PipelineStageConfig};
use crate::dispatch::ExitedAfterReply;
use crate::forge::Forge;
use crate::skills::{Skill, SkillIndex, Source};
use crate::team::{Assigned, ReviewSlot};
use crate::usage::BudgetState;
use crate::why::Reason;

/// Version 2 added ticket worktrees, version 3 review threads; a version 1 file still loads.
pub const STATE_VERSION: u32 = 3;

/// Runs a pipeline starts carry a tag with this prefix.
pub const TAG_PREFIX: &str = "pipeline:";

/// Where the current stage is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// The stage's own agent is working.
    Main,
    /// Its reviewers are.
    Review,
    /// Waiting for Y/N in the approval bar.
    Gate,
    /// Waiting for Y/N on work the review loop couldn't settle.
    Hold,
    /// Waiting for Y/N on listing the stage's tickets again: the list failed, or had none
    /// for the issues the input names.
    Unlisted,
    /// Waiting for Y/N on working the named tickets that aren't labelled `ready-for-agent`.
    /// A file saved in it can't be read by a Hakoniwa older than this phase, as with
    /// `Unlisted`.
    Unlabelled,
    /// Waiting for Y/N on shipping a finished ticket again: a git or `gh` step failed. A file
    /// saved in it can't be read by a Hakoniwa older than this phase, as with `Unlisted`.
    Unshipped,
    /// A parallel stage's tickets are being merged and tested together.
    Integrate,
    /// Waiting for Y/N on a run whose agent replied but whose program exited with a non-zero
    /// code. Only questions name it ([`PipelineState::asking`]): the chain keeps the phase it
    /// is in, as its other runs go on meanwhile.
    Exited,
}

/// A ticket whose branch didn't merge in the integration: it and what it conflicted in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub ticket: u64,
    pub paths: Vec<String>,
}

/// A parallel stage's integration: its tickets merged, in order, on
/// [`crate::worktrees::INTEGRATION_BRANCH`] in a worktree of its own, then tested together.
/// A later stage that doesn't work tickets runs there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    /// The tag of the integration the chain is waiting for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub setup_completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// The tickets merged, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<u64>,
    /// Tickets that conflicted, which you chose to go on without.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<u64>,
    /// The ticket that conflicts now, waiting for you.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<Conflict>,
    /// The suite: `passed`, `failed: <tail>`, or why it didn't run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    /// Where the integration branch ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
}

impl Integration {
    /// Whether it ended on something you decide: a conflict, or a failed suite.
    pub fn needs_you(&self) -> bool {
        self.conflict.is_some() || self.test_failed()
    }

    pub fn test_failed(&self) -> bool {
        self.test
            .as_deref()
            .is_some_and(|t| t.starts_with("failed"))
    }
}

/// What a run of the chain does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// The stage's own work (on the whole goal, or one ticket).
    Work,
    /// A reviewer's look at that work.
    Review,
    /// The stage's agent fixing what a reviewer blocked.
    Fix,
    /// The stage's agent answering the nits of a review that passed with them.
    Nits,
}

/// A run the chain is waiting for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub tag: String,
    pub agent: String,
    pub prompt: String,
    /// What the run does; `None` in a state saved before fix rounds, read from the phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RunKind>,
    /// The ticket it is for, on a `per_ticket` stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<u64>,
    /// The folder it runs in, when not its agent's own: a review, fix or nit round runs where
    /// the work it is about was done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<std::path::PathBuf>,
    /// The run ended, with a reply but a non-zero exit code: the chain waits for you to say
    /// whether the reply counts. An older Hakoniwa doesn't know this, and runs it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited: Option<ExitedAfterReply>,
}

/// A reviewer's call, from the `Verdict:` line that ends its reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Only nits are left: the work goes on, with them.
    Pass,
    /// Only nits are left, and they are worth a nit round. On a stage without one, a pass.
    PassWithNits,
    /// Something must be fixed first.
    Block,
}

impl Verdict {
    /// It lets the work go on: a pass, with nits or without.
    pub fn passes(self) -> bool {
        matches!(self, Verdict::Pass | Verdict::PassWithNits)
    }
}

/// The verdict in a reviewer's reply: its last line that starts with `Verdict:`, in any
/// case and markdown (`**Verdict:** block`). `None` when there is none, or it names
/// none of the verdicts. Only the exact words `pass with nits`, with or without one full
/// stop, are [`Verdict::PassWithNits`]: reviewers often write `pass — minor nits below`, and
/// that shouldn't cost a nit round.
pub fn verdict(reply: &str) -> Option<Verdict> {
    let line = verdict_words(reply)?;
    let words = line.trim_start_matches(|c: char| c.is_whitespace() || ":*_`".contains(c));
    if without_full_stop(words) == "pass with nits" {
        return Some(Verdict::PassWithNits);
    }
    let word = words.split(|c: char| !c.is_ascii_alphabetic()).next()?;
    let known = VERDICT_WORDS.iter().find(|(w, _)| *w == word);
    known.map(|&(_, verdict)| verdict)
}

/// `words` without the one full stop that may end them, before or after closing markdown.
fn without_full_stop(words: &str) -> &str {
    let words = words.strip_suffix('.').unwrap_or(words);
    words.trim_end_matches(['*', '_', '`'])
}

/// The first word of a verdict, in its forms, and the verdict it gives.
const VERDICT_WORDS: [(&str, Verdict); 7] = [
    ("pass", Verdict::Pass),
    ("passed", Verdict::Pass),
    ("passes", Verdict::Pass),
    ("block", Verdict::Block),
    ("blocked", Verdict::Block),
    ("blocks", Verdict::Block),
    ("blocking", Verdict::Block),
];

/// What follows `Verdict` on the reply's last line that starts with it, in lower case.
fn verdict_words(reply: &str) -> Option<String> {
    reply.lines().rev().find_map(|line| {
        let line = line.trim_matches(|c: char| c.is_whitespace() || "*_`#>-".contains(c));
        let rest = line
            .get(..7)?
            .eq_ignore_ascii_case("verdict")
            .then(|| &line[7..])?;
        Some(rest.to_ascii_lowercase())
    })
}

/// What a round of reviews comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgement {
    /// These reviewers gave no verdict, so you decide.
    Unclear(Vec<String>),
    /// These reviews `(reviewer, reply)` block it.
    Block(Vec<(String, String)>),
    /// It passes, with nits from these reviews `(reviewer, reply)`: those that passed with nits.
    Nits(Vec<(String, String)>),
    /// Every reviewer passed it.
    Pass,
}

/// What to do with a piece of work once its reviewers answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextStep {
    Pass,
    /// Wait for you, for this reason.
    Hold(String),
    /// Send it back with these reviews, as `(who, reply)`.
    Fix(Vec<(String, String)>),
    /// Send it back for its nit round, with the reviews that passed it with nits.
    Nits(Vec<(String, String)>),
}

/// The names in `reviews`, given as `(who, reply)`.
pub fn reviewers_of(reviews: &[(String, String)]) -> String {
    let names: Vec<&str> = reviews.iter().map(|(who, _)| who.as_str()).collect();
    names.join(", ")
}

/// Whose reviews a piece of work still waits for, for the log. `None` when `names` is empty:
/// every review is in.
pub fn awaited_note(names: &[String]) -> Option<String> {
    let (last, others) = names.split_last()?;
    Some(if others.is_empty() {
        format!("waiting for {last}'s review")
    } else {
        format!(
            "waiting for the reviews of {} and {last}",
            others.join(", ")
        )
    })
}

/// What follows a block with a fix round left: that round, unless the budget is spent.
fn blocked(blocking: Vec<(String, String)>, budget: BudgetState) -> NextStep {
    match budget {
        BudgetState::NotSpent => NextStep::Fix(blocking),
        BudgetState::Spent(unpriced) => {
            let by = reviewers_of(&blocking);
            let excl = unpriced.excluded(" (", ")");
            NextStep::Hold(format!(
                "blocked by {by}; no fix round, the budget{excl} is spent"
            ))
        }
    }
}

/// Why work is held after all `rounds` fix rounds it could get.
fn still_blocked(by: &str, rounds: u32) -> String {
    match rounds {
        0 => format!("blocked by {by}"),
        1 => format!("still blocked by {by} after 1 fix round"),
        n => format!("still blocked by {by} after {n} fix rounds"),
    }
}

/// Whether work is in and, when it is `reviewed`, its review settled.
fn is_finished(result: &Option<String>, review: &Review, reviewed: bool) -> bool {
    result.is_some() && (!reviewed || review.settled())
}

/// Who said something in a review thread. Filters and colours go by `id`, as names repeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Speaker {
    /// `None` in a state saved before version 3, which kept only reviewers' names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

impl Speaker {
    /// Whether it is the agent with this id, or, where only a name was saved, this name.
    pub fn is(&self, id: &str, name: &str) -> bool {
        self.id
            .as_deref()
            .map_or(self.name == name, |known| known == id)
    }
}

/// A reviewer's reply in a review round. Its verdict is [`verdict`] of its text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub by: Speaker,
    pub text: String,
}

/// A turn of a review thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Exchange {
    /// The worker's first result. `by` is `None` for a result saved before version 3.
    Work {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<Speaker>,
        text: String,
    },
    /// Review round `round` (from 1): the replies in so far, in the order they came.
    Review { round: u32, replies: Vec<Reply> },
    /// Fix round `round` (from 1): what the worker changed, or why a finding doesn't apply.
    Fix {
        round: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<Speaker>,
        text: String,
    },
    /// The nit round: the worker's answer to each nit, and the reviews it answered, as they
    /// were sent, since a later review may no longer mention them. Apart from `Fix`, so a
    /// nit round never reads as a fix round.
    Nits {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<Speaker>,
        text: String,
        nits: Vec<Reply>,
    },
}

/// The nits a piece of work was sent back with, and what its worker answered.
pub struct NitAnswer<'a> {
    pub by: Option<&'a Speaker>,
    pub text: &'a str,
    pub nits: &'a [Reply],
}

/// How a reviewed piece of work (the whole stage's, or one ticket's) stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// This round's reviews: `(reviewer, reply)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<(String, String)>,
    /// Every turn of its review, in order. Not `rounds`: that name is the count below, and
    /// `Review` is flattened into structs whose own fields it mustn't share names with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exchanges: Vec<Exchange>,
    /// Fix rounds done.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rounds: u32,
    /// Why the work waits for you: the loop couldn't settle it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// Every reviewer passed it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub passed: bool,
    /// It was held, and your Y let it go on: not passed, but settled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub accepted: bool,
    /// It had its nit round: set as the round starts, so a restart during it, or during the
    /// review after it, never starts a second. Left out when false, so a file saved by 0.10.0
    /// loads as "none yet" and one saved with the setting off is unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub nit_round: bool,
    /// Who fills each of its review slots. The same agents look at it again in later rounds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assigned: Vec<Assigned>,
    /// Its first review settled which slots it has, perhaps none: slots edited into the config
    /// later aren't for it. `assigned` alone can't say so, as it is empty too in a file saved
    /// before slots were kept, where work under review still needs its slots filled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub slots_filled: bool,
}

fn is_zero<N: Default + PartialEq>(n: &N) -> bool {
    *n == N::default()
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Review {
    /// Takes in the worker's answer to the nits of this round's reviews, kept with the
    /// replies that passed with nits.
    pub fn nits_in(&mut self, by: Speaker, text: String) {
        let replies = self.exchanges.iter().rev().find_map(|turn| match turn {
            Exchange::Review { replies, .. } => Some(replies),
            _ => None,
        });
        let with_nits = |r: &&Reply| verdict(&r.text) == Some(Verdict::PassWithNits);
        let nits = replies.into_iter().flatten().filter(with_nits).cloned();
        self.exchanges.push(Exchange::Nits {
            by: Some(by),
            text,
            nits: nits.collect(),
        });
    }

    /// What its nit round came to, once the worker answered: it has one at most.
    pub fn nit_answer(&self) -> Option<NitAnswer<'_>> {
        self.exchanges.iter().find_map(|turn| match turn {
            Exchange::Nits { by, text, nits } => Some(NitAnswer {
                by: by.as_ref(),
                text,
                nits,
            }),
            _ => None,
        })
    }

    /// Who handed in some of the work, once for each time: its first result, a fix or the
    /// answers to its nits.
    pub fn authors(&self) -> impl Iterator<Item = &Speaker> {
        self.exchanges.iter().filter_map(|turn| match turn {
            Exchange::Work { by, .. } | Exchange::Fix { by, .. } | Exchange::Nits { by, .. } => {
                by.as_ref()
            }
            Exchange::Review { .. } => None,
        })
    }

    /// Its nit round started, and the worker hasn't answered yet.
    fn answering_nits(&self) -> bool {
        self.nit_round && self.nit_answer().is_none()
    }

    /// Takes in a reviewer's reply: into the findings, and into the round under way, which the
    /// first reply opens. A round is `rounds + 1`: the one after the fix rounds done.
    pub fn reply_in(&mut self, by: Speaker, text: String) {
        self.findings.push((by.name.clone(), text.clone()));
        let round = self.rounds + 1;
        let reply = Reply { by, text };
        match self.exchanges.last_mut() {
            Some(Exchange::Review { round: r, replies }) if *r == round => replies.push(reply),
            _ => self.exchanges.push(Exchange::Review {
                round,
                replies: vec![reply],
            }),
        }
    }

    /// The thread of work saved before version 3, which kept only `result` (the first result
    /// and each fix reply, merged) and the last round's findings: the merged result as one
    /// turn, then those findings as round `rounds + 1`, or `rounds` while a fix runs (it was
    /// counted as it started). The merged text isn't split, as its parts can't be told apart
    /// for sure. Work no reviewer answered for has no thread.
    fn thread_before_v3(&mut self, result: Option<&String>, fixing: bool) {
        let Some(result) = result.filter(|_| !self.findings.is_empty()) else {
            return;
        };
        let replies = self.findings.iter().map(|(name, text)| Reply {
            by: Speaker {
                id: None,
                name: name.clone(),
            },
            text: text.clone(),
        });
        self.exchanges = vec![
            Exchange::Work {
                by: None,
                text: result.clone(),
            },
            Exchange::Review {
                round: self.rounds + u32::from(!fixing),
                replies: replies.collect(),
            },
        ];
    }

    /// The review slots it was given at its first review; `None` before that.
    pub fn slots(&self) -> Option<&[Assigned]> {
        self.slots_filled.then_some(&self.assigned)
    }

    /// Keeps who fills its slots, for its later rounds.
    pub fn assign(&mut self, slots: Vec<Assigned>) {
        self.assigned = slots;
        self.slots_filled = true;
    }

    /// The role `agent` (an id) reviews it as, when they fill one of its slots.
    pub fn role_of(&self, agent: &str) -> Option<&str> {
        let assigned = self.assigned.iter().find(|a| a.agent == agent)?;
        Some(&assigned.slot.role)
    }

    /// Which run of its kind starts now, from 1: a fix run's fix round, or for a review the
    /// round after the fix rounds done. The review after a nit round is in the round of the
    /// one before it. A piece of work is worked once and has one nit round at most.
    pub fn round_of(&self, kind: RunKind) -> u32 {
        match kind {
            RunKind::Work | RunKind::Nits => 1,
            RunKind::Review => self.rounds + 1,
            RunKind::Fix => self.rounds,
        }
    }

    /// No reviewer still has to answer for it.
    pub fn settled(&self) -> bool {
        self.passed || self.accepted || self.held.is_some()
    }

    /// What follows this round of reviews, by the first of these that holds:
    ///
    /// - a review has no verdict: you decide;
    /// - one blocks: a fix round while `stage.max_fix_rounds` has one left, else you decide;
    /// - one passes with nits, on a stage with `nit_round`, and the work had no nit round
    ///   yet: the nit round;
    /// - otherwise it passes, with any nits.
    ///
    /// While the budget is spent no fix round starts (you decide, told which harnesses' usage
    /// the budget leaves out) and no nit round (it passes).
    pub fn next_step(&self, stage: &PipelineStageConfig, budget: BudgetState) -> NextStep {
        match self.judge() {
            Judgement::Unclear(who) => {
                NextStep::Hold(format!("no verdict from {}", who.join(", ")))
            }
            Judgement::Block(blocking) => self.after_block(blocking, stage.max_fix_rounds, budget),
            Judgement::Nits(nits) if self.nit_round_due(stage, budget) => NextStep::Nits(nits),
            Judgement::Nits(_) | Judgement::Pass => NextStep::Pass,
        }
    }

    /// What follows a block: a fix round while one of `max_rounds` is left, else you decide.
    fn after_block(
        &self,
        blocking: Vec<(String, String)>,
        max_rounds: u32,
        budget: BudgetState,
    ) -> NextStep {
        if self.rounds >= max_rounds {
            return NextStep::Hold(still_blocked(&reviewers_of(&blocking), max_rounds));
        }
        blocked(blocking, budget)
    }

    /// Whether nits would get a nit round: the stage has them, the work had none yet, and
    /// the budget isn't spent.
    fn nit_round_due(&self, stage: &PipelineStageConfig, budget: BudgetState) -> bool {
        stage.nit_round && !self.nit_round && budget == BudgetState::NotSpent
    }

    /// The round's verdict, from the first of these that holds: a review without a verdict
    /// (you decide), a block, nits, or else every reviewer passed it.
    pub fn judge(&self) -> Judgement {
        let with = |wanted: Option<Verdict>| -> Vec<(String, String)> {
            let found = self.findings.iter().filter(|(_, r)| verdict(r) == wanted);
            found.cloned().collect()
        };
        let unclear = with(None);
        if !unclear.is_empty() {
            return Judgement::Unclear(unclear.into_iter().map(|(who, _)| who).collect());
        }
        let blocking = with(Some(Verdict::Block));
        if !blocking.is_empty() {
            return Judgement::Block(blocking);
        }
        let nits = with(Some(Verdict::PassWithNits));
        if nits.is_empty() {
            Judgement::Pass
        } else {
            Judgement::Nits(nits)
        }
    }
}

/// A reviewed piece of a stage's work and its whole review: the stage's own, or a ticket's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<Ticket>,
    pub review: Review,
    /// Why the ticket is out of the stage, as on [`TicketRun::failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

/// How a reviewed piece of work stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Reviewing,
    /// Back with its worker, for fix round [`Review::rounds`].
    Fixing,
    /// Back with its worker, for its nit round: nothing blocks it.
    AnsweringNits,
    /// Waits for you.
    Held,
    Passed,
    /// Was held, and you let it go on.
    Accepted,
    Failed,
    /// Its pipeline ended before it was settled.
    Stopped,
}

impl Thread {
    /// How the work stands; `live` while its stage still runs.
    pub fn standing(&self, live: bool) -> Standing {
        let review = &self.review;
        // A fix round is counted as it starts, so then the last reviews are of the one before.
        let sent_back = matches!(
            review.exchanges.last(),
            Some(Exchange::Review { round, .. }) if *round <= review.rounds
        );
        let first_that_holds = [
            (self.failed.is_some(), Standing::Failed),
            (review.passed, Standing::Passed),
            (review.accepted, Standing::Accepted),
            (!live, Standing::Stopped),
            (review.held.is_some(), Standing::Held),
            (sent_back, Standing::Fixing),
            (review.answering_nits(), Standing::AnsweringNits),
        ];
        let found = first_that_holds.into_iter().find(|(holds, _)| *holds);
        found.map_or(Standing::Reviewing, |(_, standing)| standing)
    }

    /// Who did the work, unless it was saved before version 3.
    pub fn worker(&self) -> Option<&Speaker> {
        self.review.exchanges.iter().find_map(|turn| match turn {
            Exchange::Work { by, .. } => by.as_ref(),
            _ => None,
        })
    }

    /// Only what you decide on it from: the latest reviews. Where they left it held, those that
    /// don't pass it, after the worker's latest reply to a review (a fix round's or the nit
    /// round's, whichever came last).
    pub fn cut_to_decision(mut self) -> Self {
        let held = self.review.held.is_some();
        let turns = &self.review.exchanges;
        let latest = |wanted: fn(&Exchange) -> bool| turns.iter().rfind(|t| wanted(t)).cloned();
        let answer = |t: &Exchange| matches!(t, Exchange::Fix { .. } | Exchange::Nits { .. });
        let fix = latest(answer).filter(|_| held);
        let mut reviews = latest(|t| matches!(t, Exchange::Review { .. }));
        if let Some(Exchange::Review { replies, .. }) = &mut reviews {
            replies.retain(|r| !held || !verdict(&r.text).is_some_and(Verdict::passes));
        }
        self.review.exchanges = fix.into_iter().chain(reviews).collect();
        self
    }

    /// Everyone who said something in it, once for each time.
    pub fn speakers(&self) -> impl Iterator<Item = &Speaker> {
        self.review.exchanges.iter().flat_map(|turn| match turn {
            Exchange::Work { by, .. } | Exchange::Fix { by, .. } | Exchange::Nits { by, .. } => {
                by.iter().collect::<Vec<_>>()
            }
            Exchange::Review { replies, .. } => replies.iter().map(|r| &r.by).collect(),
        })
    }
}

/// A stage's review threads, under the stage's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageThreads {
    pub stage: String,
    pub threads: Vec<Thread>,
}

/// A ticket for a `per_ticket` stage: an open issue or, with `tickets = "local"`, a ticket
/// file. It is ready for an agent, or its input named it and it passed the guards in
/// [`crate::guards`] or [`crate::plans`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub number: u64,
    pub title: String,
    /// The issues it was filed under.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<u64>,
    /// Whether it was picked up without the `ready-for-agent` label, because its input
    /// named it. Left out when false, so files saved by 0.10.0 load unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unlabelled: bool,
    /// The open issues that block it; `None` when that isn't known (an older `gh`, an issue on
    /// GitLab, or a ticket saved before this was kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_blockers: Option<OpenBlockers>,
    /// What only a ticket read from a file has. `None` for an issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalTicket>,
}

/// Where a local ticket comes from, and what its file says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTicket {
    /// The name of the feature's folder. Ticket numbers are only unique within a feature.
    pub feature: String,
    /// The ticket's file, as a full path: agents work in other folders.
    pub file: PathBuf,
    pub text: String,
    /// Its unfinished blockers with their statuses, as a reason names them.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub waits_for: String,
}

impl LocalTicket {
    /// The feature's spec, next to the folder its tickets are in.
    pub fn spec(&self) -> PathBuf {
        let feature = self.file.parent().and_then(Path::parent);
        feature.unwrap_or(Path::new("")).join("spec.md")
    }
}

/// Which ticket: an issue by its number, or a local ticket by its feature and number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TicketRef<'a> {
    pub feature: Option<&'a str>,
    pub number: u64,
}

impl TicketRef<'_> {
    /// `#12` for an issue, `ticket 2` for a local ticket: GitHub would link a `#2` to an issue
    /// that has nothing to do with it.
    pub fn label(&self) -> String {
        match self.feature {
            Some(_) => format!("ticket {}", self.number),
            None => format!("#{}", self.number),
        }
    }

    /// `issue-12` or `plan-auth-2`: the name of its worktree's folder.
    pub fn unit(&self) -> String {
        match self.feature {
            Some(feature) => format!("plan-{feature}-{}", self.number),
            None => format!("issue-{}", self.number),
        }
    }

    /// The branch its work is on.
    pub fn branch(&self) -> String {
        format!("hakoniwa/{}", self.unit())
    }

    /// The last line of a commit of its work.
    pub fn trailer(&self) -> String {
        match self.feature {
            Some(feature) => format!("Plan: {feature} {}", self.label()),
            None => format!("Refs {}", self.label()),
        }
    }
}

/// The issue with this number.
impl From<u64> for TicketRef<'_> {
    fn from(number: u64) -> Self {
        Self {
            feature: None,
            number,
        }
    }
}

/// The open tickets that block a ticket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenBlockers {
    /// Those in the ticket's own repository.
    pub here: Vec<u64>,
    /// How many are in other repositories. Their numbers aren't kept, as `#5` there is not
    /// `#5` here.
    #[serde(default)]
    pub elsewhere: usize,
}

impl OpenBlockers {
    pub fn count(&self) -> usize {
        self.here.len() + self.elsewhere
    }
}

impl Ticket {
    pub fn name(&self) -> TicketRef<'_> {
        TicketRef {
            feature: self.local.as_ref().map(|l| l.feature.as_str()),
            number: self.number,
        }
    }

    /// `#12` or `ticket 2`.
    pub fn label(&self) -> String {
        self.name().label()
    }

    /// `#12 Add a parser` or `auth ticket 2: Add retry`: the ticket in prompts, logs and the
    /// stage's hand-on.
    pub fn heading(&self) -> String {
        let (label, title) = (self.label(), self.title.trim());
        match &self.local {
            Some(local) => format!("{} {label}: {title}", local.feature),
            None => format!("{label} {title}"),
        }
    }

    /// `text` as Hakoniwa may write it to `forge` about this ticket. A local ticket has nothing
    /// to do with the issues its text names, so none may be linked or closed from there.
    pub fn on_forge(&self, forge: Forge, text: &str) -> String {
        match self.local {
            Some(_) => crate::issues::without_references(forge, text),
            None => text.to_string(),
        }
    }

    /// Whether it is issue `n`, or was filed under it.
    pub fn belongs_to(&self, n: u64) -> bool {
        self.number == n || self.parents.contains(&n)
    }
}

/// The `ready` tickets a chain works: when its input named issues, those issues and the
/// tickets filed directly under them; when it named none, the whole backlog.
pub fn choose_tickets(ready: Vec<Ticket>, named: &BTreeSet<u64>) -> Vec<Ticket> {
    let whole_backlog = named.is_empty();
    let chosen = |t: &Ticket| whole_backlog || named.iter().any(|&n| t.belongs_to(n));
    ready.into_iter().filter(chosen).collect()
}

/// The question about the `unlabelled` tickets: it names each, and says what `N` still works
/// when there are tickets `left` without them.
pub fn unlabelled_question(unlabelled: &[Ticket], left: &[Ticket]) -> String {
    let headings: Vec<String> = unlabelled.iter().map(Ticket::heading).collect();
    let (is, it) = if unlabelled.len() == 1 {
        ("isn't", "it")
    } else {
        ("aren't", "them")
    };
    let label = crate::tickets::READY_LABEL;
    let mut question = format!(
        "{} {is} labelled {label}. Work {it} anyway?",
        headings.join(", ")
    );
    if !left.is_empty() {
        question.push_str(&format!(" N works only {}.", labels(left)));
    }
    question
}

/// `#1, #2`, or `ticket 1, ticket 2`.
pub fn labels(tickets: &[Ticket]) -> String {
    let labels: Vec<String> = tickets.iter().map(Ticket::label).collect();
    labels.join(", ")
}

/// The `named` issues that none of the `chosen` tickets belongs to.
pub fn without_tickets(named: &BTreeSet<u64>, chosen: &[Ticket]) -> Vec<u64> {
    let missing = |n: &u64| !chosen.iter().any(|t| t.belongs_to(*n));
    named.iter().copied().filter(missing).collect()
}

/// A `per_ticket` stage's ticket and how far it got.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRun {
    #[serde(flatten)]
    pub ticket: Ticket,
    /// The tag of its run while that is out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// What its run handed back; set once it is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// How its review stands, on a stage with reviewers.
    #[serde(flatten)]
    pub review: Review,
    /// On a `ship` stage: the branch it was shipped on and its pull request, once open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// With `[worktrees]`: the ticket's own worktree, where all its runs work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    /// Whether the worktree's setup finished. Until it has, no agent works in it, so a
    /// restart can safely make it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub setup_completed: bool,
    /// The tag of the worktree request it is waiting for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparing: Option<String>,
    /// Its slot: which block of ports (and names) it uses. Kept across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    /// Exactly the env every run for it gets (`HAKONIWA_TICKET`, its ports, …).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// On a parallel stage: the pool agent that took it. Its fix rounds go back to them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// On a parallel stage: why it is out of the stage (its run failed, or the budget was
    /// spent before it started). The other tickets go on; you decide at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

impl TicketRun {
    /// Its work is in and, on a `reviewed` stage, no reviewer still has to answer for it.
    pub fn finished(&self, reviewed: bool) -> bool {
        is_finished(&self.result, &self.review, reviewed)
    }

    /// Nothing more happens to it before the stage goes on: it is finished, or failed.
    pub fn is_through(&self, reviewed: bool) -> bool {
        self.failed.is_some() || self.finished(reviewed)
    }

    /// On a parallel stage: no agent took it, and nothing went wrong with it.
    pub fn untouched(&self) -> bool {
        self.agent.is_none() && self.failed.is_none()
    }

    /// Untouched, and still to do.
    pub fn unstarted(&self, reviewed: bool) -> bool {
        self.untouched() && !self.finished(reviewed)
    }

    /// Whether agent `id` still works on it.
    fn is_with(&self, id: &str) -> bool {
        self.agent.as_deref() == Some(id) && self.failed.is_none() && self.result.is_none()
    }

    /// A ticket not started yet.
    pub fn new(ticket: Ticket) -> Self {
        Self {
            ticket,
            tag: None,
            result: None,
            review: Review::default(),
            branch: None,
            pr: None,
            worktree: None,
            setup_completed: false,
            preparing: None,
            slot: None,
            env: std::collections::BTreeMap::new(),
            agent: None,
            failed: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineState {
    pub v: u32,
    /// When it started, in Unix milliseconds, kept across restarts. `None` in a state saved
    /// before pipelines had one: such a pipeline isn't recorded in `metrics.jsonl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// What `/pipeline <input>` was started with.
    pub input: String,
    /// The current stage, as an index into the configured stages.
    pub stage: usize,
    /// The stage it started from (`/pipeline --from`): the ones before it are skipped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub first: usize,
    pub phase: Phase,
    /// What each finished stage handed on, in order. A skipped stage handed on nothing.
    pub outputs: Vec<String>,
    /// The current stage's own result, once its agent finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// How the review of the current stage's result stands (a `per_ticket` stage's
    /// tickets are reviewed one by one, each in its own).
    #[serde(flatten)]
    pub review: Review,
    /// Runs still out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Pending>,
    /// Runs that start once their ticket's worktree is ready (their tags are placeholders).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<Pending>,
    /// Slots found with a port something outside Hakoniwa listens on: not handed out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy_slots: Vec<u32>,
    /// A `per_ticket` stage's tickets, once listed, in the order they are worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tickets: Option<Vec<TicketRun>>,
    /// The tag of the ticket list a `per_ticket` stage is waiting for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing: Option<String>,
    /// Why the ticket list was no use, while you decide whether to try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_error: Option<String>,
    /// The chosen tickets, while you're asked whether to work the unlabelled ones among them.
    /// Kept apart from `tickets`: a chain with tickets counts as working them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub awaiting: Vec<Ticket>,
    /// On a `ship` stage: the tag of the git work it is waiting for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipping: Option<String>,
    /// Which ticket couldn't be shipped and why, while you decide whether to try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ship_error: Option<String>,
    /// On a `ship` stage: the default branch, once the folder is ready for the first ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// The last parallel stage's integration, once it started; later stages that don't
    /// work tickets run in its worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<Integration>,
    /// The review threads of the stages finished, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive: Vec<StageThreads>,
    /// Makes each run's tag unique.
    pub serial: u64,
}

impl PipelineState {
    pub fn new(input: &str) -> Self {
        Self {
            v: STATE_VERSION,
            id: None,
            input: input.trim().to_string(),
            stage: 0,
            first: 0,
            phase: Phase::Main,
            outputs: Vec::new(),
            result: None,
            review: Review::default(),
            waiting: Vec::new(),
            parked: Vec::new(),
            busy_slots: Vec::new(),
            tickets: None,
            listing: None,
            list_error: None,
            awaiting: Vec::new(),
            shipping: None,
            ship_error: None,
            default_branch: None,
            integration: None,
            archive: Vec::new(),
            serial: 0,
        }
    }

    /// A chain that skips the stages before `first`.
    pub fn starting_at(first: usize, input: &str) -> Self {
        Self {
            stage: first,
            first,
            outputs: vec![String::new(); first],
            ..Self::new(input)
        }
    }

    /// A new tag for a run of the current stage. With the pipeline's id in it, no other
    /// pipeline's run has the same.
    pub fn next_tag(&mut self) -> String {
        self.serial += 1;
        let id = self.id.map_or(String::new(), |id| format!("{id}:"));
        format!("{TAG_PREFIX}{id}{}:{}", self.stage, self.serial)
    }

    /// Forgets the stage before's work, for the next one. A stage that works tickets makes
    /// an integration of its own; another may run in the one before's.
    pub fn begin_stage(&mut self, per_ticket: bool) {
        self.phase = Phase::Main;
        self.result = None;
        self.review = Review::default();
        self.tickets = None;
        self.listing = None;
        self.list_error = None;
        self.ship_error = None;
        self.awaiting = Vec::new();
        if per_ticket {
            self.integration = None;
        }
    }

    /// Why the ticket list was no use, for the question and the log.
    pub fn list_failure(&self) -> String {
        let why = self.list_error.as_deref();
        why.unwrap_or("couldn't list tickets").to_string()
    }

    /// Which ticket couldn't be shipped and why, for the question and the log.
    pub fn ship_failure(&self, forge: Forge) -> String {
        let why = self.ship_error.clone();
        why.unwrap_or_else(|| format!("couldn't open a {}", forge.request()))
    }

    /// What the chain waits for you to answer, or else where it is.
    pub fn asking(&self) -> Phase {
        self.exited_run().map_or(self.phase, |_| Phase::Exited)
    }

    /// The run you are asked about because it exited after its reply: the first that did.
    pub fn exited_run(&self) -> Option<(&Pending, &ExitedAfterReply)> {
        let mut exited = self.waiting.iter();
        exited.find_map(|run| Some((run, run.exited.as_ref()?)))
    }

    /// Takes the run that [`Self::exited_run`] names, once you answered.
    pub fn take_exited_run(&mut self) -> Option<(Pending, ExitedAfterReply)> {
        let at = self.waiting.iter().position(|run| run.exited.is_some())?;
        let mut run = self.waiting.remove(at);
        let exited = run.exited.take()?;
        Some((run, exited))
    }

    /// Takes the run tagged `tag`, which ended just now.
    pub fn take_ended_run(&mut self, tag: &str) -> Option<Pending> {
        let ended = |run: &Pending| run.tag == tag && run.exited.is_none();
        let at = self.waiting.iter().position(ended)?;
        Some(self.waiting.remove(at))
    }

    /// Takes the runs that were out, and those waiting for a worktree, to start them again.
    /// One that ended and waits for your answer stays.
    pub fn take_runs(&mut self) -> Vec<Pending> {
        let (ended, mut runs) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|run| run.exited.is_some());
        self.waiting = ended;
        runs.append(&mut self.parked);
        for t in self.tickets.iter_mut().flatten() {
            t.preparing = None;
        }
        runs
    }

    /// Takes the runs that waited for ticket `n`'s worktree.
    pub fn take_parked(&mut self, n: u64) -> Vec<Pending> {
        let parked = std::mem::take(&mut self.parked);
        let (runs, rest) = parked.into_iter().partition(|p| p.ticket == Some(n));
        self.parked = rest;
        runs
    }

    /// Whether some of the stage's work is still out: a run, a worktree or git.
    pub fn is_out(&self) -> bool {
        !self.waiting.is_empty()
            || !self.parked.is_empty()
            || self.listing.is_some()
            || self.shipping.is_some()
    }

    /// Whether all of the stage's work is in and, on a `reviewed` stage, reviewed.
    pub fn is_finished(&self, reviewed: bool) -> bool {
        match &self.tickets {
            Some(tickets) => tickets.iter().all(|t| t.finished(reviewed)),
            None => is_finished(&self.result, &self.review, reviewed),
        }
    }

    /// Whether agent `id` works on a ticket. Reviewing one doesn't count.
    pub fn is_working(&self, id: &str) -> bool {
        let works = |p: &Pending| {
            let working = [RunKind::Work, RunKind::Fix, RunKind::Nits];
            p.agent == id && p.kind.is_some_and(|k| working.contains(&k))
        };
        self.tickets.iter().flatten().any(|t| t.is_with(id))
            || self.waiting.iter().chain(&self.parked).any(works)
    }

    /// How many of the pipeline's runs an agent has that haven't ended, of any kind, those
    /// waiting for a worktree included.
    pub fn load(&self, id: &str) -> usize {
        let runs = self.waiting.iter().chain(&self.parked);
        runs.filter(|run| run.agent == id).count()
    }

    /// The ids of the agents whose review of a piece of the stage's work is still out, in the
    /// order they were asked.
    pub fn reviewers_out(&self, ticket: Option<u64>) -> Vec<&str> {
        let reviews = |p: &&Pending| p.kind == Some(RunKind::Review) && p.ticket == ticket;
        let out = self.waiting.iter().filter(reviews);
        out.map(|p| p.agent.as_str()).collect()
    }

    pub fn ticket(&self, n: u64) -> Option<&TicketRun> {
        self.tickets.iter().flatten().find(|t| t.ticket.number == n)
    }

    /// Ticket `n` of the current stage: `#12`, or `ticket 2` when it is a local one.
    pub fn label_of(&self, n: u64) -> String {
        self.ticket(n)
            .map_or_else(|| TicketRef::from(n).label(), |t| t.ticket.label())
    }

    /// [`PipelineState::label_of`] each of `numbers`, in order.
    pub fn labels_of(&self, numbers: &[u64]) -> String {
        let labels: Vec<String> = numbers.iter().map(|n| self.label_of(*n)).collect();
        labels.join(", ")
    }

    /// The feature the stage's tickets belong to, when they are local: a stage works one.
    pub fn feature(&self) -> Option<&str> {
        let ticket = &self.tickets.iter().flatten().next()?.ticket;
        ticket.name().feature
    }

    pub fn ticket_mut(&mut self, n: u64) -> Option<&mut TicketRun> {
        let mut tickets = self.tickets.iter_mut().flatten();
        tickets.find(|t| t.ticket.number == n)
    }

    /// Counts a fix round of a piece of the stage's work, and returns which it is.
    pub fn next_round(&mut self, ticket: Option<u64>) -> Option<u32> {
        if ticket.is_none() {
            self.phase = Phase::Main;
        }
        let (_, review) = self.unit_mut(ticket)?;
        review.rounds += 1;
        Some(review.rounds)
    }

    /// Starts the nit round of a piece of the stage's work: it can have no other.
    pub fn start_nit_round(&mut self, ticket: Option<u64>) -> Option<()> {
        if ticket.is_none() {
            self.phase = Phase::Main;
        }
        let (_, review) = self.unit_mut(ticket)?;
        review.nit_round = true;
        Some(())
    }

    /// The slot for ticket `n`'s worktree: its own, or the first free one. A slot is held by
    /// every ticket of the stage with a worktree not yet removed: a removed one gives its
    /// slot back.
    pub fn slot_for(&self, n: u64) -> Option<u32> {
        let own = self.ticket(n)?.slot;
        let tickets = self.tickets.iter().flatten().filter_map(|t| t.slot);
        let held: Vec<u32> = tickets
            .chain(self.integration.as_ref().and_then(|ig| ig.slot))
            .chain(self.busy_slots.iter().copied())
            .collect();
        own.or_else(|| (0..).find(|s| !held.contains(s)))
    }

    /// The branch the next shipped ticket goes on top of: the last one's, or the default one.
    pub fn base_branch(&self) -> Option<String> {
        self.last_shipped()
            .and_then(|t| t.branch.clone())
            .or_else(|| self.default_branch.clone())
    }

    /// Keeps the default branch's name from the first worktree that found it out.
    pub fn learn_default_branch(&mut self, ready: &crate::worktrees::Ready) {
        if self.default_branch.is_none() {
            self.default_branch = ready.default_branch.clone();
        }
    }

    /// A `per_ticket` stage's result: each ticket's, under its heading.
    pub fn tickets_result(&self, forge: Forge) -> String {
        self.tickets
            .iter()
            .flatten()
            .map(|t| {
                let done = t.result.as_deref().unwrap_or("").trim();
                let mut out = format!("## {}\n{done}", t.ticket.heading());
                if let Some(why) = &t.failed {
                    let gap = if done.is_empty() { "" } else { "\n\n" };
                    out.push_str(&format!("{gap}Not done: {why}"));
                }
                push_reviews(&mut out, &t.review.findings);
                if let Some(pr) = &t.pr {
                    out.push_str(&format!("\n\n{}: {pr}", forge.request_label()));
                }
                out
            })
            .chain(self.integration_note())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The integration's section of a parallel stage's result, once it is done.
    pub fn integration_note(&self) -> Option<String> {
        let ig = self.integration.as_ref()?;
        let mut out = match ig.sha.as_deref() {
            Some(sha) => format!(
                "## Integration\nOn {} at {}: ",
                crate::worktrees::INTEGRATION_BRANCH,
                &sha[..sha.len().min(12)]
            ),
            // Every ticket was left out: nothing was integrated.
            None if !ig.skipped.is_empty() => "## Integration\n".to_string(),
            None => return None,
        };
        out.push_str(&merged_note(&self.labels_of(&ig.merged)));
        let skipped = self.labels_of(&ig.skipped);
        out.push_str(&skipped_note(&skipped, self.feature().is_some()));
        out.push_str(&suite_note(ig.test.as_deref()));
        Some(out)
    }

    /// On a `ship` stage: the ticket being worked on, the first without a pull request.
    pub fn current_ticket(&self) -> Option<&TicketRun> {
        self.tickets.iter().flatten().find(|t| t.pr.is_none())
    }

    /// On a `ship` stage: the last ticket shipped, whose branch the next one stacks on.
    pub fn last_shipped(&self) -> Option<&TicketRun> {
        self.tickets.iter().flatten().rev().find(|t| t.pr.is_some())
    }

    /// What the current stage hands on: its result and the reviewers' findings.
    pub fn stage_output(&self) -> String {
        let mut out = self.result.clone().unwrap_or_default().trim().to_string();
        push_reviews(&mut out, &self.review.findings);
        out
    }

    /// The result and review of a piece of the current stage's work: the whole stage's
    /// (`None`), or a ticket's.
    pub fn unit_mut(&mut self, ticket: Option<u64>) -> Option<(&mut Option<String>, &mut Review)> {
        match ticket {
            None => Some((&mut self.result, &mut self.review)),
            Some(n) => self.ticket_mut(n).map(|t| (&mut t.result, &mut t.review)),
        }
    }

    /// The current stage's review threads: its own, then its tickets', in order. Only work
    /// handed in on a reviewed stage has one.
    pub fn threads(&self) -> Vec<Thread> {
        let own = Thread {
            ticket: None,
            review: self.review.clone(),
            failed: None,
        };
        let tickets = self.tickets.iter().flatten().map(|t| Thread {
            ticket: Some(t.ticket.clone()),
            review: t.review.clone(),
            failed: t.failed.clone(),
        });
        std::iter::once(own)
            .chain(tickets)
            .filter(|t| !t.review.exchanges.is_empty())
            .collect()
    }

    /// Gives the work of a state saved before version 3 its threads.
    fn threads_before_v3(&mut self) {
        let fixing = |ticket: Option<u64>| {
            let fix = |p: &Pending| p.kind == Some(RunKind::Fix) && p.ticket == ticket;
            self.waiting.iter().chain(&self.parked).any(fix)
        };
        let own = fixing(None);
        let tickets: Vec<bool> = self
            .tickets
            .iter()
            .flatten()
            .map(|t| fixing(Some(t.ticket.number)))
            .collect();
        self.review.thread_before_v3(self.result.as_ref(), own);
        for (t, fixing) in self.tickets.iter_mut().flatten().zip(tickets) {
            t.review.thread_before_v3(t.result.as_ref(), fixing);
        }
    }

    /// Keeps the current stage's review threads, under its name `stage`, before the next
    /// stage forgets its work.
    pub fn archive_stage(&mut self, stage: &str) {
        let threads = self.threads();
        if !threads.is_empty() {
            self.archive.push(StageThreads {
                stage: stage.to_string(),
                threads,
            });
        }
    }

    /// Your Y on held work: each held piece of it reads accepted, and none is held any more. A
    /// failed ticket stays failed.
    pub fn accept_held(&mut self) {
        let tickets = self.tickets.iter_mut().flatten();
        let reviews = tickets
            .filter(|t| t.failed.is_none())
            .map(|t| &mut t.review);
        for review in std::iter::once(&mut self.review).chain(reviews) {
            if review.held.take().is_some() {
                review.accepted = true;
            }
        }
    }

    /// The current stage's work that came back with no reply and that no reviewer looked at:
    /// the whole stage's (`None`), or tickets.
    ///
    /// Nobody can say what became of it: a harness can cut a run off and still exit with 0, as
    /// `agy` does when a headless run needs a permission. Reviewed work doesn't count, as its
    /// verdict comes from the work itself; nor does a ticket that failed, or a stage that had
    /// no tickets to work.
    pub fn unanswered(&self) -> Vec<Option<&Ticket>> {
        let silent = |result: &Option<String>, review: &Review| {
            let blank = result.as_deref().is_some_and(|r| r.trim().is_empty());
            blank && review.exchanges.is_empty()
        };
        match &self.tickets {
            None if silent(&self.result, &self.review) => vec![None],
            None => Vec::new(),
            Some(tickets) => tickets
                .iter()
                .filter(|t| t.failed.is_none() && silent(&t.result, &t.review))
                .map(|t| Some(&t.ticket))
                .collect(),
        }
    }

    /// Why each held piece of the current stage's work waits for you: `(what, why)`.
    pub fn held(&self) -> Vec<(Option<&Ticket>, &str)> {
        let mut out: Vec<_> = self
            .review
            .held
            .as_deref()
            .map(|why| (None, why))
            .into_iter()
            .collect();
        for t in self.tickets.iter().flatten() {
            if let Some(why) = t.failed.as_deref().or(t.review.held.as_deref()) {
                out.push((Some(&t.ticket), why));
            }
        }
        out
    }
}

/// What a `ship` stage's agent is told about the git work, after its ticket's prompt.
pub fn ship_note(forge: Forge) -> String {
    let request = forge.request();
    format!(
        "Hakoniwa commits, pushes and opens the {request} for this ticket once your work passes \
         review. Leave your changes in this folder (committing them is fine), and don't switch \
         branches, push or open a {request} yourself."
    )
}

/// What a reviewer of a `ship` stage's ticket is told about where its changes are.
pub fn ship_review_note(base_branch: &str) -> String {
    format!(
        "The ticket's changes are everything since origin/{base_branch}, committed or not \
         (git diff origin/{base_branch})."
    )
}

/// The body of a ticket's pull request: it closes the issue (or holds the text of the local
/// ticket), says what the work did and what its reviewers said, and, when it is stacked, what
/// to merge first. `why` comes before what the work did.
pub fn pr_body(
    forge: Forge,
    t: &TicketRun,
    goal: &str,
    why: &Reason,
    stacked_on: Option<&TicketRun>,
) -> String {
    let note = stacked_on.map(|prev| {
        format!(
            "Stacked on {}{} (`{}`): merge that first. {}",
            // The link alone names an issue's; a local ticket's number is nowhere on GitHub.
            match prev.ticket.local {
                Some(_) => format!("{}, ", prev.ticket.label()),
                None => String::new(),
            },
            prev.pr.as_deref().unwrap_or("the ticket before"),
            prev.branch.as_deref().unwrap_or("?"),
            after_the_merge(forge),
        )
    });
    body_with(forge, t, goal, why, note)
}

/// What becomes of a stacked request once the one below it is merged.
fn after_the_merge(forge: Forge) -> &'static str {
    match forge {
        Forge::Github => {
            "When its branch is deleted after the merge, GitHub moves this pull request onto the \
             branch it merged into."
        }
        Forge::Gitlab => {
            "When the merge deletes its branch, GitLab moves this merge request onto the branch \
             it merged into. A branch deleted later doesn't move it."
        }
    }
}

/// The body of a pull request for a ticket worked in parallel: into the default branch, with
/// the order the integrated tickets merge in and how the suite went on all of them.
pub fn integrated_pr_body(
    forge: Forge,
    t: &TicketRun,
    goal: &str,
    why: &Reason,
    ig: &Integration,
) -> String {
    let feature = t.ticket.name().feature;
    let labels = ig
        .merged
        .iter()
        .map(|&number| TicketRef { feature, number }.label());
    let order = labels.collect::<Vec<_>>().join(", ");
    let sha = ig.sha.as_deref().unwrap_or("?");
    let sha = &sha[..sha.len().min(12)];
    let suite = match ig.test.as_deref() {
        Some("passed") => "The full suite passed on all of them together.".to_string(),
        Some(t) if t.starts_with("failed") => format!(
            "The full suite failed on all of them together ({}); the pipeline was told to go on \
             anyway.",
            t.trim_start_matches("failed: ")
                .lines()
                .next()
                .unwrap_or("")
                .trim()
        ),
        _ => "No suite ran on them together (`[worktrees] test` is empty).".to_string(),
    };
    let note = if ig.merged.len() > 1 {
        format!(
            "Worked in parallel with other tickets and integrated with them on `{}` at \
             `{sha}`. Merge in this order: {order}. {suite}",
            crate::worktrees::INTEGRATION_BRANCH
        )
    } else {
        format!(
            "Integrated on `{}` at `{sha}`. {suite}",
            crate::worktrees::INTEGRATION_BRANCH
        )
    };
    // The suite's own words may name issues.
    body_with(forge, t, goal, why, Some(t.ticket.on_forge(forge, &note)))
}

/// A pull request's body: the issue it closes comes first, as a body over GitHub's limit is
/// cut at its end. For a local ticket, which nobody can see on the forge, that is what it is and
/// then its text. `note` is as it goes to the forge.
fn body_with(
    forge: Forge,
    t: &TicketRun,
    goal: &str,
    why: &Reason,
    note: Option<String>,
) -> String {
    let mut out = opening(&t.ticket);
    if let Some(note) = note {
        out.push_str(&format!("\n\n{note}"));
    }
    out + &t.ticket.on_forge(forge, &account(t, goal, why))
}

/// What a pull request's body opens with.
fn opening(ticket: &Ticket) -> String {
    match &ticket.local {
        Some(local) => format!("Plan: `{}` ({}).", local.feature, ticket.label()),
        None => format!("Closes {}.", ticket.label()),
    }
}

/// The part of a pull request's body that you, the ticket and the agents wrote. The Why comes
/// first, and is taken out of the replies where one was asked for. After a nit round it shows
/// the nits and the worker's answer, before the latest reviews, which may no longer mention them.
fn account(t: &TicketRun, goal: &str, why: &Reason) -> String {
    let mut out = format!("\n\nPart of: {}", goal.trim());
    if let Reason::Given(why) = why {
        push_section(&mut out, "Why", why);
    }
    if let Some(local) = &t.ticket.local {
        push_section(&mut out, "Ticket", local.text.trim());
    }
    let shown = |reply: &str| match why {
        Reason::NotAsked => reply.to_string(),
        Reason::Missing | Reason::Given(_) => crate::why::split(reply).rest,
    };
    let answered = t.review.nit_answer();
    let done = what_was_done(t.result.as_deref().unwrap_or_default(), answered.as_ref());
    let done = shown(&done);
    if !done.trim().is_empty() {
        push_section(&mut out, "What was done", done.trim());
    }
    if let Some(answered) = answered {
        push_nit_answer(&mut out, &answered, &shown(answered.text));
        out.push_str("\n\n## Latest reviews");
    }
    push_reviews(&mut out, &t.review.findings);
    out.push_str("\n\n---\n_Opened by a Hakoniwa pipeline._");
    out
}

fn push_section(out: &mut String, heading: &str, text: &str) {
    out.push_str(&format!("\n\n## {heading}\n\n{text}"));
}

/// The `result` of a piece of work, without the answer to its nits: a pull request shows that
/// next to them.
fn what_was_done(result: &str, answered: Option<&NitAnswer>) -> String {
    let answer = answered.map_or(String::new(), |a| nit_round_result(a.text));
    // A result that starts with the answer (the work's own reply was empty) lost the blank line
    // before it if a fix round followed.
    let result = format!("\n\n{}", result.trim_start());
    result.replacen(&answer, "", 1).trim().to_string()
}

/// Appends the nits, as their reviewers wrote them, and the `answer` the worker gave.
fn push_nit_answer(out: &mut String, answered: &NitAnswer, answer: &str) {
    out.push_str("\n\n## Nits and the answers to them");
    for nit in answered.nits {
        push_review(out, &nit.by.name, &nit.text);
    }
    let by = answered
        .by
        .map_or(String::new(), |by| format!(" by {}", by.name));
    out.push_str(&format!("\n\nAnswer{by}:\n{}", answer.trim()));
}

/// What the worker's answer to its nits adds to the result of its work.
pub fn nit_round_result(answer: &str) -> String {
    format!("\n\n{NIT_ROUND_MARKER}\n{}", answer.trim())
}

/// What the worker's reply in fix round `round` adds to the result of its work.
pub fn fix_round_result(round: u32, reply: &str) -> String {
    format!("\n\n{FIX_ROUND_MARKER}{round}:\n{}", reply.trim())
}

const NIT_ROUND_MARKER: &str = "After the nit round:";
/// The start of the line above a fix round's reply; its number and a colon follow.
const FIX_ROUND_MARKER: &str = "After fix round ";

/// Whether `line` is the one Hakoniwa puts above the reply of a fix or nit round.
pub fn is_round_marker(line: &str) -> bool {
    let round = line
        .strip_prefix(FIX_ROUND_MARKER)
        .and_then(|rest| rest.strip_suffix(':'));
    line == NIT_ROUND_MARKER || round.is_some_and(|n| n.parse::<u32>().is_ok())
}

/// `#1, #2`.
pub fn ticket_list(tickets: &[u64]) -> String {
    let numbers: Vec<String> = tickets.iter().map(|n| format!("#{n}")).collect();
    numbers.join(", ")
}

/// What was merged; `merged` lists the tickets.
fn merged_note(merged: &str) -> String {
    if merged.is_empty() {
        return "nothing merged.".to_string();
    }
    format!("merged {merged} in that order.")
}

/// What was left out; `skipped` lists the tickets, which are `local` or issues.
fn skipped_note(skipped: &str, local: bool) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    let kept = if local {
        "Their files stay as they are"
    } else {
        "Their issues stay open"
    };
    format!(
        "\nLeft out, as they conflicted: {skipped}. {kept}; each branch starts from \
         the old default branch, so bring it up to date before working on it again."
    )
}

fn suite_note(test: Option<&str>) -> String {
    match test {
        Some("passed") => "\nThe suite passed on all of them together.".to_string(),
        Some(t) if t.starts_with("failed") => {
            format!("\nThe suite {t}. You chose to go on anyway.")
        }
        Some(t) => format!("\nThe suite didn't run: {t}."),
        None => String::new(),
    }
}

fn push_reviews(out: &mut String, findings: &[(String, String)]) {
    for (who, text) in findings {
        push_review(out, who, text);
    }
}

fn push_review(out: &mut String, who: &str, text: &str) {
    out.push_str(&format!("\n\nReview by {who}:\n{}", text.trim()));
}

/// Why the words after `/pipeline --from` start nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoStart {
    /// They don't begin with a stage's name; the word that was tried as one.
    Unknown(String),
    /// No stage is named, or nothing follows its name.
    NoGoal,
}

/// The stage `/pipeline --from <stage> <goal>` starts from, as an index into `names`, and the
/// goal.
///
/// `words` begin with the stage's name exactly as configured. A name can have several words,
/// so the longest one that fits counts. Of two stages with the same name, it is the first.
pub fn first_stage(names: &[&str], words: &[&str]) -> Result<(usize, String), NoStart> {
    let Some(tried) = words.first() else {
        return Err(NoStart::NoGoal);
    };
    let fits = names.iter().enumerate().filter_map(|(i, name)| {
        let name: Vec<&str> = name.split_whitespace().collect();
        let goal = words.strip_prefix(&name[..])?;
        (!name.is_empty()).then_some((i, goal))
    });
    match fits.min_by_key(|(_, goal)| goal.len()) {
        None => Err(NoStart::Unknown(tried.to_string())),
        Some((_, [])) => Err(NoStart::NoGoal),
        Some((i, goal)) => Ok((i, goal.join(" "))),
    }
}

/// What the worker of a stage with `why` is told, whenever it is asked for some of the work.
const WHY_NOTE: &str = "\n\nEnd your reply with a section headed `## Why`, about the work as it is \
now and not only what you changed last: the goal in one or two sentences, then a list of at most \
three decisions that weren't obvious, each with what you rejected and why.";

/// `note`, when `stage` asks for a Why.
fn if_why(stage: &PipelineStageConfig, note: &'static str) -> &'static str {
    if stage.why { note } else { "" }
}

/// The prompt for a stage's agent.
///
/// - A `skill` runs on the chain's input (`/tdd <input>`), and the stage's `prompt` follows.
/// - A `prompt` alone is the agent's task, with the input given as the chain's goal.
/// - With neither, the first stage gets the input as it is. A later stage is told which
///   stage it does, so it doesn't redo the earlier stages' work (a `qa` stage told only
///   "implement issue 33" would write the code).
///
/// Then comes what the previous stage handed on, and last, on a stage with `why`, the request
/// for one. `previous` is `None` only for the first stage.
pub fn stage_prompt(
    skills: &SkillIndex,
    stage: &PipelineStageConfig,
    harness: Harness,
    input: &str,
    previous: Option<(&str, &str)>,
) -> String {
    let input = input.trim();
    let mut prompt = match (stage.skill.as_deref(), stage.prompt.as_deref()) {
        (Some(name), own) => skill_prompt(skills, name, harness, input, own),
        (None, Some(own)) => format!("{own}\n\nThe pipeline's goal: {input}"),
        (None, None) => bare_prompt(&stage.name, input, previous.is_none()),
    };
    if let Some((name, output)) = previous.filter(|(_, o)| !o.trim().is_empty()) {
        prompt.push_str(&format!(
            "\n\nThe previous stage ({name}) handed on:\n{}",
            output.trim()
        ));
    }
    prompt + if_why(stage, WHY_NOTE)
}

/// A skill run on `input`, with the stage's own prompt after it.
fn skill_prompt(
    skills: &SkillIndex,
    name: &str,
    harness: Harness,
    input: &str,
    own: Option<&str>,
) -> String {
    // A skill Hakoniwa didn't find is still asked for by name.
    let found = skills.find(name).cloned().unwrap_or_else(|| Skill {
        name: name.to_string(),
        description: String::new(),
        source: Source::Project,
        claude: true,
        gemini: true,
        folder: std::path::PathBuf::new(),
    });
    let mut prompt = found.prompt_for(harness, input);
    if let Some(own) = own {
        prompt.push_str(&format!("\n\n{own}"));
    }
    prompt
}

/// The prompt of a stage with neither a skill nor a prompt.
fn bare_prompt(stage: &str, input: &str, first: bool) -> String {
    if first {
        return input.to_string();
    }
    format!(
        "You do the {stage} stage of a pipeline. Its goal: {input}\n\
         The earlier stages have done their part; do only the {stage} stage's."
    )
}

/// Where a reviewed piece of work stands on its nit round, as its reviewers are told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NitRound {
    /// Its stage has no nit round: two verdicts, as before the setting.
    Off,
    /// Nits may still get one.
    Ahead,
    /// It had its one.
    Done,
}

impl NitRound {
    /// How the work under `review`, on `stage`, stands on its nit round.
    pub fn of(stage: &PipelineStageConfig, review: &Review) -> Self {
        match (stage.nit_round, review.nit_round) {
            (false, _) => Self::Off,
            (true, false) => Self::Ahead,
            (true, true) => Self::Done,
        }
    }

    /// The verdicts a reviewer may give, and when.
    fn verdicts(self) -> &'static str {
        match self {
            Self::Off => {
                "`Verdict: block` if anything must be fixed, or `Verdict: pass` if only nits are \
                 left."
            }
            Self::Ahead | Self::Done => {
                "`Verdict: block` if anything must be fixed (wrong behaviour is always a block, \
                 never a nit), `Verdict: pass with nits` if only nits are left and they are worth \
                 the agent's time, or `Verdict: pass` if nothing worth its time is left."
            }
        }
    }

    /// What the reviewer is told about a nit round the work had.
    fn note(self) -> &'static str {
        match self {
            Self::Done => {
                " It was sent back once to answer nits: check the answers, and any changes made \
                 for them."
            }
            Self::Off | Self::Ahead => "",
        }
    }
}

/// The prompt for a reviewer of `stage`'s work on `what` (the goal, or a ticket), after
/// `rounds` fix rounds and, where its stage has one, as it stands on its nit round. A reviewer
/// in a `slot` with a prompt is also told that; the verdicts stay the same.
pub fn review_prompt(
    stage: &PipelineStageConfig,
    what: &str,
    result: &str,
    rounds: u32,
    nits: NitRound,
    slot: Option<&ReviewSlot>,
) -> String {
    let again = match rounds {
        0 => String::new(),
        1 => " It was sent back once to fix what a review blocked: check the fixes too.".into(),
        n => {
            format!(" It was sent back {n} times to fix what reviews blocked: check the fixes too.")
        }
    };
    let focus = slot.map_or(String::new(), focus);
    format!(
        "Review the result of the {} stage, for: {}\n\
         Look at the work itself (for code, the changes in this folder), not only the summary below.{again}{}{}{focus}\n\n\
         List what must be fixed before it goes on first, then any nits. End your reply with one line: {}\n\n\
         Result:\n{}",
        stage.name,
        what.trim(),
        nits.note(),
        if_why(stage, WHY_REVIEW_NOTE),
        nits.verdicts(),
        result.trim()
    )
}

/// What a reviewer on a stage with `why` is told about it.
const WHY_REVIEW_NOTE: &str = " If the result holds a `## Why`, check that the last one is true of \
the work as it is now, and block when it isn't.";

/// The paragraph that tells the reviewer in `slot` what to look at; empty when its config
/// doesn't say.
fn focus(slot: &ReviewSlot) -> String {
    let Some(prompt) = &slot.prompt else {
        return String::new();
    };
    // Without the second sentence, a reviewer could pass a bug outside their focus.
    format!(
        "\n\nReview it as {}: {prompt} Something else that must be fixed still blocks.",
        slot.role
    )
}

/// The prompt that sends `stage`'s work on `what` back to its agent for its one nit round,
/// with only the reviews that passed it with nits.
pub fn nit_prompt(
    stage: &PipelineStageConfig,
    what: &str,
    nit_reviews: &[(String, String)],
) -> String {
    let mut prompt = format!(
        "The review of your {} work on {} passed it, with nits. This is its only nit round.",
        stage.name,
        what.trim()
    );
    push_reviews(&mut prompt, nit_reviews);
    // Unlike a block, a nit may be declined: the reviewers' next round sees the reason.
    prompt.push_str(
        "\n\nGo through each nit: fix it, or leave the work as it is and say why. Keep the tests \
         passing. Reply with an answer for each nit: fixed (and how), or not fixed and why.",
    );
    prompt + if_why(stage, WHY_NOTE)
}

/// The prompt that sends `stage`'s work on `what` back to its agent, with the reviews that
/// blocked it, for fix round `round` of `max`.
pub fn fix_prompt(
    stage: &PipelineStageConfig,
    what: &str,
    blocking: &[(String, String)],
    round: u32,
    max: u32,
) -> String {
    let mut prompt = format!(
        "The review of your {} work on {} found problems that must be fixed before it goes on \
         (fix round {round} of {max}).",
        stage.name,
        what.trim()
    );
    push_reviews(&mut prompt, blocking);
    // A reviewer can be wrong: the worker may push back, and the reviewers' next round
    // gets that reply with the result.
    prompt.push_str(
        "\n\nFix what they block and keep the tests passing; the nits can wait. Where a finding \
         doesn't apply, don't change the work for it: say why instead. Reply with what you \
         changed, and why for each finding you didn't act on.",
    );
    prompt + if_why(stage, WHY_NOTE)
}

/// `.hakoniwa/pipeline.json`, next to the events file.
pub fn state_file(events_file: &Path) -> PathBuf {
    events_file
        .parent()
        .unwrap_or(Path::new("."))
        .join("pipeline.json")
}

/// Saves the state (written whole, then renamed into place), or removes the file when the
/// chain isn't running.
pub fn save(path: &Path, state: Option<&PipelineState>) -> Result<(), ConfigError> {
    let Some(state) = state else {
        return remove_state(path);
    };
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| ConfigError::new(format!("pipeline state: {e}")))?;
    write_whole(path, &(json + "\n")).map_err(|e| file_error(path, e))
}

fn file_error(path: &Path, e: impl std::fmt::Display) -> ConfigError {
    ConfigError::new(format!("{}: {e}", path.display()))
}

fn remove_state(path: &Path) -> Result<(), ConfigError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(file_error(path, e)),
        _ => Ok(()),
    }
}

/// Writes next to `path`, then renames into place, so a reader never sees half a file.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// The saved state, if a chain was running.
pub fn load(path: &Path) -> Result<Option<PipelineState>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => parse_state(&text)
            .map(Some)
            .map_err(|e| file_error(path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(file_error(path, e)),
    }
}

fn parse_state(text: &str) -> Result<PipelineState, String> {
    let mut state: PipelineState = serde_json::from_str(text).map_err(|e| e.to_string())?;
    // Version 1 had no worktrees; everything since is optional, so it reads as it is.
    if !(1..=STATE_VERSION).contains(&state.v) {
        return Err(format!(
            "version {} (this Hakoniwa reads up to {STATE_VERSION})",
            state.v
        ));
    }
    if state.v < 3 {
        state.threads_before_v3();
    }
    state.v = STATE_VERSION;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::Forge::Github;

    fn stage(name: &str, skill: Option<&str>, prompt: Option<&str>) -> PipelineStageConfig {
        PipelineStageConfig {
            skill: skill.map(String::from),
            prompt: prompt.map(String::from),
            ..PipelineStageConfig::named(name, crate::config::StageStatus::Pending)
        }
    }

    fn tdd() -> PipelineStageConfig {
        stage("tdd", None, None)
    }

    /// `tdd`, asking for a Why.
    fn tdd_with_why() -> PipelineStageConfig {
        PipelineStageConfig {
            ship: true,
            why: true,
            ..tdd()
        }
    }

    #[test]
    fn a_why_is_asked_for_after_the_rest_of_every_prompt_that_starts_work() {
        let asked = "\n\nEnd your reply with a section headed `## Why`, about the work as it is \
             now and not only what you changed last: the goal in one or two sentences, then a \
             list of at most three decisions that weren't obvious, each with what you rejected \
             and why.";
        let reviews = [("Kai".to_string(), "Off by one.".to_string())];
        let skills = SkillIndex::default();
        let previous = Some(("spec", "Spec written."));
        let prompts = |s: &PipelineStageConfig| {
            [
                stage_prompt(&skills, s, Harness::Claude, "#9 Fix login", previous),
                fix_prompt(s, "#9 Fix login", &reviews, 1, 2),
                nit_prompt(s, "#9 Fix login", &reviews),
            ]
        };
        for (with, without) in prompts(&tdd_with_why()).iter().zip(prompts(&tdd())) {
            assert_eq!(*with, without + asked);
        }
    }

    #[test]
    fn a_reviewer_checks_the_why_where_one_is_asked_for() {
        let added = " If the result holds a `## Why`, check that the last one is true of the work \
                     as it is now, and block when it isn't.";
        for_each_review(|what, result, rounds, nits| {
            let before = review_prompt(&tdd(), what, result, rounds, nits, None);
            let now = review_prompt(&tdd_with_why(), what, result, rounds, nits, None);
            let list = "\n\nList what must be fixed";
            assert_eq!(now, before.replacen(list, &format!("{added}{list}"), 1));
        });
    }

    #[test]
    fn a_pull_request_shows_the_why_first_and_only_when_it_was_asked_for() {
        let nits = "1. Renamed.\n\n## Why\n\nGoal: old.";
        let mut t = TicketRun::new(local_run(2, "Add retry", "Retry it.").ticket);
        t.result = Some(format!(
            "Done.\n\n## Why\n\nGoal: older.{}",
            nit_round_result(nits)
        ));
        let mina = Speaker {
            id: None,
            name: "Mina".into(),
        };
        t.review.nits_in(mina, nits.into());
        t.review.nit_round = true;
        let ig = Integration::default();
        let bodies = |t: &TicketRun, why: &Reason| {
            [
                pr_body(Github, t, "goal", why, None),
                pr_body(Github, t, "goal", why, Some(t)),
                integrated_pr_body(Github, t, "goal", why, &ig),
            ]
        };

        let given = Reason::Given("Goal: new.".into());
        for body in bodies(&t, &given) {
            let shown = "\n\nPart of: goal\n\n## Why\n\nGoal: new.\n\n## Ticket\n\nRetry it.\n\n\
                         ## What was done\n\nDone.";
            assert!(body.contains(shown), "{body}");
            assert!(body.contains("1. Renamed.\n\n"), "{body}");
            assert!(!body.contains("Goal: old"), "{body}");
            assert_eq!(body.matches("## Why").count(), 1, "{body}");
        }
        for body in bodies(&t, &Reason::NotAsked) {
            assert!(body.contains("Done.\n\n## Why\n\nGoal: older."), "{body}");
            assert!(
                body.contains("1. Renamed.\n\n## Why\n\nGoal: old."),
                "{body}"
            );
        }

        // Without one, it reads as it does where none is asked for.
        t.result = Some("Done.".into());
        t.review = Review::default();
        assert_eq!(bodies(&t, &Reason::Missing), bodies(&t, &Reason::NotAsked));
    }

    #[test]
    fn every_stage_can_be_named_as_the_first_and_the_rest_is_the_goal() {
        // Names of several words, one the start of another, and one used twice.
        let names = ["spec", "code", "code review", "/tdd", "spec"];
        for (i, name) in names.iter().enumerate() {
            for goal in ["#153", "fix  the login", "stop"] {
                let line = format!("{name} {goal}");
                let words: Vec<&str> = line.split_whitespace().collect();
                let goal = goal.split_whitespace().collect::<Vec<_>>().join(" ");
                let first = names.iter().position(|n| n == name).unwrap();
                assert_eq!(
                    first_stage(&names, &words),
                    Ok((first, goal)),
                    "{i}: {line}"
                );
            }
            let alone: Vec<&str> = name.split_whitespace().collect();
            // "code review" alone is also the stage "code" with the goal "review"; the longer
            // name wins, so there is no goal.
            assert_eq!(first_stage(&names, &alone), Err(NoStart::NoGoal), "{name}");
        }
        assert_eq!(first_stage(&names, &[]), Err(NoStart::NoGoal));
        for unknown in ["Spec", "spe", "review"] {
            assert_eq!(
                first_stage(&names, &[unknown, "#153"]),
                Err(NoStart::Unknown(unknown.into()))
            );
        }
    }

    #[test]
    fn a_chain_saves_its_first_stage_only_when_it_skipped_some() {
        let json = |first| serde_json::to_string(&PipelineState::starting_at(first, "x")).unwrap();
        assert!(!json(0).contains("first"), "{}", json(0));
        for first in 0..4 {
            let state = PipelineState::starting_at(first, "x");
            assert_eq!(parse_state(&json(first)), Ok(state));
        }
    }

    #[test]
    fn choosing_tickets_keeps_exactly_the_named_and_their_children() {
        // Every set of named issues below 6, on tickets 1..6 whose parent is n / 2.
        let ready: Vec<Ticket> = (1..6)
            .map(|number| Ticket {
                number,
                title: String::new(),
                parents: vec![number / 2],
                unlabelled: false,
                open_blockers: None,
                local: None,
            })
            .collect();
        for bits in 0..32u64 {
            let named: BTreeSet<u64> = (0..5)
                .filter(|b| bits >> b & 1 == 1)
                .map(|b| b + 1)
                .collect();
            let chosen = choose_tickets(ready.clone(), &named);
            for t in &ready {
                let wanted = named.is_empty()
                    || named.contains(&t.number)
                    || named.contains(&(t.number / 2));
                assert_eq!(chosen.contains(t), wanted, "#{} of {named:?}", t.number);
            }
        }
    }

    #[test]
    fn a_stage_prompt_runs_its_skill_on_the_input_and_passes_the_last_result_on() {
        let skills = SkillIndex::default();
        let tdd = stage("tdd", Some("tdd"), None);
        assert_eq!(
            stage_prompt(&skills, &tdd, Harness::Claude, "fix login", None),
            "/tdd fix login"
        );
        assert_eq!(
            stage_prompt(
                &skills,
                &tdd,
                Harness::Gemini,
                "fix login",
                Some(("spec", "Spec in docs/login.md"))
            ),
            "Use the `tdd` skill: fix login\n\nThe previous stage (spec) handed on:\nSpec in docs/login.md"
        );
        // The first stage without a skill or prompt gets the input as it is.
        assert_eq!(
            stage_prompt(
                &skills,
                &stage("do", None, None),
                Harness::Claude,
                " fix login ",
                None
            ),
            "fix login"
        );
    }

    #[test]
    fn a_later_stage_without_a_skill_is_told_which_stage_it_does() {
        // Told only "implement issue 33", a QA stage would write the code itself.
        let skills = SkillIndex::default();
        assert_eq!(
            stage_prompt(
                &skills,
                &stage("qa", None, None),
                Harness::Antigravity,
                "implement issue 33",
                Some(("review", "  "))
            ),
            "You do the qa stage of a pipeline. Its goal: implement issue 33\n\
             The earlier stages have done their part; do only the qa stage's."
        );
    }

    #[test]
    fn a_stage_prompt_is_the_agents_task_and_follows_a_skill() {
        let skills = SkillIndex::default();
        let qa = stage("qa", None, Some("Run the tests; don't change the code."));
        assert_eq!(
            stage_prompt(
                &skills,
                &qa,
                Harness::Claude,
                "implement issue 33",
                Some(("review", "Looks good."))
            ),
            "Run the tests; don't change the code.\n\nThe pipeline's goal: implement issue 33\n\n\
             The previous stage (review) handed on:\nLooks good."
        );
        let spec = stage("spec", Some("to-spec"), Some("Keep it short."));
        assert_eq!(
            stage_prompt(&skills, &spec, Harness::Claude, "fix login", None),
            "/to-spec fix login\n\nKeep it short."
        );
    }

    #[test]
    fn a_reviews_last_verdict_line_decides() {
        for (reply, want) in [
            ("Looks fine.\nVerdict: pass", Some(Verdict::Pass)),
            ("1. Off by one.\n\nVERDICT: BLOCK\n", Some(Verdict::Block)),
            ("**Verdict:** blocked — tests fail", Some(Verdict::Block)),
            ("`Verdict: pass`", Some(Verdict::Pass)),
            ("## Verdict: Passed", Some(Verdict::Pass)),
            // The last verdict line counts, not one quoted earlier.
            (
                "You said `Verdict: block` last time.\nVerdict: pass",
                Some(Verdict::Pass),
            ),
            // Only the exact words ask for a nit round.
            ("Verdict: pass with nits", Some(Verdict::PassWithNits)),
            ("**Verdict:** Pass With Nits", Some(Verdict::PassWithNits)),
            ("`Verdict: pass with nits`", Some(Verdict::PassWithNits)),
            // An agent easily ends it with a full stop, in or out of the markdown.
            ("Verdict: pass with nits.", Some(Verdict::PassWithNits)),
            ("**Verdict: pass with nits.**", Some(Verdict::PassWithNits)),
            ("**Verdict: pass with nits**.", Some(Verdict::PassWithNits)),
            ("Verdict: pass with nits..", Some(Verdict::Pass)),
            ("Verdict: pass with nits!", Some(Verdict::Pass)),
            ("Verdict: pass with nits. Thanks", Some(Verdict::Pass)),
            ("Verdict: pass — nits below", Some(Verdict::Pass)),
            ("Verdict: pass, with nits", Some(Verdict::Pass)),
            ("Verdict: pass with nits and more", Some(Verdict::Pass)),
            ("Verdict: pass — minor nits below", Some(Verdict::Pass)),
            ("Verdict: passed with nits", Some(Verdict::Pass)),
            ("Nothing to add.", None),
            ("Verdict: it depends", None),
            ("The verdict is in: pass", None),
        ] {
            assert_eq!(verdict(reply), want, "{reply}");
        }
    }

    #[test]
    fn a_round_without_a_verdict_goes_to_you_before_any_block() {
        let review = |findings: &[(&str, &str)]| Review {
            findings: findings
                .iter()
                .map(|(w, r)| (w.to_string(), r.to_string()))
                .collect(),
            ..Review::default()
        };
        assert_eq!(
            review(&[("Kai", "ok\nVerdict: pass")]).judge(),
            Judgement::Pass
        );
        assert_eq!(
            review(&[("Kai", "ok\nVerdict: pass"), ("Ren", "bug\nVerdict: block")]).judge(),
            Judgement::Block(vec![("Ren".into(), "bug\nVerdict: block".into())])
        );
        assert_eq!(
            review(&[("Kai", "hmm"), ("Ren", "bug\nVerdict: block")]).judge(),
            Judgement::Unclear(vec!["Kai".into()])
        );
    }

    #[test]
    fn a_missing_verdict_or_a_block_outweighs_nits_and_nits_outweigh_a_pass() {
        let review = |findings: &[(&str, &str)]| Review {
            findings: findings
                .iter()
                .map(|(w, r)| (w.to_string(), r.to_string()))
                .collect(),
            ..Review::default()
        };
        let nits = ("Kai", "Name it better.\nVerdict: pass with nits");
        let pass = ("Ren", "Fine.\nVerdict: pass");
        assert_eq!(
            review(&[nits, pass]).judge(),
            Judgement::Nits(vec![(
                "Kai".into(),
                "Name it better.\nVerdict: pass with nits".into()
            )])
        );
        assert_eq!(
            review(&[nits, ("Ren", "bug\nVerdict: block")]).judge(),
            Judgement::Block(vec![("Ren".into(), "bug\nVerdict: block".into())])
        );
        assert_eq!(
            review(&[nits, ("Ren", "hmm")]).judge(),
            Judgement::Unclear(vec!["Ren".into()])
        );
        assert_eq!(review(&[pass]).judge(), Judgement::Pass);
    }

    #[test]
    fn a_fix_prompt_carries_the_blocking_reviews() {
        let p = fix_prompt(
            &tdd(),
            "#9 Fix login (part of: auth)",
            &[("Ren".into(), "Off by one.\nVerdict: block".into())],
            1,
            2,
        );
        assert_eq!(
            p,
            "The review of your tdd work on #9 Fix login (part of: auth) found problems that must be \
             fixed before it goes on (fix round 1 of 2).\n\nReview by Ren:\nOff by one.\nVerdict: block\n\n\
             Fix what they block and keep the tests passing; the nits can wait. Where a finding \
             doesn't apply, don't change the work for it: say why instead. Reply with what you \
             changed, and why for each finding you didn't act on."
        );
        assert!(
            review_prompt(&tdd(), "x", "r", 2, NitRound::Off, None).contains("sent back 2 times")
        );
        assert!(!review_prompt(&tdd(), "x", "r", 0, NitRound::Off, None).contains("sent back"));
    }

    #[test]
    fn a_review_prompt_explains_three_verdicts_only_on_a_stage_with_a_nit_round() {
        // Today's prompt, word for word: the setting off changes nothing.
        assert_eq!(
            review_prompt(&tdd(), "#9 Fix login", "Done.", 1, NitRound::Off, None),
            "Review the result of the tdd stage, for: #9 Fix login\n\
             Look at the work itself (for code, the changes in this folder), not only the summary \
             below. It was sent back once to fix what a review blocked: check the fixes too.\n\n\
             List what must be fixed before it goes on first, then any nits. End your reply with \
             one line: `Verdict: block` if anything must be fixed, or `Verdict: pass` if only \
             nits are left.\n\nResult:\nDone."
        );
        let three = "List what must be fixed before it goes on first, then any nits. End your \
             reply with one line: `Verdict: block` if anything must be fixed (wrong behaviour is \
             always a block, never a nit), `Verdict: pass with nits` if only nits are left and \
             they are worth the agent's time, or `Verdict: pass` if nothing worth its time is \
             left.";
        assert_eq!(
            review_prompt(&tdd(), "#9 Fix login", "Done.", 0, NitRound::Ahead, None),
            format!(
                "Review the result of the tdd stage, for: #9 Fix login\n\
                 Look at the work itself (for code, the changes in this folder), not only the \
                 summary below.\n\n{three}\n\nResult:\nDone."
            )
        );
        assert_eq!(
            review_prompt(&tdd(), "#9 Fix login", "Done.", 1, NitRound::Done, None),
            format!(
                "Review the result of the tdd stage, for: #9 Fix login\n\
                 Look at the work itself (for code, the changes in this folder), not only the \
                 summary below. It was sent back once to fix what a review blocked: check the \
                 fixes too. It was sent back once to answer nits: check the answers, and any \
                 changes made for them.\n\n{three}\n\nResult:\nDone."
            )
        );
    }

    /// The review prompt before slots had a `prompt`, word for word.
    mod before_slot_prompts {
        use super::NitRound;

        pub fn review_prompt(
            stage: &str,
            what: &str,
            result: &str,
            rounds: u32,
            nits: NitRound,
        ) -> String {
            let again = match rounds {
                0 => String::new(),
                1 => " It was sent back once to fix what a review blocked: check the fixes too."
                    .into(),
                n => {
                    format!(
                        " It was sent back {n} times to fix what reviews blocked: check the fixes too."
                    )
                }
            };
            format!(
                "Review the result of the {stage} stage, for: {}\n\
                 Look at the work itself (for code, the changes in this folder), not only the summary below.{again}{}\n\n\
                 List what must be fixed before it goes on first, then any nits. End your reply with one line: {}\n\n\
                 Result:\n{}",
                what.trim(),
                nits.note(),
                nits.verdicts(),
                result.trim()
            )
        }
    }

    /// `f` on every mix of a goal, a result, a count of fix rounds and a nit round.
    fn for_each_review(f: impl Fn(&str, &str, u32, NitRound)) {
        for what in ["#9 Fix login", " add login\n"] {
            for result in ["", " Done.\nVerdict: block\n"] {
                for rounds in 0..4 {
                    for nits in [NitRound::Off, NitRound::Ahead, NitRound::Done] {
                        f(what, result, rounds, nits);
                    }
                }
            }
        }
    }

    #[test]
    fn a_reviewer_without_a_slot_prompt_is_told_what_they_always_were() {
        let bare = ReviewSlot {
            role: "security".into(),
            prompt: None,
        };
        for_each_review(|what, result, rounds, nits| {
            let before = before_slot_prompts::review_prompt("tdd", what, result, rounds, nits);
            for slot in [None, Some(&bare)] {
                let now = review_prompt(&tdd(), what, result, rounds, nits, slot);
                assert_eq!(now, before);
            }
        });
    }

    #[test]
    fn a_slots_prompt_only_adds_a_paragraph_before_what_to_report() {
        let slot = ReviewSlot {
            role: "security".into(),
            prompt: Some("Check paths and permissions.".into()),
        };
        let added = "\n\nReview it as security: Check paths and permissions. \
                     Something else that must be fixed still blocks.";
        let report = "\n\nList what must be fixed";
        for_each_review(|what, result, rounds, nits| {
            let before = before_slot_prompts::review_prompt("tdd", what, result, rounds, nits);
            let now = review_prompt(&tdd(), what, result, rounds, nits, Some(&slot));
            assert_eq!(now, before.replacen(report, &format!("{added}{report}"), 1));
        });
    }

    #[test]
    fn a_nit_prompt_carries_only_the_nits_and_asks_for_an_answer_to_each() {
        let p = nit_prompt(
            &tdd(),
            "#9 Fix login (part of: auth)",
            &[(
                "Kai".into(),
                "1. Name it `parse`.\nVerdict: pass with nits".into(),
            )],
        );
        assert_eq!(
            p,
            "The review of your tdd work on #9 Fix login (part of: auth) passed it, with nits. \
             This is its only nit round.\n\nReview by Kai:\n1. Name it `parse`.\n\
             Verdict: pass with nits\n\n\
             Go through each nit: fix it, or leave the work as it is and say why. Keep the tests \
             passing. Reply with an answer for each nit: fixed (and how), or not fixed and why."
        );
    }

    #[test]
    fn a_stage_hands_on_its_result_and_its_reviews() {
        let mut s = PipelineState::new("fix login");
        s.result = Some("Spec written.\n".into());
        s.review.findings = vec![("Kai".into(), "Check rate limits.".into())];
        assert_eq!(
            s.stage_output(),
            "Spec written.\n\nReview by Kai:\nCheck rate limits."
        );
        assert_eq!(s.next_tag(), "pipeline:0:1");
        assert_eq!(s.next_tag(), "pipeline:0:2");
    }

    #[test]
    fn the_state_survives_a_save_and_load_and_goes_when_the_chain_ends() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-pipeline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = state_file(&dir.join(".hakoniwa/events.jsonl"));
        assert_eq!(load(&path).unwrap(), None);

        let mut s = PipelineState::new("fix login");
        s.stage = 2;
        s.phase = Phase::Review;
        s.waiting.push(Pending {
            tag: "pipeline:2:5".into(),
            agent: "kai".into(),
            prompt: "Review …".into(),
            kind: Some(RunKind::Review),
            ticket: None,
            folder: Some("/work/.worktrees/team".into()),
            exited: None,
        });
        save(&path, Some(&s)).unwrap();
        assert_eq!(load(&path).unwrap(), Some(s));

        save(&path, None).unwrap();
        assert!(!path.exists());
        save(&path, None).unwrap();

        fs::write(
            &path,
            r#"{"v":9,"input":"x","stage":0,"phase":"main","outputs":[],"serial":0}"#,
        )
        .unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("version 9"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_per_ticket_stage_keeps_its_tickets_in_the_saved_state() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-pipeline-t-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = state_file(&dir.join(".hakoniwa/events.jsonl"));
        let mut s = PipelineState::new("build it");
        s.tickets = Some(vec![
            TicketRun {
                ticket: Ticket {
                    number: 9,
                    title: "Fix login".into(),
                    parents: vec![],
                    unlabelled: false,
                    open_blockers: None,
                    local: None,
                },
                tag: None,
                result: Some("Done.".into()),
                review: Review {
                    findings: vec![("Ren".into(), "Nit: rename x.\nVerdict: pass".into())],
                    rounds: 1,
                    held: None,
                    passed: true,
                    ..Review::default()
                },
                branch: Some("hakoniwa/issue-9".into()),
                pr: Some("https://github.com/o/r/pull/1".into()),
                worktree: Some("/work/.worktrees/issue-9".into()),
                setup_completed: true,
                preparing: None,
                slot: Some(0),
                env: [("HAKONIWA_TICKET".to_string(), "9".to_string())].into(),
                agent: Some("mina".into()),
                failed: None,
            },
            TicketRun {
                failed: Some("Kai's run failed: boom".into()),
                ..TicketRun::new(Ticket {
                    number: 10,
                    title: "Fix logout".into(),
                    parents: vec![],
                    unlabelled: false,
                    open_blockers: None,
                    local: None,
                })
            },
            TicketRun {
                preparing: Some("pipeline:1:3".into()),
                ..TicketRun::new(Ticket {
                    number: 12,
                    title: "Add a parser".into(),
                    parents: vec![],
                    unlabelled: false,
                    open_blockers: None,
                    local: None,
                })
            },
        ]);
        s.parked.push(Pending {
            tag: "parked".into(),
            agent: "dev".into(),
            prompt: "/tdd #12 Add a parser".into(),
            kind: Some(RunKind::Work),
            ticket: Some(12),
            folder: None,
            exited: None,
        });
        save(&path, Some(&s)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""number": 12"#), "{text}");
        assert_eq!(load(&path).unwrap(), Some(s.clone()));
        assert_eq!(
            s.tickets_result(Github),
            "## #9 Fix login\nDone.\n\nReview by Ren:\nNit: rename x.\nVerdict: pass\n\nPull request: https://github.com/o/r/pull/1\n\n## #10 Fix logout\nNot done: Kai's run failed: boom\n\n## #12 Add a parser\n"
        );

        // A state saved before per-ticket stages existed still loads.
        fs::write(
            &path,
            r#"{"v":1,"input":"x","stage":1,"phase":"main","outputs":["a"],"serial":3}"#,
        )
        .unwrap();
        let old = load(&path).unwrap().unwrap();
        assert_eq!((old.tickets, old.listing), (None, None));
        assert_eq!(old.v, STATE_VERSION, "saved again as the current version");

        // A version 1 ticket has no worktree and no finished setup.
        fs::write(
            &path,
            r#"{"v":1,"input":"x","stage":0,"phase":"main","outputs":[],"serial":1,
                "tickets":[{"number":4,"title":"T","rounds":0,"passed":false}]}"#,
        )
        .unwrap();
        let t = &load(&path).unwrap().unwrap().tickets.unwrap()[0];
        assert_eq!((&t.worktree, t.setup_completed), (&None, false));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_state_saved_by_0_10_0_loads_and_saves_its_tickets_unchanged() {
        // As 0.10.0 (state version 3) saved a stage working a ticket filed under #2.
        let saved =
            r#"{"number":4,"title":"T","parents":[2],"result":"Parsed.","pr":"https://x/pull/7"}"#;
        let text = format!(
            r#"{{"v":3,"input":"issue 2","stage":1,"phase":"main","outputs":["a"],"serial":3,
                "tickets":[{saved}]}}"#
        );
        let state = parse_state(&text).unwrap();
        let ticket = &state.tickets.unwrap()[0];
        assert!(!ticket.ticket.unlabelled);
        let again: serde_json::Value = serde_json::to_value(ticket).unwrap();
        assert_eq!(
            again,
            serde_json::from_str::<serde_json::Value>(saved).unwrap()
        );
        // A ticket picked up without the label says so, and keeps saying so.
        let unlabelled = TicketRun::new(Ticket {
            unlabelled: true,
            ..ticket.ticket.clone()
        });
        let json = serde_json::to_string(&unlabelled).unwrap();
        assert!(json.contains(r#""unlabelled":true"#), "{json}");
        let back: TicketRun = serde_json::from_str(&json).unwrap();
        assert!(back.ticket.unlabelled);
        // What blocks a ticket is kept, as a restart decides again once you answer.
        let blocked = TicketRun::new(Ticket {
            open_blockers: Some(OpenBlockers {
                here: vec![3],
                elsewhere: 1,
            }),
            ..ticket.ticket.clone()
        });
        let json = serde_json::to_string(&blocked).unwrap();
        assert_eq!(serde_json::from_str::<TicketRun>(&json).unwrap(), blocked);
    }

    #[test]
    fn a_review_saved_by_0_10_0_had_no_nit_round_and_saves_unchanged() {
        // As 0.10.0 saved a stage's own work, reviewed once and sent back for fix round 1.
        let saved = r#"{"v":3,"input":"login","stage":0,"phase":"main","outputs":[],
            "result":"Done.","findings":[["Kai","Bug.\nVerdict: block"]],
            "exchanges":[{"kind":"work","text":"Done."},
                {"kind":"review","round":1,"replies":[{"by":{"name":"Kai"},"text":"Bug.\nVerdict: block"}]}],
            "rounds":1,
            "waiting":[{"tag":"pipeline:0:3","agent":"dev","prompt":"Fix it.","kind":"fix"}],
            "serial":3}"#;
        let state = parse_state(saved).unwrap();
        assert!(!state.review.nit_round);
        let again = serde_json::to_value(&state).unwrap();
        assert_eq!(
            again,
            serde_json::from_str::<serde_json::Value>(saved).unwrap()
        );

        // A nit round and its run are saved as such, and load back.
        let mut state = state;
        state.review.nit_round = true;
        state.waiting[0].kind = Some(RunKind::Nits);
        state.review.nits_in(
            Speaker {
                id: Some("dev".into()),
                name: "Mina".into(),
            },
            "Renamed it.".into(),
        );
        let json = serde_json::to_string(&state).unwrap();
        for part in [r#""nit_round":true"#, r#""kind":"nits""#] {
            assert!(json.contains(part), "{part} not in {json}");
        }
        assert_eq!(parse_state(&json).unwrap(), state);
    }

    #[test]
    fn a_held_decision_drops_every_passing_review_and_keeps_the_latest_answer() {
        let who = |name: &str| Speaker {
            id: Some(name.to_lowercase()),
            name: name.into(),
        };
        let reply = |name: &str, text: &str| Reply {
            by: who(name),
            text: text.into(),
        };
        let thread = |exchanges: Vec<Exchange>| Thread {
            ticket: None,
            review: Review {
                exchanges,
                held: Some("out of fix rounds".into()),
                ..Review::default()
            },
            failed: None,
        };
        let review = |round| Exchange::Review {
            round,
            replies: vec![
                reply("Kai", "Fine.\nVerdict: pass with nits"),
                reply("Sora", "Fine.\nVerdict: pass"),
                reply("Ren", "Broken.\nVerdict: block"),
                reply("Mina", "Hmm."),
            ],
        };
        let fix = Exchange::Fix {
            round: 1,
            by: Some(who("Ivy")),
            text: "Fixed.".into(),
        };
        let nits = Exchange::Nits {
            by: Some(who("Ivy")),
            text: "Renamed it.".into(),
            nits: vec![reply("Kai", "Name it.\nVerdict: pass with nits")],
        };
        let kept = |exchanges| thread(exchanges).cut_to_decision().review.exchanges;
        let cut_review = Exchange::Review {
            round: 3,
            replies: vec![
                reply("Ren", "Broken.\nVerdict: block"),
                reply("Mina", "Hmm."),
            ],
        };
        // After a fix round then a nit round, the nit round's answer is what was reviewed.
        let history = vec![review(1), fix.clone(), review(2), nits.clone(), review(3)];
        assert_eq!(kept(history), vec![nits, cut_review.clone()]);
        // Without a nit round, the latest fix round is the answer, as before.
        let history = vec![review(1), fix.clone(), review(3)];
        assert_eq!(kept(history), vec![fix, cut_review]);
    }

    #[test]
    fn a_nit_round_keeps_the_nits_it_answered_as_they_were_sent() {
        let who = |name: &str| Speaker {
            id: Some(name.to_lowercase()),
            name: name.into(),
        };
        let mut review = Review::default();
        review.reply_in(
            who("Kai"),
            "Name it `parse`.\nVerdict: pass with nits".into(),
        );
        review.reply_in(who("Ren"), "Fine.\nVerdict: pass".into());
        review.nit_round = true;
        let during = Thread {
            ticket: None,
            review: review.clone(),
            failed: None,
        };
        assert_eq!(during.standing(true), Standing::AnsweringNits);
        assert_eq!(during.standing(false), Standing::Stopped);
        review.nits_in(who("Mina"), "Renamed it.".into());
        assert_eq!(
            review.exchanges.last(),
            Some(&Exchange::Nits {
                by: Some(who("Mina")),
                text: "Renamed it.".into(),
                nits: vec![Reply {
                    by: who("Kai"),
                    text: "Name it `parse`.\nVerdict: pass with nits".into(),
                }],
            })
        );
        // The review after it opens a round of its own, though no fix round was added.
        review.reply_in(who("Kai"), "Good.\nVerdict: pass".into());
        let rounds = review.exchanges.iter();
        let reviews = rounds
            .filter(|t| matches!(t, Exchange::Review { .. }))
            .count();
        assert_eq!(reviews, 2);
        let thread = Thread {
            ticket: None,
            review,
            failed: None,
        };
        assert_eq!(thread.standing(true), Standing::Reviewing, "never fixing");
    }

    #[test]
    fn a_chain_asking_about_unlabelled_tickets_saves_them_apart_from_its_tickets() {
        let text = r##"{"v":3,"input":"#42","stage":1,"phase":"main","outputs":["a"],"serial":3}"##;
        let old = parse_state(text).unwrap();
        assert!(old.awaiting.is_empty(), "as 0.10.0 saved it");
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("awaiting"), "{json}");

        let asking = PipelineState {
            phase: Phase::Unlabelled,
            awaiting: vec![Ticket {
                number: 42,
                title: "Fix the login".into(),
                parents: vec![],
                unlabelled: true,
                open_blockers: None,
                local: None,
            }],
            ..old
        };
        let json = serde_json::to_string(&asking).unwrap();
        assert!(json.contains(r#""phase":"unlabelled""#), "{json}");
        assert_eq!(parse_state(&json).unwrap(), asking);
    }

    #[test]
    fn a_state_saved_before_threads_shows_its_merged_result_then_its_last_round() {
        let dir = std::env::temp_dir().join(format!("hakoniwa-pipeline-x-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = state_file(&dir.join(".hakoniwa/events.jsonl"));
        let merged = "Done.\n\nAfter fix round 1:\nFixed.";
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"v":2,"input":"x","stage":0,"phase":"hold","outputs":[],"serial":4,
                "result":"Done.\n\nAfter fix round 1:\nFixed.",
                "findings":[["Kai","Still logged.\nVerdict: block"]],
                "rounds":1,"held":"still blocked by Kai after 1 fix round",
                "tickets":[
                  {"number":4,"title":"T","result":"Parsed.","rounds":0,
                   "findings":[["Kai","Fine.\nVerdict: pass"]],"passed":true},
                  {"number":5,"title":"U"}]}"#,
        )
        .unwrap();
        let s = load(&path).unwrap().unwrap();
        let _ = fs::remove_dir_all(dir);

        // Its result and findings are as they were.
        assert_eq!(s.result.as_deref(), Some(merged));
        assert_eq!(s.review.findings.len(), 1);
        let legacy = |who: &str, text: &str| Reply {
            by: Speaker {
                id: None,
                name: who.into(),
            },
            text: text.into(),
        };
        let threads = s.threads();
        let exchanges: Vec<_> = threads.iter().map(|t| &t.review.exchanges).collect();
        assert_eq!(
            exchanges,
            [
                &vec![
                    Exchange::Work {
                        by: None,
                        text: merged.into()
                    },
                    Exchange::Review {
                        round: 2,
                        replies: vec![legacy("Kai", "Still logged.\nVerdict: block")]
                    },
                ],
                &vec![
                    Exchange::Work {
                        by: None,
                        text: "Parsed.".into()
                    },
                    Exchange::Review {
                        round: 1,
                        replies: vec![legacy("Kai", "Fine.\nVerdict: pass")]
                    },
                ],
            ],
            "ticket 5, not started, has none"
        );

        // Saved while a fix ran: that round is counted already, its findings are of the one before.
        let fixing = parse_state(
            r#"{"v":2,"input":"x","stage":0,"phase":"main","outputs":[],"serial":3,
                "result":"Done.","findings":[["Kai","Logged.\nVerdict: block"]],"rounds":1,
                "waiting":[{"tag":"t","agent":"dev","prompt":"p","kind":"fix"}]}"#,
        )
        .unwrap();
        let round = match &fixing.review.exchanges[1] {
            Exchange::Review { round, .. } => *round,
            other => panic!("{other:?}"),
        };
        assert_eq!(round, 1);
    }

    #[test]
    fn without_tickets_names_every_input_issue_missing_from_chosen() {
        let ready: Vec<Ticket> = (1..6)
            .map(|number| Ticket {
                number,
                title: String::new(),
                parents: vec![number / 2],
                unlabelled: false,
                open_blockers: None,
                local: None,
            })
            .collect();
        // Named issues include 6, which is neither a ticket nor a parent of any ready ticket.
        for bits in 0..64u64 {
            let named: BTreeSet<u64> = (0..6)
                .filter(|b| bits >> b & 1 == 1)
                .map(|b| b + 1)
                .collect();
            let chosen = choose_tickets(ready.clone(), &named);
            let missing = without_tickets(&named, &chosen);
            let expected: Vec<u64> = named
                .iter()
                .copied()
                .filter(|n| !chosen.iter().any(|t| t.belongs_to(*n)))
                .collect();
            assert_eq!(missing, expected, "named={named:?}");
        }
    }

    /// A spent budget that leaves nothing out.
    fn spent() -> BudgetState {
        BudgetState::Spent(crate::usage::UnpricedHarnesses::default())
    }

    #[test]
    fn a_reviews_next_step_respects_rounds_and_budget() {
        let with_findings = |findings: &[(&str, &str)], rounds: u32| Review {
            findings: findings
                .iter()
                .map(|(w, r)| (w.to_string(), r.to_string()))
                .collect(),
            rounds,
            ..Review::default()
        };
        let rules = |max_fix_rounds: u32, nit_round: bool| PipelineStageConfig {
            max_fix_rounds,
            nit_round,
            ..PipelineStageConfig::named("tdd", crate::config::StageStatus::Pending)
        };

        assert_eq!(
            with_findings(&[("Kai", "Verdict: pass")], 0).next_step(&rules(2, false), spent()),
            NextStep::Pass
        );
        assert_eq!(
            with_findings(&[("Kai", "no call"), ("Ren", "Verdict: block")], 0)
                .next_step(&rules(2, false), BudgetState::NotSpent),
            NextStep::Hold("no verdict from Kai".into())
        );

        let blocked = with_findings(&[("Ren", "fix it\nVerdict: block")], 0);
        assert_eq!(
            blocked.next_step(&rules(2, false), BudgetState::NotSpent),
            NextStep::Fix(vec![("Ren".into(), "fix it\nVerdict: block".into())])
        );
        assert_eq!(
            blocked.next_step(&rules(2, false), spent()),
            NextStep::Hold("blocked by Ren; no fix round, the budget is spent".into())
        );
        assert_eq!(
            blocked.next_step(&rules(0, false), BudgetState::NotSpent),
            NextStep::Hold("blocked by Ren".into())
        );
        assert_eq!(
            with_findings(&[("Ren", "Verdict: block")], 1)
                .next_step(&rules(1, false), BudgetState::NotSpent),
            NextStep::Hold("still blocked by Ren after 1 fix round".into())
        );
        assert_eq!(
            with_findings(&[("Ren", "Verdict: block")], 2)
                .next_step(&rules(2, false), BudgetState::NotSpent),
            NextStep::Hold("still blocked by Ren after 2 fix rounds".into())
        );
    }

    /// The review decision as 0.10.0 made it, word for word but for `self` and the names:
    /// the spec a stage without a nit round must still follow.
    mod spec_0_10_0 {
        use super::super::{Judgement, NextStep, Review, Verdict, reviewers_of, still_blocked};

        fn blocked(blocking: Vec<(String, String)>, budget_spent: bool) -> NextStep {
            if budget_spent {
                let by = reviewers_of(&blocking);
                return NextStep::Hold(format!(
                    "blocked by {by}; no fix round, the budget is spent"
                ));
            }
            NextStep::Fix(blocking)
        }

        pub fn verdict(reply: &str) -> Option<Verdict> {
            let line = reply.lines().rev().find_map(|line| {
                let line = line.trim_matches(|c: char| c.is_whitespace() || "*_`#>-".contains(c));
                let rest = line
                    .get(..7)?
                    .eq_ignore_ascii_case("verdict")
                    .then(|| &line[7..])?;
                Some(rest.to_ascii_lowercase())
            })?;
            let word = line
                .trim_start_matches(|c: char| c.is_whitespace() || ":*_`".contains(c))
                .split(|c: char| !c.is_ascii_alphabetic())
                .next()
                .unwrap_or("");
            match word {
                "pass" | "passed" | "passes" => Some(Verdict::Pass),
                "block" | "blocked" | "blocks" | "blocking" => Some(Verdict::Block),
                _ => None,
            }
        }

        pub fn next_step(review: &Review, max_rounds: u32, budget_spent: bool) -> NextStep {
            match judge(review) {
                Judgement::Pass => NextStep::Pass,
                Judgement::Unclear(who) => {
                    NextStep::Hold(format!("no verdict from {}", who.join(", ")))
                }
                Judgement::Block(blocking) if review.rounds >= max_rounds => {
                    NextStep::Hold(still_blocked(&reviewers_of(&blocking), max_rounds))
                }
                Judgement::Block(blocking) => blocked(blocking, budget_spent),
                Judgement::Nits(_) => unreachable!("0.10.0 had no nits"),
            }
        }

        fn judge(review: &Review) -> Judgement {
            let unclear: Vec<String> = review
                .findings
                .iter()
                .filter(|(_, reply)| verdict(reply).is_none())
                .map(|(who, _)| who.clone())
                .collect();
            if !unclear.is_empty() {
                return Judgement::Unclear(unclear);
            }
            let blocking: Vec<(String, String)> = review
                .findings
                .iter()
                .filter(|(_, reply)| verdict(reply) == Some(Verdict::Block))
                .cloned()
                .collect();
            if blocking.is_empty() {
                Judgement::Pass
            } else {
                Judgement::Block(blocking)
            }
        }
    }

    /// A small seeded generator (xorshift), so the law needs no new dependency.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[test]
    fn the_review_loop_law_holds_over_random_rounds_of_verdicts() {
        const REPLIES: [&str; 4] = [
            "Hmm.",
            "Bug.\nVerdict: block",
            "Name it.\nVerdict: pass with nits",
            "Fine.\nVerdict: pass",
        ];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..5_000 {
            let stage = PipelineStageConfig {
                max_fix_rounds: rng.below(4) as u32,
                nit_round: rng.below(2) == 1,
                ..PipelineStageConfig::named("tdd", crate::config::StageStatus::Pending)
            };
            let reviewers = 1 + rng.below(3);
            let mut review = Review::default();
            let mut nit_rounds = 0;
            for _ in 0..8 {
                review.findings = (0..reviewers)
                    .map(|i| (format!("r{i}"), REPLIES[rng.below(4) as usize].to_string()))
                    .collect();
                let budget_spent = rng.below(4) == 0;
                let budget = if budget_spent {
                    spent()
                } else {
                    BudgetState::NotSpent
                };
                let next = review.next_step(&stage, budget);
                if !stage.nit_round {
                    let spec = spec_0_10_0::next_step(&review, stage.max_fix_rounds, budget_spent);
                    assert_eq!(next, spec, "{review:?}");
                }
                let passes = |r: &str| verdict(r).is_some_and(Verdict::passes);
                let blocks = review.findings.iter().any(|(_, r)| !passes(r));
                match next {
                    NextStep::Pass | NextStep::Hold(_) => {
                        // Passing takes every reviewer's pass; anything else waits for you.
                        assert!(!blocks || matches!(next, NextStep::Hold(_)), "{review:?}");
                        break;
                    }
                    NextStep::Fix(_) => review.rounds += 1,
                    NextStep::Nits(_) => {
                        assert!(!blocks, "nits never hide a block: {review:?}");
                        nit_rounds += 1;
                        review.nit_round = true;
                    }
                }
                assert!(review.rounds <= stage.max_fix_rounds, "{review:?}");
                assert!(nit_rounds <= 1, "{review:?}");
            }
        }
    }

    #[test]
    fn nits_get_one_nit_round_on_a_stage_with_it_while_the_budget_lasts() {
        let reply = "Name it better.\nVerdict: pass with nits";
        let review = Review {
            findings: vec![
                ("Kai".into(), reply.into()),
                ("Ren".into(), "Fine.\nVerdict: pass".into()),
            ],
            ..Review::default()
        };
        let on = PipelineStageConfig {
            nit_round: true,
            ..PipelineStageConfig::named("tdd", crate::config::StageStatus::Pending)
        };
        let off = PipelineStageConfig::named("tdd", crate::config::StageStatus::Pending);
        let nits = vec![("Kai".to_string(), reply.to_string())];
        assert_eq!(
            review.next_step(&on, BudgetState::NotSpent),
            NextStep::Nits(nits)
        );
        assert_eq!(
            review.next_step(&off, BudgetState::NotSpent),
            NextStep::Pass
        );
        assert_eq!(
            review.next_step(&on, spent()),
            NextStep::Pass,
            "budget spent"
        );
        let had_one = Review {
            nit_round: true,
            ..review.clone()
        };
        assert_eq!(
            had_one.next_step(&on, BudgetState::NotSpent),
            NextStep::Pass
        );
        // A nit round needs no fix round left.
        let no_fixes = PipelineStageConfig {
            max_fix_rounds: 0,
            ..on.clone()
        };
        assert!(matches!(
            review.next_step(&no_fixes, BudgetState::NotSpent),
            NextStep::Nits(_)
        ));
    }

    #[test]
    fn slot_for_reuses_a_tickets_slot_and_skips_held_and_busy_slots() {
        let mut s = PipelineState::new("work");
        let mut t1 = TicketRun::new(Ticket {
            number: 1,
            title: "One".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        t1.slot = Some(0);
        let t2 = TicketRun::new(Ticket {
            number: 2,
            title: "Two".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        s.tickets = Some(vec![t1, t2]);
        s.busy_slots = vec![1];
        s.integration = Some(Integration {
            slot: Some(2),
            ..Integration::default()
        });

        assert_eq!(s.slot_for(99), None);
        assert_eq!(s.slot_for(1), Some(0));
        assert_eq!(s.slot_for(2), Some(3));
    }

    #[test]
    fn taking_parked_and_waiting_runs_clears_preparing_state() {
        let mut s = PipelineState::new("work");
        let mut t1 = TicketRun::new(Ticket {
            number: 1,
            title: "One".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        t1.preparing = Some("prep-1".into());
        s.tickets = Some(vec![t1]);
        s.waiting.push(Pending {
            tag: "w1".into(),
            agent: "dev".into(),
            prompt: "go".into(),
            kind: Some(RunKind::Work),
            ticket: Some(1),
            folder: None,
            exited: None,
        });
        s.parked.push(Pending {
            tag: "p1".into(),
            agent: "dev".into(),
            prompt: "p1".into(),
            kind: Some(RunKind::Work),
            ticket: Some(1),
            folder: None,
            exited: None,
        });
        s.parked.push(Pending {
            tag: "p2".into(),
            agent: "dev".into(),
            prompt: "p2".into(),
            kind: Some(RunKind::Work),
            ticket: Some(2),
            folder: None,
            exited: None,
        });

        let for_1 = s.take_parked(1);
        assert_eq!(for_1.len(), 1);
        assert_eq!(for_1[0].tag, "p1");
        assert_eq!(s.parked.len(), 1);

        let all = s.take_runs();
        assert_eq!(all.len(), 2);
        assert!(!s.is_out());
        assert_eq!(s.ticket(1).unwrap().preparing, None);
    }

    #[test]
    fn a_run_that_exited_after_its_reply_is_saved_and_an_older_state_has_none() {
        let text = r##"{"v":3,"input":"x","stage":0,"phase":"review","outputs":[],"serial":2,"waiting":[{"tag":"t1","agent":"kai","prompt":"p"},{"tag":"t2","agent":"ren","prompt":"p"}]}"##;
        let mut s = parse_state(text).unwrap();
        assert_eq!(s.asking(), Phase::Review);
        assert!(!serde_json::to_string(&s).unwrap().contains("exited"));

        let exited = ExitedAfterReply {
            code: 1,
            reply: "Done.".into(),
        };
        s.waiting[1].exited = Some(exited.clone());
        let mut s = parse_state(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s.asking(), Phase::Exited);
        assert_eq!(s.phase, Phase::Review, "the other review goes on");

        // Only the other one starts again, and the ended one can't end a second time.
        let again: Vec<String> = s.take_runs().into_iter().map(|r| r.tag).collect();
        assert_eq!(again, ["t1"]);
        assert!(s.is_out(), "the stage waits for your answer");
        assert_eq!(s.take_ended_run("t2"), None);
        let (run, kept) = s.take_exited_run().unwrap();
        assert_eq!((run.tag.as_str(), run.exited, kept), ("t2", None, exited));
        assert!(!s.is_out());
    }

    #[test]
    fn is_working_counts_active_work_and_fix_runs_but_not_reviews() {
        let mut s = PipelineState::new("work");
        let mut assigned = TicketRun::new(Ticket {
            number: 1,
            title: "One".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        assigned.agent = Some("mina".into());
        let mut finished = TicketRun::new(Ticket {
            number: 2,
            title: "Two".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        finished.agent = Some("kai".into());
        finished.result = Some("done".into());
        s.tickets = Some(vec![assigned, finished]);
        s.waiting.push(Pending {
            tag: "r1".into(),
            agent: "ren".into(),
            prompt: "review".into(),
            kind: Some(RunKind::Review),
            ticket: Some(2),
            folder: None,
            exited: None,
        });
        s.parked.push(Pending {
            tag: "f1".into(),
            agent: "sol".into(),
            prompt: "fix".into(),
            kind: Some(RunKind::Fix),
            ticket: Some(1),
            folder: None,
            exited: None,
        });

        assert!(s.is_working("mina"));
        assert!(!s.is_working("kai"));
        assert!(!s.is_working("ren"));
        assert!(s.is_working("sol"));
    }

    #[test]
    fn an_agents_load_is_its_runs_of_any_kind_out_or_waiting_for_a_worktree() {
        let run = |agent: &str, kind: RunKind| Pending {
            tag: String::new(),
            agent: agent.into(),
            prompt: String::new(),
            kind: Some(kind),
            ticket: Some(1),
            folder: None,
            exited: None,
        };
        let mut s = PipelineState::new("work");
        s.waiting = vec![run("mina", RunKind::Review), run("kai", RunKind::Work)];
        s.parked = vec![run("mina", RunKind::Fix)];
        assert_eq!(["mina", "kai", "ren"].map(|id| s.load(id)), [2, 1, 0]);
    }

    #[test]
    fn shipping_tracks_current_ticket_base_branch_and_held_items() {
        let mut s = PipelineState::new("ship it");
        s.default_branch = Some("main".into());
        let mut shipped = TicketRun::new(Ticket {
            number: 1,
            title: "First".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        shipped.branch = Some("hakoniwa/issue-1".into());
        shipped.pr = Some("https://github.com/o/r/pull/1".into());
        let mut next = TicketRun::new(Ticket {
            number: 2,
            title: "Second".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        next.review.held = Some("blocked by Ren".into());
        s.tickets = Some(vec![shipped, next]);
        s.review.held = Some("stage held".into());

        assert_eq!(s.current_ticket().unwrap().ticket.number, 2);
        assert_eq!(s.last_shipped().unwrap().ticket.number, 1);
        assert_eq!(s.base_branch().as_deref(), Some("hakoniwa/issue-1"));
        assert_eq!(
            s.held(),
            vec![
                (None, "stage held"),
                (Some(&s.ticket(2).unwrap().ticket), "blocked by Ren"),
            ]
        );
    }

    #[test]
    fn integration_and_pr_bodies_summarize_merges_skips_and_suite_status() {
        let mut ig = Integration {
            merged: vec![1, 2],
            skipped: vec![3],
            test: Some("failed: 1 test failed\nmore".into()),
            sha: Some("0123456789abcdef".into()),
            ..Integration::default()
        };
        assert!(ig.test_failed());
        assert!(ig.needs_you());

        let mut s = PipelineState::new("ship it");
        s.integration = Some(ig.clone());
        let note = s.integration_note().unwrap();
        assert!(note.contains("0123456789ab"), "{note}");
        assert!(note.contains("merged #1, #2 in that order."), "{note}");
        assert!(note.contains("Left out, as they conflicted: #3."), "{note}");
        assert!(note.contains("The suite failed: 1 test failed"), "{note}");

        let mut t1 = TicketRun::new(Ticket {
            number: 1,
            title: "First".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        t1.branch = Some("hakoniwa/issue-1".into());
        t1.pr = Some("https://github.com/o/r/pull/1".into());
        t1.result = Some("Implemented it.".into());

        let t2 = TicketRun::new(Ticket {
            number: 2,
            title: "Second".into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: None,
        });
        // Without a nit round, no part of the body is about one.
        t1.review.findings = vec![("Ren".into(), "Nit: rename x.\nVerdict: pass".into())];
        assert_eq!(
            pr_body(Github, &t1, "goal", &Reason::NotAsked, None),
            "Closes #1.\n\nPart of: goal\n\n## What was done\n\nImplemented it.\n\n\
             Review by Ren:\nNit: rename x.\nVerdict: pass\n\n---\n\
             _Opened by a Hakoniwa pipeline._"
        );

        let stacked = pr_body(Github, &t2, "goal", &Reason::NotAsked, Some(&t1));
        assert!(stacked.contains("Closes #2."));
        assert!(stacked.contains("Stacked on https://github.com/o/r/pull/1 (`hakoniwa/issue-1`)"));

        let integrated = integrated_pr_body(Github, &t1, "goal", &Reason::NotAsked, &ig);
        assert!(integrated.contains("Merge in this order: #1, #2."));
        assert!(
            integrated.contains("The full suite failed on all of them together (1 test failed)")
        );

        ig.test = Some("passed".into());
        assert!(!ig.test_failed());
        assert!(!ig.needs_you());
    }

    fn local_run(number: u64, title: &str, text: &str) -> TicketRun {
        TicketRun::new(Ticket {
            number,
            title: title.into(),
            parents: vec![],
            unlabelled: false,
            open_blockers: None,
            local: Some(LocalTicket {
                feature: "auth".into(),
                file: "/p/.scratch/auth/issues/02-add-retry.md".into(),
                text: text.into(),
                waits_for: String::new(),
            }),
        })
    }

    #[test]
    fn a_local_tickets_pull_request_holds_its_text_and_refers_to_no_issue() {
        let text = "# 02: Add retry\n\nCloses #5, closes owner/repo#5 and closes \
                    https://github.com/o/r/issues/5\n";
        let mut t2 = local_run(2, "Add retry", text);
        t2.result = Some("Fixes #6.".into());
        t2.review.findings = vec![("Ren".into(), "As in #7.\nVerdict: pass".into())];
        assert_eq!(
            pr_body(Github, &t2, "auth, not #8", &Reason::NotAsked, None).replace('\u{200b}', "|"),
            "Plan: `auth` (ticket 2).\n\nPart of: auth, not #|8\n\n## Ticket\n\n\
             # 02: Add retry\n\nCloses #|5, closes owner/repo#|5 and closes \
             https:|//github.com/o/r/issues/|5\n\n## What was done\n\nFixes #|6.\n\n\
             Review by Ren:\nAs in #|7.\nVerdict: pass\n\n---\n\
             _Opened by a Hakoniwa pipeline._"
        );

        let mut t1 = local_run(1, "Parse timeout", "");
        t1.branch = Some("hakoniwa/plan-auth-1".into());
        t1.pr = Some("https://github.com/o/r/pull/1".into());
        let stacked = pr_body(Github, &t2, "auth", &Reason::NotAsked, Some(&t1));
        assert!(
            stacked.starts_with(
                "Plan: `auth` (ticket 2).\n\nStacked on ticket 1, https://github.com/o/r/pull/1 \
                 (`hakoniwa/plan-auth-1`): merge that first."
            ),
            "{stacked}"
        );

        let ig = Integration {
            merged: vec![1, 2],
            sha: Some("0123456789abcdef".into()),
            test: Some("failed: case #3 broke".into()),
            ..Integration::default()
        };
        let integrated = integrated_pr_body(Github, &t2, "auth", &Reason::NotAsked, &ig);
        assert!(
            integrated.contains("Merge in this order: ticket 1, ticket 2. The full suite failed"),
            "{integrated}"
        );
        assert!(
            integrated.contains("(case #\u{200b}3 broke)"),
            "{integrated}"
        );
    }

    #[test]
    fn a_stacked_request_says_what_its_forge_does_once_the_one_below_is_merged() {
        let t2 = local_run(2, "Add retry", "");
        let mut t1 = local_run(1, "Parse timeout", "");
        t1.branch = Some("hakoniwa/plan-auth-1".into());
        t1.pr = Some("https://x/1".into());
        for (forge, moves) in [
            (
                Github,
                "When its branch is deleted after the merge, GitHub moves this pull request onto \
                 the branch it merged into.",
            ),
            (
                Forge::Gitlab,
                "When the merge deletes its branch, GitLab moves this merge request onto the \
                 branch it merged into. A branch deleted later doesn't move it.",
            ),
        ] {
            let stacked = pr_body(forge, &t2, "auth", &Reason::NotAsked, Some(&t1));
            let note = format!("(`hakoniwa/plan-auth-1`): merge that first. {moves}\n\nPart of: ");
            assert!(stacked.contains(&note), "{stacked}");
        }
    }

    #[test]
    fn a_ship_stages_agent_is_told_who_opens_the_request() {
        assert_eq!(
            ship_note(Github),
            "Hakoniwa commits, pushes and opens the pull request for this ticket once your work \
             passes review. Leave your changes in this folder (committing them is fine), and \
             don't switch branches, push or open a pull request yourself."
        );
        assert_eq!(
            ship_note(Forge::Gitlab),
            ship_note(Github).replace("pull request", "merge request")
        );
    }

    /// Which work counts as unanswered, over every pair of tickets: exactly those with a
    /// blank result that no reviewer saw and that didn't fail.
    #[test]
    fn unanswered_work_is_blank_unreviewed_and_not_failed() {
        let results = [None, Some(""), Some(" \n"), Some("Built.")];
        let cases: Vec<(Option<&str>, bool, bool)> = results
            .into_iter()
            .flat_map(|r| [(r, false, false), (r, true, false), (r, false, true)])
            .collect();
        let reviewed = |yes: bool| Review {
            exchanges: Vec::from_iter(yes.then(|| Exchange::Work {
                by: None,
                text: String::new(),
            })),
            ..Review::default()
        };
        let expected = |&(result, seen, failed): &(Option<&str>, bool, bool)| {
            matches!(result, Some("" | " \n")) && !seen && !failed
        };

        // The whole stage's own work.
        for case in cases.iter().filter(|c| !c.2) {
            let mut s = PipelineState::new("build it");
            s.result = case.0.map(str::to_string);
            s.review = reviewed(case.1);
            assert_eq!(s.unanswered() == [None], expected(case), "{case:?}");
        }

        for (i, a) in cases.iter().enumerate() {
            for b in &cases[i..] {
                let mut s = PipelineState::new("build it");
                // What a ticket stage's own result says never counts, even with no tickets.
                s.result = Some(String::new());
                s.tickets = Some(Vec::new());
                assert_eq!(s.unanswered(), []);
                let run = |n: u64, case: &(Option<&str>, bool, bool)| {
                    let ticket = Ticket {
                        number: n,
                        title: String::new(),
                        parents: Vec::new(),
                        unlabelled: false,
                        open_blockers: None,
                        local: None,
                    };
                    TicketRun {
                        result: case.0.map(str::to_string),
                        review: reviewed(case.1),
                        failed: case.2.then(|| "why".to_string()),
                        ..TicketRun::new(ticket)
                    }
                };
                s.tickets = Some(vec![run(1, a), run(2, b)]);
                let found = s.unanswered().into_iter().flatten().map(|t| t.number);
                let want = [(1, a), (2, b)].into_iter().filter(|(_, c)| expected(c));
                assert!(found.eq(want.map(|(n, _)| n)), "{a:?} {b:?}");
            }
        }
    }
}
