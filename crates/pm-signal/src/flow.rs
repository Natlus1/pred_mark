//! Order flow: who is pressing, and how hard.
//!
//! # What this measures, and what it is for
//!
//! Two signed quantities, each at several horizons:
//!
//! * **Trade flow** — signed by the *aggressor's* side. A buyer lifting an offer is
//!   positive. This is the one the venue hands us directly, and it is the less
//!   ambiguous of the two: a print is a completed decision by someone willing to pay
//!   the spread for it.
//! * **Book flow** — signed by which side of the book grew. Cheaper to fake and easier
//!   to cancel, so it is weaker evidence, but it moves first.
//!
//! Both are normalised by total volume over the same horizon, which turns them into a
//! ratio in `[-1, 1]` that is comparable across markets of wildly different activity.
//!
//! # Why several horizons
//!
//! One number cannot distinguish *a market that has been drifting for five minutes*
//! from *a market that just turned*. The difference between a fast and a slow horizon
//! is exactly that turn, and it is what [`FlowTracker::burst`] reports.
//!
//! # What a reward farmer does with it
//!
//! Not what a normal market maker does. The programme pays for **resting**, so a fill
//! is the cost and not the income — and the cost is specifically the *one-sided* fill,
//! because both legs filling leaves a matched set worth exactly $1.
//!
//! So the **magnitude** `|imbalance|` is what raises the expected one-sided fill rate,
//! whichever direction it points: one-sidedness costs us either way. The **sign** says
//! which leg to shrink, which under `Q_min` is the cheap expression of a lean. Neither
//! is a reason to chase the price.
//!
//! # Purity
//!
//! Every method takes `now` rather than reading a clock, so decay is a pure function of
//! its arguments and testable against hand arithmetic.

use std::time::Duration;

use pm_core::{LogicalInstant, Side};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, MathematicalOps};

/// Fast, medium and slow. Fast catches a turn, slow carries the trend, and their
/// difference is the turn itself.
pub const DEFAULT_HALF_LIVES: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// Beyond this many half-lives the remaining weight is under one part in four billion.
/// Clamping here keeps `powd` away from exponents where it is both slow and pointless.
const NEGLIGIBLE_HALF_LIVES: u32 = 32;

/// An exponentially decaying accumulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeDecayedSum {
    value: Decimal,
    last: LogicalInstant,
    half_life: Duration,
}

impl TimeDecayedSum {
    pub fn new(half_life: Duration, now: LogicalInstant) -> Self {
        Self {
            value: Decimal::ZERO,
            last: now,
            half_life,
        }
    }

    /// Adds `amount` at `now`, decaying what was already there.
    pub fn add(&mut self, amount: Decimal, now: LogicalInstant) {
        self.value = self.value_at(now) + amount;
        self.last = now;
    }

    /// The accumulated value decayed to `now`. Does not mutate.
    pub fn value_at(&self, now: LogicalInstant) -> Decimal {
        self.value * self.factor_at(now)
    }

    pub fn half_life(&self) -> Duration {
        self.half_life
    }

    fn factor_at(&self, now: LogicalInstant) -> Decimal {
        let elapsed = now.saturating_duration_since(self.last);
        decay_factor(elapsed, self.half_life)
    }
}

/// `0.5 ^ (elapsed / half_life)`.
///
/// The whole-number part is applied by **repeated halving**, which is exact, and only
/// the fractional remainder goes through `powd`. One half-life must read exactly 0.5
/// and two exactly 0.25 — a decay that drifts in the last digits turns an accumulator
/// that should be stable into one that wanders, and the wandering is invisible.
fn decay_factor(elapsed: Duration, half_life: Duration) -> Decimal {
    if half_life.is_zero() {
        return Decimal::ZERO;
    }
    if elapsed.is_zero() {
        return Decimal::ONE;
    }

    let elapsed_nanos = Decimal::from(elapsed.as_nanos().min(u128::from(u64::MAX)) as u64);
    let half_nanos = Decimal::from(half_life.as_nanos().min(u128::from(u64::MAX)) as u64);
    let ratio = elapsed_nanos / half_nanos;

    if ratio >= Decimal::from(NEGLIGIBLE_HALF_LIVES) {
        return Decimal::ZERO;
    }

    let half = Decimal::new(5, 1);
    let whole = ratio.floor();
    let mut factor = Decimal::ONE;
    for _ in 0..whole.to_u32().unwrap_or(0) {
        factor *= half;
    }
    let fraction = ratio - whole;
    if fraction > Decimal::ZERO {
        factor *= half.powd(fraction);
    }
    factor
}

/// Signed trade and book flow at several horizons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowTracker {
    /// Signed by the aggressor: positive when buyers are lifting.
    trade_flow: Vec<TimeDecayedSum>,
    /// Signed by which side of the book grew.
    book_flow: Vec<TimeDecayedSum>,
    /// Unsigned traded volume, to normalise the signed figure into a ratio.
    volume: Vec<TimeDecayedSum>,
    /// Unsigned book churn, normalising `book_flow` the same way.
    churn: Vec<TimeDecayedSum>,
}

impl FlowTracker {
    pub fn new(half_lives: &[Duration], now: LogicalInstant) -> Self {
        let series = || -> Vec<TimeDecayedSum> {
            half_lives
                .iter()
                .map(|half_life| TimeDecayedSum::new(*half_life, now))
                .collect()
        };
        Self {
            trade_flow: series(),
            book_flow: series(),
            volume: series(),
            churn: series(),
        }
    }

    pub fn with_default_horizons(now: LogicalInstant) -> Self {
        Self::new(&DEFAULT_HALF_LIVES, now)
    }

    pub fn horizons(&self) -> usize {
        self.trade_flow.len()
    }

    /// A print. `aggressor` is the **taker's** side, which is what the venue reports and
    /// what gives the flow its sign.
    pub fn on_trade(&mut self, size: Decimal, aggressor: Side, now: LogicalInstant) {
        if size <= Decimal::ZERO {
            return;
        }
        let signed = match aggressor {
            Side::Buy => size,
            Side::Sell => -size,
        };
        for series in &mut self.trade_flow {
            series.add(signed, now);
        }
        for series in &mut self.volume {
            series.add(size, now);
        }
    }

    /// A level growing or shrinking. `delta` is signed: positive when the level grew.
    ///
    /// A growing **bid** and a shrinking **ask** both read as buying pressure, so the
    /// sign is composed from the side and the direction of the change.
    pub fn on_level_change(&mut self, side: Side, delta: Decimal, now: LogicalInstant) {
        if delta.is_zero() {
            return;
        }
        let signed = match side {
            Side::Buy => delta,
            Side::Sell => -delta,
        };
        for series in &mut self.book_flow {
            series.add(signed, now);
        }
        for series in &mut self.churn {
            series.add(delta.abs(), now);
        }
    }

    /// Decayed traded volume over one horizon.
    ///
    /// Exposed because the queue-position estimate needs it: how exposed a resting
    /// order is depends on how much volume typically arrives against how much sits
    /// ahead of it.
    pub fn volume_at(&self, horizon: usize, now: LogicalInstant) -> Decimal {
        self.volume
            .get(horizon)
            .map(|series| series.value_at(now))
            .unwrap_or(Decimal::ZERO)
    }

    /// Signed trade flow over total volume, in `[-1, 1]`.
    ///
    /// `None` when nothing has traded in the horizon — which is a different statement
    /// from "flow is balanced", and the caller must not conflate them. In a thin
    /// incentivised market it is the common case.
    pub fn trade_imbalance(&self, horizon: usize, now: LogicalInstant) -> Option<Decimal> {
        ratio(self.trade_flow.get(horizon)?, self.volume.get(horizon)?, now)
    }

    /// The same, from book changes rather than prints. Weaker evidence: quotes are free
    /// to cancel, trades are not.
    pub fn book_imbalance(&self, horizon: usize, now: LogicalInstant) -> Option<Decimal> {
        ratio(self.book_flow.get(horizon)?, self.churn.get(horizon)?, now)
    }

    /// How much the fastest horizon has diverged from the slowest.
    ///
    /// Near zero means a market pressing steadily in one direction, which is ordinary.
    /// A large magnitude means it **just turned**, which is the case worth reacting to
    /// immediately rather than on the next coalesced tick.
    pub fn burst(&self, now: LogicalInstant) -> Option<Decimal> {
        let fast = self.trade_imbalance(0, now)?;
        let slow = self.trade_imbalance(self.horizons().checked_sub(1)?, now)?;
        Some(fast - slow)
    }

    /// The strongest imbalance magnitude across every horizon.
    ///
    /// What the fill-rate estimate wants: one-sidedness costs us whichever direction it
    /// points and whichever horizon it shows up on, so the worst case is the honest
    /// input rather than any single window.
    pub fn pressure(&self, now: LogicalInstant) -> Decimal {
        (0..self.horizons())
            .filter_map(|horizon| self.trade_imbalance(horizon, now))
            .map(|imbalance| imbalance.abs())
            .max()
            .unwrap_or(Decimal::ZERO)
    }
}

fn ratio(signed: &TimeDecayedSum, total: &TimeDecayedSum, now: LogicalInstant) -> Option<Decimal> {
    let total = total.value_at(now);
    if total <= Decimal::ZERO {
        return None;
    }
    Some((signed.value_at(now) / total).clamp(-Decimal::ONE, Decimal::ONE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn at(seconds: u64) -> LogicalInstant {
        LogicalInstant::from_nanos(seconds * 1_000_000_000)
    }

    #[test]
    fn one_half_life_halves_the_value_exactly() {
        // Exact, not approximate. A decay that drifts in the last digits turns a stable
        // accumulator into a wandering one, and the wandering is invisible.
        let mut sum = TimeDecayedSum::new(Duration::from_secs(10), at(0));
        sum.add(dec!(100), at(0));

        assert_eq!(sum.value_at(at(0)), dec!(100));
        assert_eq!(sum.value_at(at(10)), dec!(50));
        assert_eq!(sum.value_at(at(20)), dec!(25));
        assert_eq!(sum.value_at(at(30)), dec!(12.5));
    }

    #[test]
    fn a_fractional_half_life_sits_between_the_whole_ones() {
        let mut sum = TimeDecayedSum::new(Duration::from_secs(10), at(0));
        sum.add(dec!(100), at(0));
        let half_way = sum.value_at(at(5));
        assert!(
            half_way < dec!(100) && half_way > dec!(50),
            "expected between 50 and 100, got {half_way}"
        );
    }

    #[test]
    fn a_very_old_value_decays_to_nothing_rather_than_a_tiny_residue() {
        let mut sum = TimeDecayedSum::new(Duration::from_secs(10), at(0));
        sum.add(dec!(1_000_000), at(0));
        assert_eq!(sum.value_at(at(100_000)), Decimal::ZERO);
    }

    #[test]
    fn adding_decays_what_was_already_there() {
        let mut sum = TimeDecayedSum::new(Duration::from_secs(10), at(0));
        sum.add(dec!(100), at(0));
        sum.add(dec!(100), at(10));
        // The first 100 has halved by the time the second arrives.
        assert_eq!(sum.value_at(at(10)), dec!(150));
    }

    #[test]
    fn buyers_lifting_offers_read_as_positive_flow() {
        // The sign convention the whole signal rests on.
        let mut flow = FlowTracker::with_default_horizons(at(0));
        flow.on_trade(dec!(100), Side::Buy, at(0));
        assert_eq!(flow.trade_imbalance(0, at(0)), Some(Decimal::ONE));

        let mut selling = FlowTracker::with_default_horizons(at(0));
        selling.on_trade(dec!(100), Side::Sell, at(0));
        assert_eq!(selling.trade_imbalance(0, at(0)), Some(-Decimal::ONE));
    }

    #[test]
    fn balanced_two_way_trade_reads_as_no_imbalance() {
        let mut flow = FlowTracker::with_default_horizons(at(0));
        flow.on_trade(dec!(100), Side::Buy, at(0));
        flow.on_trade(dec!(100), Side::Sell, at(0));
        assert_eq!(flow.trade_imbalance(0, at(0)), Some(Decimal::ZERO));
    }

    #[test]
    fn a_quiet_market_reports_no_opinion_rather_than_balance() {
        // The distinction that matters in thin incentivised markets, which is where we
        // quote: "nothing traded" is not "flow is balanced".
        let flow = FlowTracker::with_default_horizons(at(0));
        assert_eq!(flow.trade_imbalance(0, at(0)), None);
        assert_eq!(flow.burst(at(0)), None);
        assert_eq!(flow.pressure(at(0)), Decimal::ZERO);
    }

    #[test]
    fn a_growing_bid_and_a_shrinking_ask_both_read_as_buying_pressure() {
        let mut growing = FlowTracker::with_default_horizons(at(0));
        growing.on_level_change(Side::Buy, dec!(500), at(0));
        assert_eq!(growing.book_imbalance(0, at(0)), Some(Decimal::ONE));

        let mut shrinking = FlowTracker::with_default_horizons(at(0));
        shrinking.on_level_change(Side::Sell, dec!(-500), at(0));
        assert_eq!(shrinking.book_imbalance(0, at(0)), Some(Decimal::ONE));
    }

    #[test]
    fn a_market_that_just_turned_shows_a_burst_and_a_steady_one_does_not() {
        // The whole reason for several horizons. Both markets below end up buying; only
        // one of them changed its mind.
        let mut steady = FlowTracker::with_default_horizons(at(0));
        for second in 0..60 {
            steady.on_trade(dec!(10), Side::Buy, at(second));
        }
        let steady_burst = steady.burst(at(60)).expect("traded").abs();

        let mut turned = FlowTracker::with_default_horizons(at(0));
        for second in 0..50 {
            turned.on_trade(dec!(10), Side::Sell, at(second));
        }
        for second in 50..60 {
            turned.on_trade(dec!(10), Side::Buy, at(second));
        }
        let turned_burst = turned.burst(at(60)).expect("traded").abs();

        assert!(
            turned_burst > steady_burst,
            "a turn ({turned_burst}) must register more than a trend ({steady_burst})"
        );
    }

    #[test]
    fn pressure_is_a_magnitude_so_both_directions_cost_the_same() {
        // One-sidedness is the cost whichever way it points: we are filled on one leg
        // and not the other either way.
        let mut buying = FlowTracker::with_default_horizons(at(0));
        buying.on_trade(dec!(100), Side::Buy, at(0));
        let mut selling = FlowTracker::with_default_horizons(at(0));
        selling.on_trade(dec!(100), Side::Sell, at(0));

        assert_eq!(buying.pressure(at(0)), selling.pressure(at(0)));
        assert_eq!(buying.pressure(at(0)), Decimal::ONE);
    }

    #[test]
    fn the_imbalance_is_bounded_however_lopsided_the_flow() {
        let mut flow = FlowTracker::with_default_horizons(at(0));
        for second in 0..100 {
            flow.on_trade(dec!(1000), Side::Buy, at(second));
        }
        let imbalance = flow.trade_imbalance(0, at(100)).expect("traded");
        assert!(imbalance <= Decimal::ONE && imbalance >= -Decimal::ONE);
    }
}
