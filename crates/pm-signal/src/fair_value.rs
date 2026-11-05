//! Cross-market fair value and the basket edge.
//!
//! # What normalisation does and does not give you
//!
//! It is tempting to say: normalise the per-outcome marks so they sum to one, and treat
//! each market's deviation from its normalised value as a mispricing signal. That is
//! wrong, and worth stating plainly because it is an easy mistake to build a strategy on.
//!
//! With marks `m_i` summing to `S`, the normalised value is `m_i / S`, so the deviation
//! is `m_i - m_i/S = m_i (S-1)/S`. Every deviation carries the **same sign**. It is not
//! differential information about which outcome is rich -- it is the overround, spread
//! across the outcomes in proportion to their price. Normalising tells you nothing about
//! relative value that the sum did not already tell you.
//!
//! # What *is* tradeable
//!
//! The sum itself, and specifically the sum of *executable* prices:
//!
//! * `sum of best asks < 1` -- the entire state space can be bought below par. One unit
//!   of every outcome pays exactly $1 at resolution, so this is a risk-free profit, and
//!   it is the opportunistic lift the strategy takes.
//! * `sum of best bids > 1` -- a complete set can be sold above par. Only actionable if
//!   we hold one, or can mint one.
//!
//! Those are real, and they are what [`BasketEdge`] measures. The midpoint sum is
//! reported too, but as a *diagnostic*: a mid-based edge is not executable and treating
//! it as one is how a backtest finds arbitrage that does not exist.
//!
//! Per-market relative value needs an anchor other than the group sum -- order-book
//! imbalance and trade flow, which live in [`crate::flow`].

use pm_core::{FeeSchedule, Liquidity, MarketIndex, Price, Qty, Rounding, Usdc};
use rust_decimal::Decimal;

/// Executable prices for one outcome, in YES space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutcomeQuote {
    pub market: MarketIndex,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    /// Size available at the best ask, which bounds how much of the basket is reachable.
    pub ask_size: Decimal,
    /// Size available at the best bid.
    pub bid_size: Decimal,
}

impl OutcomeQuote {
    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_bid? + self.best_ask?) / Decimal::TWO)
    }

    pub fn spread(&self) -> Option<Decimal> {
        Some(self.best_ask? - self.best_bid?)
    }
}

/// How much a midpoint can be trusted.
///
/// A midpoint estimates fair value only to the extent the book is tight around it. On
/// a market quoted 0.023 / 0.705 the mid of 0.364 is not an estimate of anything -- it
/// is the centre of a 68-cent interval of ignorance. Treating it as a price is how a
/// scanner reports a 17-cent discount on a basket that actually costs 33 cents too
/// much.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MarkQuality {
    /// Spread within a few ticks. The mid is a usable estimate.
    Tight,
    /// Wide enough that the mid carries real error, but still bounded.
    Wide,
    /// So wide the mid says almost nothing. Must not drive a quote.
    Untrustworthy,
}

impl MarkQuality {
    /// Classifies a quote by its width relative to the venue's tick.
    pub fn of(spread: Decimal, tick: Decimal) -> Self {
        if tick <= Decimal::ZERO {
            return Self::Untrustworthy;
        }
        let ticks = spread / tick;
        if ticks <= Decimal::from(4) {
            Self::Tight
        } else if ticks <= Decimal::from(20) {
            Self::Wide
        } else {
            Self::Untrustworthy
        }
    }

    pub fn is_usable(self) -> bool {
        self != Self::Untrustworthy
    }
}

/// Why no consensus could be formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FairValueProblem {
    /// At least one leg has no two-sided quote.
    MissingQuotes,
    /// Outside an exhaustive group the marks have no reason to sum to one.
    NotExhaustive,
    /// The marks do not normalise.
    DegenerateSum,
    /// Some leg's book is too wide for its midpoint to mean anything, so the group
    /// consensus would inherit that fiction.
    TooWide,
}

/// Consensus marks across a mutually exclusive group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FairValue {
    Ok {
        /// Per-market normalised probability, summing to one.
        normalised: Vec<Decimal>,
        /// The raw midpoint sum before normalisation. Above one is an overround.
        raw_sum: Decimal,
        /// Half the total bid-ask width across the group -- the error bar on
        /// `raw_sum`.
        ///
        /// A deviation smaller than this is noise. The Spotify example sums to 0.829
        /// with an uncertainty of 0.502: an apparent 17-cent discount inside a
        /// 50-cent error bar is not a signal.
        uncertainty: Decimal,
        /// Per-market mark quality, in market-index order.
        quality: Vec<MarkQuality>,
    },
    /// Fails closed: every consumer must treat this as "no opinion", never a default.
    Unavailable(FairValueProblem),
}

impl FairValue {
    /// Builds consensus marks from the group's midpoints.
    ///
    /// Requires *every* market to have a two-sided mark. A partial group cannot be
    /// normalised meaningfully, and guessing the missing legs would put invented
    /// numbers into the quote engine.
    pub fn from_quotes(quotes: &[OutcomeQuote], exhaustive: bool, tick: Decimal) -> Self {
        if quotes.is_empty() {
            return Self::Unavailable(FairValueProblem::MissingQuotes);
        }
        if !exhaustive {
            // Outside an exhaustive group the marks have no reason to sum to one, so
            // normalising them asserts something untrue.
            return Self::Unavailable(FairValueProblem::NotExhaustive);
        }
        let mids: Vec<Decimal> = match quotes.iter().map(OutcomeQuote::mid).collect() {
            Some(mids) => mids,
            None => return Self::Unavailable(FairValueProblem::MissingQuotes),
        };

        let quality: Vec<MarkQuality> = quotes
            .iter()
            .map(|quote| {
                quote
                    .spread()
                    .map(|spread| MarkQuality::of(spread, tick))
                    .unwrap_or(MarkQuality::Untrustworthy)
            })
            .collect();

        // One fictional leg poisons the whole consensus, because normalising
        // redistributes its error across every other outcome.
        if quality.iter().any(|q| !q.is_usable()) {
            return Self::Unavailable(FairValueProblem::TooWide);
        }

        let raw_sum: Decimal = mids.iter().copied().sum();
        if raw_sum <= Decimal::ZERO {
            return Self::Unavailable(FairValueProblem::DegenerateSum);
        }

        let uncertainty = quotes
            .iter()
            .filter_map(OutcomeQuote::spread)
            .sum::<Decimal>()
            / Decimal::TWO;

        Self::Ok {
            normalised: mids.iter().map(|mid| mid / raw_sum).collect(),
            raw_sum,
            uncertainty,
            quality,
        }
    }

    /// A mark for a single market, from its own book and nothing else.
    ///
    /// # Why this is separate from [`Self::from_quotes`], and weaker
    ///
    /// `from_quotes` refuses a non-exhaustive group, correctly: outside one, the marks
    /// have no reason to sum to one and normalising them asserts something untrue. But
    /// most incentivised markets are *not* members of an exhaustive group, so an engine
    /// wired only to `from_quotes` declines to quote nearly everything and looks broken
    /// rather than cautious.
    ///
    /// This is the honest fallback: a single market's midpoint, carrying no
    /// cross-market information at all. It is **not** better than the group consensus
    /// and must never be preferred to it — it is what there is when there is no group.
    ///
    /// The one guarantee it does keep is the quality gate. A midpoint from a book
    /// quoted 0.023 / 0.705 is the centre of a 68-cent interval of ignorance, not an
    /// estimate, so an `Untrustworthy` spread yields `Unavailable(TooWide)` rather than
    /// a number. Failing closed matters more here than in the group case, because there
    /// are no other legs whose tightness might have covered for it.
    pub fn single_market(best_bid: Option<Decimal>, best_ask: Option<Decimal>, tick: Decimal) -> Self {
        let quote = OutcomeQuote {
            market: MarketIndex(0),
            best_bid,
            best_ask,
            ask_size: Decimal::ZERO,
            bid_size: Decimal::ZERO,
        };
        let (Some(mid), Some(spread)) = (quote.mid(), quote.spread()) else {
            return Self::Unavailable(FairValueProblem::MissingQuotes);
        };
        if mid <= Decimal::ZERO || mid >= Decimal::ONE {
            return Self::Unavailable(FairValueProblem::DegenerateSum);
        }
        let quality = MarkQuality::of(spread, tick);
        if !quality.is_usable() {
            return Self::Unavailable(FairValueProblem::TooWide);
        }

        Self::Ok {
            // Not normalised, because there is nothing to normalise against. The one
            // "probability" here is the midpoint itself.
            normalised: vec![mid],
            raw_sum: mid,
            uncertainty: spread / Decimal::TWO,
            quality: vec![quality],
        }
    }

    /// A mark for a single market from its **size-weighted** touch.
    ///
    /// ```text
    /// microprice = (bid · ask_size + ask · bid_size) / (bid_size + ask_size)
    /// ```
    ///
    /// Strictly better than [`Self::single_market`] as an estimate of where the next
    /// trade prints, because the midpoint throws away the one piece of information the
    /// touch actually carries: how much is resting on each side. A book quoted
    /// 0.49/0.51 with 500 bid and 5 offered is not worth 0.50 — the offer is one small
    /// order from vanishing, and the midpoint says nothing about that.
    ///
    /// Every quality gate from `single_market` applies unchanged. Weighting a midpoint
    /// by size does not make a 68-cent spread informative; it makes it a differently
    /// placed point inside the same interval of ignorance.
    ///
    /// # A consequence worth knowing
    ///
    /// The reward programme centres its band on the venue's **plain** midpoint, so a
    /// microprice fair value and `scoring_mid` diverge exactly when the book is
    /// imbalanced. That is a feature: it is precisely when the band is centred
    /// somewhere we do not believe, and the caller's divergence gate should fire.
    pub fn from_microprice(
        best_bid: Option<Decimal>,
        bid_size: Decimal,
        best_ask: Option<Decimal>,
        ask_size: Decimal,
        tick: Decimal,
    ) -> Self {
        let quote = OutcomeQuote {
            market: MarketIndex(0),
            best_bid,
            best_ask,
            ask_size,
            bid_size,
        };
        let (Some(bid), Some(ask), Some(spread)) = (best_bid, best_ask, quote.spread()) else {
            return Self::Unavailable(FairValueProblem::MissingQuotes);
        };

        let total = bid_size + ask_size;
        // With no size on either side there is no imbalance to weight by, and the
        // midpoint is the honest answer rather than a division by zero.
        let mark = if total <= Decimal::ZERO {
            (bid + ask) / Decimal::TWO
        } else {
            (bid * ask_size + ask * bid_size) / total
        };

        if mark <= Decimal::ZERO || mark >= Decimal::ONE {
            return Self::Unavailable(FairValueProblem::DegenerateSum);
        }
        let quality = MarkQuality::of(spread, tick);
        if !quality.is_usable() {
            return Self::Unavailable(FairValueProblem::TooWide);
        }

        Self::Ok {
            normalised: vec![mark],
            raw_sum: mark,
            uncertainty: spread / Decimal::TWO,
            quality: vec![quality],
        }
    }

    pub fn get(&self, market: MarketIndex) -> Option<Decimal> {
        match self {
            Self::Ok { normalised, .. } => normalised.get(market.get()).copied(),
            Self::Unavailable(_) => None,
        }
    }

    /// Quality of one market's mark.
    pub fn quality(&self, market: MarketIndex) -> Option<MarkQuality> {
        match self {
            Self::Ok { quality, .. } => quality.get(market.get()).copied(),
            Self::Unavailable(_) => None,
        }
    }

    /// Error bar on the midpoint sum.
    pub fn uncertainty(&self) -> Option<Decimal> {
        match self {
            Self::Ok { uncertainty, .. } => Some(*uncertainty),
            Self::Unavailable(_) => None,
        }
    }

    /// Whether the overround is larger than the error bar around it.
    ///
    /// A deviation smaller than the summed half-spreads is indistinguishable from the
    /// books simply being wide, and must never be reported as a mispricing.
    pub fn overround_is_informative(&self) -> bool {
        match self {
            Self::Ok {
                raw_sum,
                uncertainty,
                ..
            } => (raw_sum - Decimal::ONE).abs() > *uncertainty,
            Self::Unavailable(_) => false,
        }
    }

    pub fn problem(&self) -> Option<FairValueProblem> {
        match self {
            Self::Unavailable(problem) => Some(*problem),
            Self::Ok { .. } => None,
        }
    }

    /// Per-market marks in a form the risk engine can consume directly.
    pub fn marks(&self, markets: usize) -> Vec<Option<Decimal>> {
        (0..markets)
            .map(|index| self.get(MarketIndex(index as u16)))
            .collect()
    }

    pub fn is_available(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// The midpoint overround, `sum - 1`.
    ///
    /// Diagnostic only. A mid is not a price anyone will trade at, so an "edge" derived
    /// from it is not executable -- see [`BasketEdge`] for the real one.
    pub fn midpoint_overround(&self) -> Option<Decimal> {
        match self {
            Self::Ok { raw_sum, .. } => Some(raw_sum - Decimal::ONE),
            Self::Unavailable(_) => None,
        }
    }
}

/// Which direction a complete-set trade goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasketSide {
    /// Buy one unit of every outcome for less than $1.
    Buy,
    /// Sell a complete set for more than $1. Needs the set in hand, or minted.
    Sell,
}

/// A genuinely executable complete-set opportunity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasketEdge {
    pub side: BasketSide,
    /// Sum of the executable prices across every leg.
    pub leg_sum: Decimal,
    /// Gross edge per unit, before fees: `1 - leg_sum` for a buy.
    pub gross_per_unit: Decimal,
    /// Net of the taker fees every leg would pay.
    pub net_per_unit: Decimal,
    /// Largest size reachable, bounded by the thinnest leg.
    pub max_size: Qty,
    /// Total net profit at `max_size`.
    pub net_total: Usdc,
}

impl BasketEdge {
    pub fn is_profitable(&self) -> bool {
        self.net_per_unit > Decimal::ZERO && !self.max_size.is_zero()
    }
}

/// Finds a complete-set arbitrage, if one is executable right now.
///
/// Fees are charged on **every leg** as a taker, because lifting a basket means
/// crossing the spread N times. That is why a one-tick overround is usually not an
/// opportunity: on the live politics schedule the fees alone exceed it.
pub fn basket_edge(
    quotes: &[OutcomeQuote],
    fees: &[FeeSchedule],
    tick: pm_core::Tick,
    exhaustive: bool,
) -> Option<BasketEdge> {
    if !exhaustive || quotes.is_empty() {
        return None;
    }

    let buy = evaluate_basket(quotes, fees, tick, BasketSide::Buy);
    let sell = evaluate_basket(quotes, fees, tick, BasketSide::Sell);

    match (buy, sell) {
        (Some(buy), Some(sell)) => {
            Some(if buy.net_per_unit >= sell.net_per_unit { buy } else { sell })
        }
        (Some(edge), None) | (None, Some(edge)) => Some(edge),
        (None, None) => None,
    }
}

fn evaluate_basket(
    quotes: &[OutcomeQuote],
    fees: &[FeeSchedule],
    tick: pm_core::Tick,
    side: BasketSide,
) -> Option<BasketEdge> {
    let mut leg_sum = Decimal::ZERO;
    let mut max_size = Decimal::MAX;
    let mut fee_per_unit = Decimal::ZERO;

    for quote in quotes {
        let (price, size) = match side {
            BasketSide::Buy => (quote.best_ask?, quote.ask_size),
            BasketSide::Sell => (quote.best_bid?, quote.bid_size),
        };
        leg_sum += price;
        max_size = max_size.min(size);

        // Each leg is crossed, so each pays the taker rate.
        let schedule = fees.get(quote.market.get()).copied().unwrap_or(FeeSchedule::ZERO);
        if let Ok(price) = Price::new(price, tick)
            && let Ok(unit) = Qty::new(Decimal::ONE)
        {
            fee_per_unit += schedule.charge(Liquidity::Taker, price, unit).get();
        }
    }

    let gross_per_unit = match side {
        BasketSide::Buy => Decimal::ONE - leg_sum,
        BasketSide::Sell => leg_sum - Decimal::ONE,
    };
    let net_per_unit = gross_per_unit - fee_per_unit;

    let max_size = Qty::clamped(if max_size == Decimal::MAX {
        Decimal::ZERO
    } else {
        max_size
    });

    Some(BasketEdge {
        side,
        leg_sum,
        gross_per_unit,
        net_per_unit,
        max_size,
        net_total: Usdc::from_decimal(net_per_unit * max_size.get(), Rounding::ForUs),
    })
}

#[cfg(test)]
mod tests {
    use pm_core::Tick;
    use rust_decimal_macros::dec;

    use super::*;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn quote(market: u16, bid: Decimal, ask: Decimal, size: Decimal) -> OutcomeQuote {
        OutcomeQuote {
            market: MarketIndex(market),
            best_bid: Some(bid),
            best_ask: Some(ask),
            ask_size: size,
            bid_size: size,
        }
    }

    /// The live politics schedule: takers only, 4%.
    fn live_fees(n: usize) -> Vec<FeeSchedule> {
        vec![FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25)); n]
    }

    fn no_fees(n: usize) -> Vec<FeeSchedule> {
        vec![FeeSchedule::ZERO; n]
    }

    #[test]
    fn a_lone_market_gets_a_mark_from_its_own_book() {
        // Without this the engine declines nearly every incentivised market, because
        // most of them are not members of an exhaustive group, and looks broken rather
        // than cautious.
        let fair = FairValue::single_market(Some(dec!(0.49)), Some(dec!(0.51)), dec!(0.01));
        assert_eq!(fair.get(MarketIndex(0)), Some(dec!(0.50)));
        assert_eq!(fair.quality(MarketIndex(0)), Some(MarkQuality::Tight));
        assert_eq!(fair.uncertainty(), Some(dec!(0.01)));
    }

    #[test]
    fn the_microprice_leans_toward_the_thinner_side() {
        // The information the midpoint throws away. 500 bid against 5 offered means the
        // offer is one small order from vanishing, so fair value sits well above 0.50.
        let heavy_bid =
            FairValue::from_microprice(Some(dec!(0.49)), dec!(500), Some(dec!(0.51)), dec!(5), dec!(0.01));
        let mark = heavy_bid.get(MarketIndex(0)).expect("a mark");
        assert!(mark > dec!(0.509), "expected a lean toward the ask, got {mark}");

        // And symmetrically the other way.
        let heavy_ask =
            FairValue::from_microprice(Some(dec!(0.49)), dec!(5), Some(dec!(0.51)), dec!(500), dec!(0.01));
        let mark = heavy_ask.get(MarketIndex(0)).expect("a mark");
        assert!(mark < dec!(0.491), "expected a lean toward the bid, got {mark}");
    }

    #[test]
    fn a_balanced_book_prices_exactly_at_the_midpoint() {
        // The degenerate case must not drift: equal size either side carries no
        // information, so the microprice and the midpoint must agree exactly.
        let balanced =
            FairValue::from_microprice(Some(dec!(0.49)), dec!(250), Some(dec!(0.51)), dec!(250), dec!(0.01));
        assert_eq!(balanced.get(MarketIndex(0)), Some(dec!(0.50)));

        // And with no size at all, there is no imbalance to weight by.
        let sizeless =
            FairValue::from_microprice(Some(dec!(0.49)), Decimal::ZERO, Some(dec!(0.51)), Decimal::ZERO, dec!(0.01));
        assert_eq!(sizeless.get(MarketIndex(0)), Some(dec!(0.50)));
    }

    #[test]
    fn weighting_by_size_does_not_rescue_an_unreadable_book() {
        // A 68-cent spread is an interval of ignorance however the point inside it is
        // chosen. Every gate from `single_market` applies unchanged.
        assert_eq!(
            FairValue::from_microprice(Some(dec!(0.023)), dec!(500), Some(dec!(0.705)), dec!(5), dec!(0.01)),
            FairValue::Unavailable(FairValueProblem::TooWide)
        );
        assert_eq!(
            FairValue::from_microprice(None, dec!(500), Some(dec!(0.51)), dec!(5), dec!(0.01)),
            FairValue::Unavailable(FairValueProblem::MissingQuotes)
        );
    }

    #[test]
    fn a_lone_market_with_a_wide_book_yields_no_mark_at_all() {
        // The Spotify lesson, and it binds harder here than in a group: there are no
        // other legs whose tightness might cover for this one. 0.023 / 0.705 is the
        // centre of a 68-cent interval of ignorance, not an estimate.
        let fair = FairValue::single_market(Some(dec!(0.023)), Some(dec!(0.705)), dec!(0.01));
        assert_eq!(fair, FairValue::Unavailable(FairValueProblem::TooWide));
        assert_eq!(fair.get(MarketIndex(0)), None);
    }

    #[test]
    fn a_one_sided_lone_market_fails_closed() {
        for (bid, ask) in [
            (Some(dec!(0.49)), None),
            (None, Some(dec!(0.51))),
            (None, None),
        ] {
            assert_eq!(
                FairValue::single_market(bid, ask, dec!(0.01)),
                FairValue::Unavailable(FairValueProblem::MissingQuotes)
            );
        }
    }

    #[test]
    fn a_lone_market_pinned_at_a_boundary_is_not_a_probability() {
        // A mark of exactly 0 or 1 says the outcome is settled. If it were, the market
        // would not be quoting, so this is a broken book rather than certainty.
        assert_eq!(
            FairValue::single_market(Some(dec!(0.99)), Some(dec!(1.01)), dec!(0.01)),
            FairValue::Unavailable(FairValueProblem::DegenerateSum)
        );
        assert_eq!(
            FairValue::single_market(Some(dec!(-0.01)), Some(dec!(0.01)), dec!(0.01)),
            FairValue::Unavailable(FairValueProblem::DegenerateSum)
        );
    }

    #[test]
    fn normalised_marks_sum_to_one_and_strip_the_overround() {
        // The real Michigan touch: 0.815 and 0.185 mid, summing to exactly 1.
        let quotes = [
            quote(0, dec!(0.81), dec!(0.82), dec!(100)),
            quote(1, dec!(0.18), dec!(0.19), dec!(100)),
        ];
        let fair = FairValue::from_quotes(&quotes, true, dec!(0.01));

        let marks = fair.marks(2);
        let total: Decimal = marks.iter().flatten().copied().sum();
        assert_eq!(total, Decimal::ONE);
        assert_eq!(fair.midpoint_overround(), Some(Decimal::ZERO));
    }

    #[test]
    fn normalisation_carries_no_relative_value_information() {
        // The point of the module docs, pinned as a test: every market's deviation from
        // its normalised value has the same sign, because it is just the overround
        // redistributed. Anyone reaching for this as a mispricing signal is mistaken.
        let quotes = [
            quote(0, dec!(0.60), dec!(0.62), dec!(100)),
            quote(1, dec!(0.44), dec!(0.46), dec!(100)),
        ];
        let fair = FairValue::from_quotes(&quotes, true, dec!(0.01));

        let deviations: Vec<Decimal> = quotes
            .iter()
            .map(|q| q.mid().unwrap() - fair.get(q.market).unwrap())
            .collect();

        assert!(
            deviations.iter().all(|d| *d > Decimal::ZERO),
            "all deviations share a sign: {deviations:?}"
        );
    }

    #[test]
    fn a_basket_buyable_below_par_is_a_real_arbitrage() {
        // Asks summing below 1: buy every outcome, collect exactly $1 at resolution.
        let quotes = [
            quote(0, dec!(0.60), dec!(0.61), dec!(500)),
            quote(1, dec!(0.34), dec!(0.35), dec!(200)),
        ];
        let edge = basket_edge(&quotes, &no_fees(2), tick(), true).unwrap();

        assert_eq!(edge.side, BasketSide::Buy);
        assert_eq!(edge.leg_sum, dec!(0.96));
        assert_eq!(edge.gross_per_unit, dec!(0.04));
        assert_eq!(edge.max_size.get(), dec!(200), "bounded by the thinnest leg");
        assert_eq!(edge.net_total.get(), dec!(8));
        assert!(edge.is_profitable());
    }

    #[test]
    fn fees_on_every_leg_destroy_a_thin_basket_edge() {
        // The reason a one-tick overround is not an opportunity on this venue: lifting
        // a basket crosses the spread on every leg, and each leg pays the taker rate.
        let quotes = [
            quote(0, dec!(0.80), dec!(0.81), dec!(500)),
            quote(1, dec!(0.17), dec!(0.18), dec!(500)),
        ];

        let gross = basket_edge(&quotes, &no_fees(2), tick(), true).unwrap();
        assert_eq!(gross.gross_per_unit, dec!(0.01), "a cent of raw edge");
        assert!(gross.is_profitable());

        let net = basket_edge(&quotes, &live_fees(2), tick(), true).unwrap();
        assert!(
            !net.is_profitable(),
            "fees of {} exceed the cent of edge",
            net.gross_per_unit - net.net_per_unit
        );
    }

    #[test]
    fn a_basket_sellable_above_par_is_found_too() {
        let quotes = [
            quote(0, dec!(0.70), dec!(0.71), dec!(100)),
            quote(1, dec!(0.35), dec!(0.36), dec!(100)),
        ];
        let edge = basket_edge(&quotes, &no_fees(2), tick(), true).unwrap();

        assert_eq!(edge.side, BasketSide::Sell);
        assert_eq!(edge.leg_sum, dec!(1.05));
        assert_eq!(edge.gross_per_unit, dec!(0.05));
    }

    #[test]
    fn an_efficiently_priced_group_offers_nothing() {
        // The real Michigan book. Both directions are negative, so nothing is taken.
        let quotes = [
            quote(0, dec!(0.81), dec!(0.82), dec!(1833)),
            quote(1, dec!(0.18), dec!(0.19), dec!(1068)),
        ];
        let edge = basket_edge(&quotes, &live_fees(2), tick(), true).unwrap();

        assert!(!edge.is_profitable());
        assert!(edge.gross_per_unit <= Decimal::ZERO);
    }

    #[test]
    fn a_non_exhaustive_group_has_no_basket_and_no_consensus() {
        // Outside an exhaustive group the marks have no reason to sum to one, so both
        // normalising them and buying "the basket" assert something untrue.
        let quotes = [
            quote(0, dec!(0.30), dec!(0.31), dec!(100)),
            quote(1, dec!(0.30), dec!(0.31), dec!(100)),
        ];

        assert!(basket_edge(&quotes, &no_fees(2), tick(), false).is_none());
        assert!(!FairValue::from_quotes(&quotes, false, dec!(0.01)).is_available());
    }

    #[test]
    fn a_partial_group_yields_no_consensus_rather_than_a_guess() {
        let quotes = [
            quote(0, dec!(0.60), dec!(0.62), dec!(100)),
            OutcomeQuote {
                market: MarketIndex(1),
                best_bid: None,
                best_ask: None,
                ask_size: Decimal::ZERO,
                bid_size: Decimal::ZERO,
            },
        ];

        let fair = FairValue::from_quotes(&quotes, true, dec!(0.01));
        assert!(!fair.is_available());
        assert_eq!(fair.problem(), Some(FairValueProblem::MissingQuotes));
        assert_eq!(fair.marks(2), vec![None, None]);
        // And no basket, because one leg cannot be executed at all.
        assert!(basket_edge(&quotes, &no_fees(2), tick(), true).is_none());
    }

    #[test]
    fn the_better_of_the_two_directions_is_reported() {
        // Buying is 4c of edge; selling is negative. The buy must win.
        let quotes = [
            quote(0, dec!(0.50), dec!(0.51), dec!(100)),
            quote(1, dec!(0.40), dec!(0.45), dec!(100)),
        ];
        let edge = basket_edge(&quotes, &no_fees(2), tick(), true).unwrap();

        assert_eq!(edge.side, BasketSide::Buy);
        assert_eq!(edge.gross_per_unit, dec!(0.04));
    }

    /// The live "#2 Spotify song in the US this week" book, captured 2026-11-01.
    ///
    /// The case that proved a midpoint-based signal is not merely imprecise but
    /// actively misleading: its midpoints sum to 0.829, which reads as a 17-cent
    /// discount, while buying the set costs 1.331.
    fn spotify_book() -> Vec<OutcomeQuote> {
        [
            (dec!(0.07), dec!(0.33)),
            (dec!(0.023), dec!(0.705)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.001), dec!(0.029)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.23), dec!(0.24)),
        ]
        .iter()
        .enumerate()
        .map(|(index, (bid, ask))| OutcomeQuote {
            market: MarketIndex(index as u16),
            best_bid: Some(*bid),
            best_ask: Some(*ask),
            ask_size: dec!(100),
            bid_size: dec!(100),
        })
        .collect()
    }

    #[test]
    fn a_midpoint_discount_can_hide_a_large_executable_loss() {
        // The whole reason executable prices are the only ones that count.
        let quotes = spotify_book();

        let mid_sum: Decimal = quotes.iter().filter_map(OutcomeQuote::mid).sum();
        let ask_sum: Decimal = quotes.iter().filter_map(|q| q.best_ask).sum();

        assert_eq!(mid_sum, dec!(0.829), "looks like a 17-cent discount");
        assert_eq!(ask_sum, dec!(1.331), "buying it actually costs 33 cents too much");

        // And the executable edge correctly reports the loss rather than the discount.
        let edge = basket_edge(&quotes, &no_fees(7), tick(), true).unwrap();
        assert!(!edge.is_profitable());
        assert_eq!(edge.gross_per_unit, dec!(-0.331));
    }

    #[test]
    fn a_book_too_wide_to_price_yields_no_consensus_at_all() {
        // One 68-cent-wide leg makes the whole normalised vector fiction, because
        // normalising redistributes that error across every other outcome.
        let fair = FairValue::from_quotes(&spotify_book(), true, dec!(0.01));

        assert!(!fair.is_available());
        assert_eq!(fair.problem(), Some(FairValueProblem::TooWide));
        assert_eq!(fair.get(MarketIndex(0)), None);
    }

    #[test]
    fn an_overround_smaller_than_its_error_bar_is_not_a_signal() {
        // Two legs quoted 10 ticks wide. The midpoint sum deviates from one by less
        // than the summed half-spreads, so the deviation is indistinguishable from
        // the books simply being wide.
        let quotes = [
            OutcomeQuote {
                market: MarketIndex(0),
                best_bid: Some(dec!(0.45)),
                best_ask: Some(dec!(0.55)),
                ask_size: dec!(100),
                bid_size: dec!(100),
            },
            OutcomeQuote {
                market: MarketIndex(1),
                best_bid: Some(dec!(0.40)),
                best_ask: Some(dec!(0.50)),
                ask_size: dec!(100),
                bid_size: dec!(100),
            },
        ];
        let fair = FairValue::from_quotes(&quotes, true, dec!(0.01));

        assert!(fair.is_available(), "10 ticks is wide but still usable");
        assert_eq!(fair.midpoint_overround(), Some(dec!(-0.05)));
        assert_eq!(fair.uncertainty(), Some(dec!(0.10)));
        assert!(
            !fair.overround_is_informative(),
            "a 5-cent deviation inside a 10-cent error bar means nothing"
        );
    }

    #[test]
    fn a_tight_book_can_produce_an_informative_overround() {
        let quotes = [
            OutcomeQuote {
                market: MarketIndex(0),
                best_bid: Some(dec!(0.60)),
                best_ask: Some(dec!(0.61)),
                ask_size: dec!(100),
                bid_size: dec!(100),
            },
            OutcomeQuote {
                market: MarketIndex(1),
                best_bid: Some(dec!(0.30)),
                best_ask: Some(dec!(0.31)),
                ask_size: dec!(100),
                bid_size: dec!(100),
            },
        ];
        let fair = FairValue::from_quotes(&quotes, true, dec!(0.01));

        assert_eq!(fair.quality(MarketIndex(0)), Some(MarkQuality::Tight));
        assert_eq!(fair.uncertainty(), Some(dec!(0.01)));
        // Sum is 0.905, deviating 9.5c against a 1c error bar.
        assert!(fair.overround_is_informative());
    }

    #[test]
    fn mark_quality_is_measured_in_ticks_not_cents() {
        // A one-cent spread is tight on a 0.01 grid and very wide on a 0.001 one.
        assert_eq!(MarkQuality::of(dec!(0.01), dec!(0.01)), MarkQuality::Tight);
        assert_eq!(MarkQuality::of(dec!(0.01), dec!(0.001)), MarkQuality::Wide);
        assert_eq!(MarkQuality::of(dec!(0.26), dec!(0.01)), MarkQuality::Untrustworthy);
        assert!(!MarkQuality::of(dec!(0.682), dec!(0.01)).is_usable());
    }

    #[test]
    fn a_three_way_basket_works_the_same_as_a_two_way_one() {
        let quotes = [
            quote(0, dec!(0.45), dec!(0.46), dec!(100)),
            quote(1, dec!(0.30), dec!(0.31), dec!(80)),
            quote(2, dec!(0.17), dec!(0.18), dec!(150)),
        ];
        let edge = basket_edge(&quotes, &no_fees(3), tick(), true).unwrap();

        assert_eq!(edge.leg_sum, dec!(0.95));
        assert_eq!(edge.max_size.get(), dec!(80));
        assert_eq!(edge.net_total.get(), dec!(4));
    }
}
