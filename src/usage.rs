//! What runs used: their tokens, and a cost that says where it came from (see `GLOSSARY.md`).

use serde::{Deserialize, Serialize};

use crate::config::Harness;

/// An amount in US dollars: finite and never negative, since only [`Usd::parse`] builds one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Usd(f64);

impl Usd {
    pub fn parse(raw: f64) -> Option<Self> {
        (raw.is_finite() && raw >= 0.0).then_some(Self(raw))
    }

    pub fn amount(self) -> f64 {
        self.0
    }

    /// Stops at the largest amount there is, so a sum stays finite.
    fn plus(self, other: Self) -> Self {
        Self((self.0 + other.0).min(f64::MAX))
    }
}

/// What some usage cost, by where the amount came from.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Cost {
    /// The harness put it in its stream. It may be $0.
    Reported(Usd),
    /// Hakoniwa worked it out from the `[pricing]` table.
    #[cfg_attr(not(test), expect(dead_code, reason = "nothing prices runs yet (#67)"))]
    Estimated(Usd),
    /// Neither: how much it cost isn't known.
    #[default]
    Unpriced,
}

impl Cost {
    /// The cost a harness gave. Without one, or with one that is no amount, it is unpriced.
    pub fn reported(raw: Option<f64>) -> Self {
        raw.and_then(Usd::parse)
            .map_or(Self::Unpriced, Self::Reported)
    }
}

/// Token counts that mean the same whatever harness ran: each token is in exactly one of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    uncached_input: u64,
    cached_input: u64,
    output: u64,
}

impl Tokens {
    pub fn new(uncached_input: u64, cached_input: u64, output: u64) -> Self {
        Self {
            uncached_input,
            cached_input,
            output,
        }
    }

    /// For a harness whose `input` already includes what was read from the cache.
    pub fn with_cache_in_input(input: u64, cached_input: u64, output: u64) -> Self {
        Self::new(input.saturating_sub(cached_input), cached_input, output)
    }

    /// Input that wasn't read from the cache.
    pub fn uncached_input(self) -> u64 {
        self.uncached_input
    }

    pub fn output(self) -> u64 {
        self.output
    }

    pub fn total(self) -> u64 {
        self.uncached_input
            .saturating_add(self.cached_input)
            .saturating_add(self.output)
    }

    /// What a running count added since it stood at `earlier`. One that went down in any figure
    /// started again from zero (Codex's can when it compacts a session), so all of it is new.
    pub fn since(self, earlier: Self) -> Self {
        self.minus(earlier).unwrap_or(self)
    }

    fn minus(self, other: Self) -> Option<Self> {
        Some(Self {
            uncached_input: self.uncached_input.checked_sub(other.uncached_input)?,
            cached_input: self.cached_input.checked_sub(other.cached_input)?,
            output: self.output.checked_sub(other.output)?,
        })
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            uncached_input: self.uncached_input.saturating_add(other.uncached_input),
            cached_input: self.cached_input.saturating_add(other.cached_input),
            output: self.output.saturating_add(other.output),
        }
    }
}

/// What one turn, step or run says it used.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageDelta {
    pub tokens: Tokens,
    pub cost: Cost,
}

impl UsageDelta {
    /// Says nothing: no tokens, and no cost, not even $0.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Whether a harness's stream reports cost.
struct CostReport {
    harness: Harness,
    /// How the header names it.
    name: &'static str,
    reports_cost: bool,
}

const fn cost_report(harness: Harness, name: &'static str, reports_cost: bool) -> CostReport {
    CostReport {
        harness,
        name,
        reports_cost,
    }
}

/// In the order the header names the harnesses it leaves out.
const COST_REPORTS: [CostReport; 5] = [
    cost_report(Harness::Claude, "Claude", true),
    cost_report(Harness::OpenCode, "OpenCode", true),
    cost_report(Harness::Codex, "Codex", false),
    cost_report(Harness::Gemini, "Gemini", false),
    // It reports no tokens either.
    cost_report(Harness::Antigravity, "Antigravity", false),
];

/// The harnesses with unpriced usage. Only one that reports no cost can be in it: a Claude run
/// cancelled before it gave its cost doesn't make Claude a harness the total leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnpricedHarnesses([bool; COST_REPORTS.len()]);

impl UnpricedHarnesses {
    fn only(harness: Harness) -> Self {
        Self(COST_REPORTS.map(|r| r.harness == harness && !r.reports_cost))
    }

    fn union(self, other: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] || other.0[i]))
    }

    /// Their names, always in the same order.
    pub fn names(self) -> Vec<&'static str> {
        let reports = COST_REPORTS.iter().zip(self.0);
        reports.filter(|(_, on)| *on).map(|(r, _)| r.name).collect()
    }
}

/// The sum of usage: the tokens, the priced amount (reported plus estimated cost, in USD),
/// whether any of that is estimated, and which harnesses it leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageTotal {
    pub tokens: Tokens,
    /// `None` until some usage has a cost, so a reported $0 isn't mistaken for no cost.
    pub priced: Option<Usd>,
    pub estimated: bool,
    pub unpriced: UnpricedHarnesses,
}

impl UsageTotal {
    /// The total of one delta, from a run of `harness`.
    pub fn of(delta: UsageDelta, harness: Option<Harness>) -> Self {
        let total = Self {
            tokens: delta.tokens,
            ..Self::default()
        };
        match delta.cost {
            Cost::Reported(usd) => Self {
                priced: Some(usd),
                ..total
            },
            Cost::Estimated(usd) => Self {
                priced: Some(usd),
                estimated: true,
                ..total
            },
            Cost::Unpriced => Self {
                unpriced: harness.map_or_else(Default::default, UnpricedHarnesses::only),
                ..total
            },
        }
    }

    pub fn add(&mut self, other: Self) {
        self.tokens = self.tokens.plus(other.tokens);
        self.priced = self
            .priced
            .into_iter()
            .chain(other.priced)
            .reduce(Usd::plus);
        self.estimated |= other.estimated;
        self.unpriced = self.unpriced.union(other.unpriced);
    }

    /// The priced amount: $0 when nothing has a cost.
    pub fn priced_usd(&self) -> f64 {
        self.priced.map_or(0.0, Usd::amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARNESSES: [Harness; 5] = [
        Harness::Claude,
        Harness::Gemini,
        Harness::Antigravity,
        Harness::Codex,
        Harness::OpenCode,
    ];

    fn usd(amount: f64) -> Usd {
        Usd::parse(amount).unwrap()
    }

    /// `n` random deltas, each with the harness it came from. The amounts are quarters, which
    /// add up exactly in any order.
    fn random_usage(seed: u32, n: usize) -> Vec<(UsageDelta, Harness)> {
        let mut seed = seed;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        let mut delta = || {
            let amount = usd(f64::from(next(8)) / 4.0);
            let mut count = || next(5_000).into();
            let tokens = Tokens::new(count(), count(), count());
            let cost = [
                Cost::Reported(amount),
                Cost::Estimated(amount),
                Cost::Unpriced,
            ][next(3) as usize];
            (UsageDelta { tokens, cost }, HARNESSES[next(5) as usize])
        };
        (0..n).map(|_| delta()).collect()
    }

    fn sum(a: UsageTotal, b: UsageTotal) -> UsageTotal {
        let mut total = a;
        total.add(b);
        total
    }

    #[test]
    fn adding_usage_is_associative_and_adding_nothing_changes_nothing() {
        for seed in 0..500 {
            let of = |(delta, harness)| UsageTotal::of(delta, Some(harness));
            let totals: Vec<_> = random_usage(seed, 3).into_iter().map(of).collect();
            let [a, b, c] = totals[..] else {
                unreachable!("three were asked for")
            };
            assert_eq!(sum(sum(a, b), c), sum(a, sum(b, c)));
            assert_eq!(sum(a, UsageTotal::default()), a);
            assert_eq!(sum(UsageTotal::default(), a), a);
        }
    }

    #[test]
    fn a_total_never_loses_an_unpriced_harness_or_that_some_is_estimated() {
        for seed in 0..500 {
            let mut total = UsageTotal::default();
            let (mut unpriced, mut estimated) = (Vec::new(), false);
            for (delta, harness) in random_usage(seed, 8) {
                total.add(UsageTotal::of(delta, Some(harness)));
                estimated |= matches!(delta.cost, Cost::Estimated(_));
                if delta.cost == Cost::Unpriced {
                    unpriced.push(harness);
                }
                let named = [
                    (Harness::Codex, "Codex"),
                    (Harness::Gemini, "Gemini"),
                    (Harness::Antigravity, "Antigravity"),
                ];
                let left_out = named.iter().filter(|(h, _)| unpriced.contains(h));
                let left_out: Vec<_> = left_out.map(|(_, name)| *name).collect();
                assert_eq!(total.unpriced.names(), left_out);
                assert_eq!(total.estimated, estimated);
            }
        }
    }

    #[test]
    fn a_running_count_adds_up_to_where_it_ends_and_one_that_went_down_starts_again() {
        for seed in 0..500 {
            let turns = random_usage(seed, 6).into_iter().map(|(d, _)| d.tokens);
            let (mut stood_at, mut added) = (Tokens::default(), Tokens::default());
            for turn in turns {
                let now = stood_at.plus(turn);
                assert_eq!(now.since(stood_at), turn);
                added = added.plus(now.since(stood_at));
                stood_at = now;
            }
            assert_eq!(added, stood_at);
        }
        let before = Tokens::new(200, 800, 50);
        for restarted in [(199, 900, 60), (300, 799, 60), (300, 900, 49)] {
            let now = Tokens::new(restarted.0, restarted.1, restarted.2);
            assert_eq!(now.since(before), now);
        }
    }

    #[test]
    fn only_an_amount_is_a_reported_cost() {
        assert_eq!(Cost::reported(Some(0.0)), Cost::Reported(usd(0.0)));
        for raw in [None, Some(-0.5), Some(f64::NAN), Some(f64::INFINITY)] {
            assert_eq!(Cost::reported(raw), Cost::Unpriced, "{raw:?}");
        }
        assert_eq!(usd(f64::MAX).plus(usd(f64::MAX)), usd(f64::MAX));
    }
}
