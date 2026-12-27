//! What runs used: their tokens, and a cost that says where it came from (see `GLOSSARY.md`).

use serde::{Deserialize, Serialize};

use crate::config::{Harness, ModelPrice};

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

/// The estimated cost of `tokens` in USD: each kind of token times its price per million. It isn't
/// rounded, so pricing a run's turns one by one adds up to pricing them together.
pub fn estimate(tokens: Tokens, price: ModelPrice) -> Usd {
    let usd = tokens.uncached_input as f64 * price.input.amount()
        + tokens.cached_input as f64 * price.cached_input.amount()
        + tokens.output as f64 * price.output.amount();
    // Like a sum of amounts, it stops at the largest there is.
    Usd((usd / 1_000_000.0).min(f64::MAX))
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

    /// The usage of a run of `harness`, with an estimated cost when that harness reports none
    /// and its model has a `price`. A reported cost stays as it is, even $0. So does a missing
    /// one from a harness that does report cost: an estimate could count what it reports later.
    pub fn priced(self, harness: Harness, price: Option<ModelPrice>) -> Self {
        match (self.cost, price) {
            (Cost::Unpriced, Some(price)) if !reports_cost(harness) => Self {
                cost: Cost::Estimated(estimate(self.tokens, price)),
                ..self
            },
            _ => self,
        }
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

fn reports_cost(harness: Harness) -> bool {
    COST_REPORTS
        .iter()
        .any(|r| r.harness == harness && r.reports_cost)
}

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

    /// "excl. Codex, Gemini" between `before` and `after`, or nothing at all when there are
    /// none, so a message with nothing left out reads as if there were no such thing.
    pub fn excluded(self, before: &str, after: &str) -> String {
        match self.names().join(", ") {
            names if names.is_empty() => names,
            names => format!("{before}excl. {names}{after}"),
        }
    }
}

/// Where the runs' spend stands against `[studio] budget_usd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetState {
    /// Some of it is left, or no budget is set.
    NotSpent,
    /// The priced amount reached it, leaving out the usage of these harnesses.
    Spent(UnpricedHarnesses),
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

    /// A budget, in USD, is spent once the priced amount reaches it: reported and estimated
    /// cost both count. Unpriced usage doesn't, however much there is, but a spent budget says
    /// whose it leaves out. Amounts are compared as they are, not rounded to cents.
    pub fn against(&self, budget: Option<f64>) -> BudgetState {
        match budget {
            Some(b) if self.priced_usd() >= b => BudgetState::Spent(self.unpriced),
            _ => BudgetState::NotSpent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StudioConfig;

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
    fn unpriced_usage_never_changes_whether_a_budget_is_spent_only_what_it_leaves_out() {
        let codex = |cost| {
            let tokens = Tokens::new(1_000_000_000, 0, 0);
            UsageTotal::of(UsageDelta { tokens, cost }, Some(Harness::Codex))
        };
        for (cents, spent) in [(0, false), (499, false), (500, true), (501, true)] {
            let usd = Usd::parse(f64::from(cents) / 100.0).unwrap();
            for cost in [Cost::Reported(usd), Cost::Estimated(usd)] {
                let mut total = codex(cost);
                let check = |names: &[&str], total: UsageTotal| match total.against(Some(5.0)) {
                    BudgetState::NotSpent => assert!(!spent, "{cents}"),
                    BudgetState::Spent(unpriced) => {
                        assert!(spent, "{cents}");
                        assert_eq!(unpriced.names(), names);
                    }
                };
                check(&[], total);
                total.add(codex(Cost::Unpriced));
                check(&["Codex"], total);
                assert_eq!(total.against(None), BudgetState::NotSpent, "no budget");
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

    /// The price `[pricing]` gives a model with these `keys`.
    fn price(keys: &str) -> ModelPrice {
        let cfg = StudioConfig::parse_toml(&format!("[pricing.m]\n{keys}\n")).unwrap();
        cfg.pricing["m"]
    }

    #[test]
    fn an_estimate_charges_each_kind_of_token_its_own_price() {
        let tokens = Tokens::new(800_000, 400_000, 200_000);
        // $1 of uncached input, $0.05 of cached input and $2 of output.
        let all = price("input = 1.25\ncached_input = 0.125\noutput = 10");
        assert!((estimate(tokens, all).amount() - 3.05).abs() < 1e-9);
        // Without `cached_input`, the cached input is $0.50.
        let no_cached = price("input = 1.25\noutput = 10");
        assert!((estimate(tokens, no_cached).amount() - 3.5).abs() < 1e-9);
        let free = price("input = 0\noutput = 0");
        assert_eq!(estimate(tokens, free), usd(0.0));
        // More than there is an amount for is still an amount.
        let huge = price("input = 1e308\noutput = 1e308");
        let most = Tokens::new(u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(
            Usd::parse(estimate(most, huge).amount()),
            Some(usd(f64::MAX))
        );
    }

    #[test]
    fn an_estimate_is_additive_and_never_falls_as_a_count_grows() {
        let prices = [
            price("input = 1.25\ncached_input = 0.125\noutput = 10"),
            price("input = 0.3\noutput = 2.5"),
            price("input = 0\ncached_input = 0.07\noutput = 0"),
        ];
        for seed in 0..500 {
            let price = prices[seed as usize % prices.len()];
            let deltas = random_usage(seed, 6).into_iter().map(|(d, _)| d.tokens);
            let (mut all, mut apart) = (Tokens::default(), 0.0);
            for t in deltas {
                let more = [
                    Tokens::new(t.uncached_input, 0, 0),
                    Tokens::new(0, t.cached_input, 0),
                    Tokens::new(0, 0, t.output),
                ];
                for one in more {
                    let grown = estimate(all.plus(one), price).amount();
                    assert!(grown >= estimate(all, price).amount(), "{all:?} + {one:?}");
                }
                all = all.plus(t);
                apart += estimate(t, price).amount();
            }
            let together = estimate(all, price).amount();
            assert!((together - apart).abs() < 1e-9, "{together} != {apart}");
        }
    }

    #[test]
    fn a_price_only_gives_a_cost_to_a_harness_that_reports_none() {
        let price = price("input = 1\noutput = 1");
        for seed in 0..500 {
            for (delta, harness) in random_usage(seed, 4) {
                let silent = !matches!(harness, Harness::Claude | Harness::OpenCode);
                let priced = delta.priced(harness, Some(price));
                assert_eq!(priced.tokens, delta.tokens);
                if delta.cost == Cost::Unpriced && silent {
                    assert!(matches!(priced.cost, Cost::Estimated(_)), "{harness:?}");
                } else {
                    assert_eq!(priced, delta, "{harness:?}");
                }
                assert_eq!(delta.priced(harness, None), delta);
            }
        }
    }
}
