//! Scoring a market for whether it is worth quoting.
//!
//! # The question this answers
//!
//! Everything else in this system assumes a market worth quoting has already been
//! found. This module decides that, and at a small capital base it is the component
//! that determines whether any of the rest earns money.
//!
//! # What actually pays
//!
//! Two sources, and they are not equally knowable:
//!
//! * **Liquidity rewards** are calculable. The venue publishes a daily rate and an
//!   eligibility band, and our share is roughly our resting size over the total resting
//!   inside that band. That ratio is observable, so the estimate is an estimate of
//!   something real.
//! * **Spread capture** is not. It needs a fill rate, which needs a queue model, which
//!   needs assumptions this module has no business making. So it is reported as a
//!   *qualitative* flag -- is there room to quote inside the touch at all -- rather
//!   than folded into a dollar figure that would look more precise than it is.
//!
//! The headline number is therefore reward-driven, and deliberately conservative:
//! anything it cannot calculate honestly, it does not claim.
//!
//! # Why the queue matters more than the spread
//!
//! On a one-tick book, resting at the touch means joining behind whatever is already
//! there. The live Michigan market has ~1,800 shares at the touch; a $1,000 book buys
//! roughly 1,200. Being last in that queue means essentially never filling passively
//! except when the market runs through the level -- which is the one time a fill hurts.
//! So a thick touch is disqualifying in a way a thin spread is not.

use pm_core::{Qty, Rounding, Usdc};
use pm_rewards::RewardParams;
use rust_decimal::Decimal;

/// Thresholds a market must clear to be worth quoting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hurdle {
    /// Minimum expected daily return on the capital the quote would tie up, in basis
    /// points. A market below this is not worth the operational risk.
    pub min_daily_return_bps: Decimal,
    /// Above this, our score is so small a fraction of the band that rewards round to
    /// nothing.
    ///
    /// Measured as `band_depth / our Q_min`. Our `Q_min` is one leg's size, not both
    /// legs summed, so this constant is twice what it would be if the ratio were taken
    /// against the capital we post.
    pub max_band_depth_ratio: Decimal,
    /// Longest acceptable time to resolution. Capital locked in a complete set is
    /// unavailable until then, so a distant event needs a much larger edge.
    pub max_days_to_resolution: Decimal,
    /// Below this the market is too thin to trust the quotes at all.
    pub min_liquidity: Usdc,
    /// Widest spread, in ticks, a market may have and still be quotable.
    ///
    /// Liquidity is not one number. A market can carry a large `liquidity` figure and
    /// still be unquotable because its touch is 26 cents wide: there is no fair value
    /// to quote around, the reward band becomes meaningless, and any mid-derived
    /// estimate is fiction. This is the gate that catches that case.
    pub max_spread_ticks: Decimal,
    /// Minimum total reward expected before the market resolves.
    ///
    /// A high *rate* on a market with an hour left is not an opportunity. Without this
    /// floor the ranking is dominated by same-day sports props whose headline bp/day
    /// is arithmetically true and practically meaningless.
    pub min_total_reward: Usdc,
    /// Most capital that may sit in any one market, which decides whether the reward
    /// programme's minimum size is reachable at all.
    ///
    /// Distinct from the quote size passed to [`score`]: that is what we chose, this is
    /// the ceiling on what we *could* choose. Without it the scanner cannot tell
    /// "quote bigger" from "this market is out of reach".
    pub capital_per_market: Usdc,
}

impl Default for Hurdle {
    fn default() -> Self {
        Self {
            // 10bp/day is roughly 44% annualised. Ambitious, but the whole point of
            // scanning is to find the few markets that clear a real bar.
            min_daily_return_bps: Decimal::from(10),
            // 400, not 200. The threshold was calibrated against a numerator of
            // `2 * quote_size`; halving the numerator to the correct `Q_min` would
            // otherwise have silently tightened this gate as a side effect of a bug
            // fix, filtering out markets that were never meant to be filtered. The
            // same markets are screened as before, and `min_daily_return_bps` remains
            // the gate that actually decides.
            max_band_depth_ratio: Decimal::from(400),
            max_days_to_resolution: Decimal::from(14),
            min_liquidity: Usdc::exact(Decimal::from(5_000)),
            max_spread_ticks: Decimal::from(10),
            min_total_reward: Usdc::exact(Decimal::from(5)),
            // 25% of a $1,000 book, matching `Limits::for_capital`'s per-market
            // fraction. The binary overrides this from the configured capital; the
            // default exists so a unit test does not have to.
            capital_per_market: Usdc::exact(Decimal::from(250)),
        }
    }
}

/// What the scanner observed about one market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketObservation {
    pub event_title: String,
    pub question: String,
    pub condition_id: String,
    pub slug: String,
    /// Best bid and ask on the YES token.
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub tick_size: Decimal,
    pub min_order_size: Qty,
    /// Resting size at the best bid -- the queue we would join.
    pub touch_depth: Decimal,
    /// Total resting size within the reward band, across both sides. Our competition
    /// for the reward pool, unweighted.
    pub band_depth: Decimal,
    /// The same depth with the venue's `((v-s)/v)^2` distance weighting applied.
    ///
    /// Carried *alongside* the raw figure rather than replacing it, because the
    /// interesting quantity is their **ratio**: it says how concentrated the
    /// competition is near the midpoint. A market whose depth is parked at the band
    /// edge scores almost nothing and is cheap to compete in; one whose depth sits on
    /// the mid is not, at identical raw depth. Ranking on the raw number alone cannot
    /// tell those apart.
    pub band_depth_weighted: Decimal,
    /// USDC per day in the reward pool, zero if the market is not incentivised.
    pub reward_rate_per_day: Decimal,
    /// Reward eligibility band, in cents from the midpoint.
    pub reward_max_spread_cents: Decimal,
    /// Minimum resting size for an order to score.
    pub reward_min_size: Qty,
    pub liquidity: Usdc,
    pub volume_24h: Usdc,
    pub days_to_resolution: Decimal,
    pub neg_risk: bool,
    /// What the group's complete set can actually be traded at.
    ///
    /// Replaces the midpoint sum this scanner used to report. A midpoint sum of 0.829
    /// looks like a 17-cent discount; on the same book, buying the set costs 1.331.
    /// Only executable prices belong in a column anyone might act on.
    pub basket: Option<BasketQuote>,
}

/// Executable prices for a whole neg-risk group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasketQuote {
    pub legs: usize,
    /// Cost of buying one unit of every outcome, at the touch. `None` when some leg
    /// has no offer, which means the set cannot be bought at any price.
    pub ask_sum: Option<Decimal>,
    /// Proceeds from selling one unit of every outcome.
    pub bid_sum: Decimal,
    /// The midpoint sum, retained only as a diagnostic.
    pub mid_sum: Option<Decimal>,
    /// Half the summed bid-ask width: the error bar on `mid_sum`.
    pub uncertainty: Decimal,
    /// Sets buyable at the touch, bounded by the **thinnest** leg.
    ///
    /// A basket is only as deep as its shallowest outcome: a 19-leg group showing a
    /// 4-cent edge is worth four cents times this number, and if one leg offers five
    /// shares the whole opportunity is twenty cents.
    pub buyable_sets: Decimal,
    /// Sets sellable at the touch, likewise bounded by the thinnest leg.
    pub sellable_sets: Decimal,
    /// Taker fees for crossing every leg once, per set.
    ///
    /// Charged on all legs because lifting a basket crosses the spread N times. On a
    /// many-legged group this routinely exceeds the gross edge.
    pub fee_per_set: Decimal,
}

impl BasketQuote {
    /// Profit per set from buying the whole group, before fees. Negative means it
    /// costs more than the dollar it pays.
    pub fn buy_edge(&self) -> Option<Decimal> {
        Some(Decimal::ONE - self.ask_sum?)
    }

    /// Profit per set from selling the whole group, before fees.
    pub fn sell_edge(&self) -> Decimal {
        self.bid_sum - Decimal::ONE
    }

    /// Buying edge after paying to cross every leg.
    pub fn net_buy_edge(&self) -> Option<Decimal> {
        Some(self.buy_edge()? - self.fee_per_set)
    }

    /// Selling edge after paying to cross every leg.
    pub fn net_sell_edge(&self) -> Decimal {
        self.sell_edge() - self.fee_per_set
    }

    /// Total profit actually available: the net edge times the reachable size.
    ///
    /// The number that decides whether an arbitrage is worth executing. An edge with
    /// no depth behind it is a rounding error wearing a percentage sign.
    pub fn net_profit(&self) -> Decimal {
        let buy = self
            .net_buy_edge()
            .map(|edge| edge * self.buyable_sets)
            .unwrap_or(Decimal::ZERO);
        let sell = self.net_sell_edge() * self.sellable_sets;
        buy.max(sell).max(Decimal::ZERO)
    }

    /// Whether either direction is executable at a profit **after fees and with real
    /// size behind it**.
    pub fn has_edge(&self) -> bool {
        self.net_buy_edge()
            .is_some_and(|edge| edge > Decimal::ZERO && self.buyable_sets > Decimal::ZERO)
            || (self.net_sell_edge() > Decimal::ZERO && self.sellable_sets > Decimal::ZERO)
    }

    /// How far the midpoint sum misleads about the executable cost.
    ///
    /// The Spotify group reads 0.829 on midpoints and 1.331 on offers: a gap of 0.502,
    /// which is exactly the summed half-spreads.
    pub fn midpoint_illusion(&self) -> Option<Decimal> {
        Some(self.ask_sum? - self.mid_sum?)
    }
}

impl MarketObservation {
    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_bid? + self.best_ask?) / Decimal::TWO)
    }

    /// Spread measured in ticks, which is the only unit in which it is comparable
    /// across markets with different tick sizes.
    pub fn spread_ticks(&self) -> Option<Decimal> {
        let spread = self.best_ask? - self.best_bid?;
        (self.tick_size > Decimal::ZERO).then(|| spread / self.tick_size)
    }
}

/// Why a market was rejected. Ordered by how early the check runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// No two-sided market to quote against.
    NoBook,
    /// Too thin for the quotes to mean anything.
    Illiquid,
    /// The touch is so wide there is no fair value to quote around, whatever the
    /// headline liquidity figure says.
    SpreadTooWide,
    /// Resolution is too far out; capital would be locked for too long.
    TooFarOut,
    /// No reward programme, and the spread is too tight to capture anything either.
    NothingToEarn,
    /// Our quote is smaller than the minimum size the reward programme scores, so we
    /// would earn exactly nothing however attractive the rate looks.
    BelowRewardMinSize,
    /// The programme's minimum size cannot be funded on *both* legs out of the capital
    /// available.
    ///
    /// Distinct from [`Self::BelowRewardMinSize`], which is about the size we chose.
    /// This is about the size we could never choose, and the two want different
    /// answers: the first says quote bigger, the second says quote elsewhere.
    CannotAffordMinSize,
    /// The reward band is narrower than two ticks, so there is no price strictly
    /// inside it to quote at. Eligible in principle, unquotable in practice.
    BandTooNarrowForTick,
    /// The rate is fine but there is too little time left to collect a useful amount.
    ResolvesTooSoon,
    /// Our size would be a negligible fraction of the reward band.
    DrownedOut,
    /// Expected return does not clear the hurdle.
    BelowHurdle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Clears the hurdle with room to spare.
    Quote,
    /// Clears it, but only just.
    Marginal,
    Skip(SkipReason),
}

impl Verdict {
    pub fn is_tradeable(self) -> bool {
        matches!(self, Self::Quote | Self::Marginal)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Quote => "QUOTE",
            Self::Marginal => "marginal",
            Self::Skip(SkipReason::NoBook) => "no book",
            Self::Skip(SkipReason::Illiquid) => "illiquid",
            Self::Skip(SkipReason::SpreadTooWide) => "spread too wide",
            Self::Skip(SkipReason::TooFarOut) => "too far out",
            Self::Skip(SkipReason::NothingToEarn) => "nothing to earn",
            Self::Skip(SkipReason::BelowRewardMinSize) => "quote under reward min",
            Self::Skip(SkipReason::CannotAffordMinSize) => "cannot afford reward min",
            Self::Skip(SkipReason::BandTooNarrowForTick) => "band narrower than 2 ticks",
            Self::Skip(SkipReason::ResolvesTooSoon) => "resolves too soon",
            Self::Skip(SkipReason::DrownedOut) => "drowned out",
            Self::Skip(SkipReason::BelowHurdle) => "below hurdle",
        }
    }
}

/// The scanner's assessment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    pub observation: MarketObservation,
    pub verdict: Verdict,
    /// Capital the two-sided quote would tie up. A YES bid and a NO bid at the same
    /// size together cost very nearly the quote size in dollars, because the two prices
    /// sum to just under one.
    pub capital_required: Usdc,
    /// Our estimated share of the reward pool.
    pub reward_share: Decimal,
    pub expected_reward_per_day: Usdc,
    /// Expected reward over the market's whole remaining life.
    ///
    /// The number that decides whether an opportunity is worth the operational effort.
    /// A rate is only as good as the time left to collect it.
    pub expected_total_reward: Usdc,
    /// Days of earning actually available, floored so a same-day market is not treated
    /// as instantaneous.
    pub earning_days: Decimal,
    /// Return on the capital tied up, in basis points per day.
    pub daily_return_bps: Decimal,
    /// Whether there is room to quote inside the touch at all. Not converted into
    /// dollars, because doing so would require a fill rate this module cannot honestly
    /// estimate.
    pub has_spread_room: bool,
    /// Shares already resting at the best bid. A deep queue means passive fills arrive
    /// only when the market runs through us.
    pub queue_ahead: Decimal,
}

impl Score {
    /// Annualised, for comparison against anything else capital could be doing.
    pub fn annualised_return_pct(&self) -> Decimal {
        self.daily_return_bps * Decimal::from(365) / Decimal::from(100)
    }
}

impl MarketObservation {
    /// The reward programme as `pm-rewards` models it.
    ///
    /// The cents-to-price conversion happens inside `RewardParams::from_venue` and
    /// nowhere else, so this is the only correct way to build them from an observation.
    pub fn reward_params(&self) -> RewardParams {
        RewardParams::from_venue(
            self.reward_max_spread_cents,
            self.reward_min_size,
            self.reward_rate_per_day,
        )
    }

    /// How concentrated the competition is near the midpoint: the share of raw band
    /// depth the venue actually scores.
    ///
    /// Near 1 means the competition is sitting on the mid and is expensive to outscore;
    /// near 0 means it is parked at the band edge earning almost nothing, and a quote
    /// placed well inside would dominate a market that looks crowded on raw depth.
    /// `None` when there is no depth to describe.
    pub fn band_concentration(&self) -> Option<Decimal> {
        if self.band_depth <= Decimal::ZERO {
            return None;
        }
        Some(self.band_depth_weighted / self.band_depth)
    }
}

/// Scores one observation.
pub fn score(observation: MarketObservation, quote_size: Qty, hurdle: &Hurdle) -> Score {
    let capital_required = capital_for(quote_size);
    let mut reward_share = Decimal::ZERO;
    let mut expected_reward_per_day = Usdc::ZERO;
    let mut daily_return_bps = Decimal::ZERO;

    // A market resolving today still offers *some* earning window, but not a day's
    // worth. Half a day is the honest expectation for one with no days left, and it
    // stops a same-day rate being extrapolated into a figure nobody could collect.
    let earning_days = observation
        .days_to_resolution
        .max(Decimal::new(5, 1));
    let mut expected_total_reward = Usdc::ZERO;

    let spread_ticks = observation.spread_ticks();
    let has_spread_room = spread_ticks.is_some_and(|ticks| ticks > Decimal::ONE);
    let queue_ahead = observation.touch_depth;

    let verdict = 'verdict: {
        if observation.best_bid.is_none() || observation.best_ask.is_none() {
            break 'verdict Verdict::Skip(SkipReason::NoBook);
        }
        if observation.liquidity < hurdle.min_liquidity {
            break 'verdict Verdict::Skip(SkipReason::Illiquid);
        }
        // A wide touch disqualifies regardless of the headline liquidity figure. The
        // Spotify example carried enough nominal liquidity to pass the check above
        // while quoting 0.023 / 0.705 -- a 68-tick spread around a midpoint that
        // estimates nothing.
        match observation.spread_ticks() {
            Some(ticks) if ticks > hurdle.max_spread_ticks => {
                break 'verdict Verdict::Skip(SkipReason::SpreadTooWide);
            }
            None => break 'verdict Verdict::Skip(SkipReason::NoBook),
            _ => {}
        }
        if observation.days_to_resolution > hurdle.max_days_to_resolution {
            break 'verdict Verdict::Skip(SkipReason::TooFarOut);
        }

        let incentivised = observation.reward_rate_per_day > Decimal::ZERO;
        if !incentivised && !has_spread_room {
            // No subsidy and no spread to capture: there is simply no revenue here.
            break 'verdict Verdict::Skip(SkipReason::NothingToEarn);
        }

        if incentivised {
            let params = observation.reward_params();

            // Eligible in principle, unquotable in practice: a band narrower than two
            // ticks has no price strictly inside it.
            if !params.band_holds_a_quote(observation.tick_size) {
                break 'verdict Verdict::Skip(SkipReason::BandTooNarrowForTick);
            }

            // Can the programme's minimum be funded on both legs at all? This is the
            // NFL case: 1,000 shares against a 2.5c band is ~$1,000 of two-sided
            // capital in a single market. Checked before the chosen quote size,
            // because the two failures want different answers -- this one says quote
            // elsewhere, the next says quote bigger.
            if capital_for(observation.reward_min_size) > hurdle.capital_per_market {
                break 'verdict Verdict::Skip(SkipReason::CannotAffordMinSize);
            }

            // The programme scores only orders at or above its minimum size, and that
            // minimum is a cliff rather than a taper: a 600-share quote against a
            // 1,000-share minimum earns exactly nothing, however large the pool.
            if quote_size < observation.reward_min_size {
                break 'verdict Verdict::Skip(SkipReason::BelowRewardMinSize);
            }

            // Our share of the pool is our score over the total scoring inside the
            // eligibility band.
            //
            // The legs do **not** add. The programme scores a market as
            // `Q_min = max(min(Q_one, Q_two), max(Q_one/c, Q_two/c))`, which for a
            // balanced two-sided quote of `x` on both sides is `x`, not `2x`. An
            // earlier version read `quote_size * 2 // both legs score` and was
            // therefore twice as optimistic as the venue. `pm_rewards::market_score`
            // is the authority; this is the special case of it for a balanced quote,
            // unweighted because the scanner does not yet know where inside the band
            // the engine would sit. Phase 3 is where the weighting starts to matter.
            let ours = quote_size.get();
            // `band_depth` is the raw resting size across *both* sides
            // (`crawl.rs:437`), so if every competitor were balanced two-sided their
            // combined `Q_min` would be about half of it. It is deliberately not
            // halved: the denominator also ignores the venue's `w(s) <= 1` distance
            // weighting, which pulls the other way, and over-counting competition
            // makes this screen pessimistic rather than optimistic. A screen that
            // errs low costs an opportunity; one that errs high costs money.
            let competition = observation.band_depth.max(Decimal::ZERO);

            if competition > Decimal::ZERO
                && competition / ours.max(Decimal::ONE) > hurdle.max_band_depth_ratio
            {
                break 'verdict Verdict::Skip(SkipReason::DrownedOut);
            }

            reward_share = pm_rewards::share(ours, competition);
            expected_reward_per_day = Usdc::from_decimal(
                observation.reward_rate_per_day * reward_share,
                Rounding::ForUs,
            );
            expected_total_reward = Usdc::from_decimal(
                expected_reward_per_day.get() * earning_days,
                Rounding::ForUs,
            );
        }

        if capital_required.get() > Decimal::ZERO {
            daily_return_bps = expected_reward_per_day.get() / capital_required.get()
                * Decimal::from(10_000);
        }

        if expected_total_reward < hurdle.min_total_reward {
            break 'verdict Verdict::Skip(SkipReason::ResolvesTooSoon);
        }
        if daily_return_bps < hurdle.min_daily_return_bps {
            break 'verdict Verdict::Skip(SkipReason::BelowHurdle);
        }
        if daily_return_bps >= hurdle.min_daily_return_bps * Decimal::TWO {
            break 'verdict Verdict::Quote;
        }
        Verdict::Marginal
    };

    Score {
        observation,
        verdict,
        capital_required,
        reward_share,
        expected_reward_per_day,
        expected_total_reward,
        earning_days,
        daily_return_bps,
        has_spread_room,
        queue_ahead,
    }
}

/// Capital a two-sided complete-set quote ties up.
///
/// A YES bid and a NO bid at the same size cost `size * (yes_price + no_price)`, and
/// those two prices sum to just under one by construction. So the capital is very
/// nearly the share count, whatever the market's price level -- which is why a 5-cent
/// market is no cheaper to quote than a 50-cent one.
pub fn capital_for(quote_size: Qty) -> Usdc {
    Usdc::from_decimal(quote_size.get(), Rounding::AgainstUs)
}

impl Score {
    /// Spread in ticks, or zero when the book is one-sided.
    pub fn spread_ticks_or_zero(&self) -> Decimal {
        self.observation.spread_ticks().unwrap_or(Decimal::ZERO)
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    /// The live Michigan Democrat market, as observed.
    fn michigan() -> MarketObservation {
        MarketObservation {
            event_title: "Michigan Senate Election Winner".into(),
            question: "Will the Democrats win the Michigan Senate race in 2026?".into(),
            condition_id: "0xbfeb".into(),
            slug: "michigan".into(),
            best_bid: Some(dec!(0.81)),
            best_ask: Some(dec!(0.82)),
            tick_size: dec!(0.01),
            min_order_size: qty(dec!(5)),
            touch_depth: dec!(1833),
            // Roughly 1.5M shares resting inside the 6.5c band.
            band_depth: dec!(1500000),
            // About a third of it survives the venue's weighting -- the shape of a
            // band whose depth is spread across it rather than piled on the mid.
            band_depth_weighted: dec!(500000),
            reward_rate_per_day: dec!(600),
            reward_max_spread_cents: dec!(6.5),
            reward_min_size: qty(dec!(50)),
            liquidity: Usdc::exact(dec!(605480)),
            volume_24h: Usdc::exact(dec!(553385)),
            days_to_resolution: dec!(2),
            neg_risk: true,
            basket: None,
        }
    }

    #[test]
    fn a_quote_below_the_reward_minimum_earns_nothing_however_big_the_pool() {
        // The bug that dominated the first live scan: a quote under the programme's
        // minimum collects exactly zero, so the headline rate is irrelevant. A
        // 200-share minimum here, which $250 of per-market capital can reach -- the
        // unreachable case is a different refusal, tested below.
        let observation = MarketObservation {
            reward_rate_per_day: dec!(11657),
            reward_min_size: qty(dec!(200)),
            reward_max_spread_cents: dec!(2.5),
            band_depth: dec!(1000),
            liquidity: Usdc::exact(dec!(62921)),
            days_to_resolution: Decimal::ZERO,
            ..michigan()
        };

        let small = score(observation.clone(), qty(dec!(150)), &Hurdle::default());
        assert_eq!(small.verdict, Verdict::Skip(SkipReason::BelowRewardMinSize));
        assert_eq!(small.expected_reward_per_day, Usdc::ZERO);

        // At or above the minimum the market becomes scoreable again.
        let large = score(observation, qty(dec!(200)), &Hurdle::default());
        assert_ne!(large.verdict, Verdict::Skip(SkipReason::BelowRewardMinSize));
    }

    #[test]
    fn a_reward_minimum_bigger_than_the_per_market_budget_is_out_of_reach_not_undersized() {
        // The live NFL shape: $11,657/day, but 1,000 shares against a 2.5c band is
        // ~$1,000 of two-sided capital in one market -- the entire book, with no
        // diversification. "Quote bigger" is not available, so the refusal has to say
        // something different from BelowRewardMinSize or the operator will keep
        // raising a size that was never the problem.
        let observation = MarketObservation {
            reward_rate_per_day: dec!(11657),
            reward_min_size: qty(dec!(1000)),
            reward_max_spread_cents: dec!(2.5),
            band_depth: dec!(1000),
            liquidity: Usdc::exact(dec!(62921)),
            days_to_resolution: dec!(2),
            ..michigan()
        };

        // Even asking for the full minimum does not help: the budget is the binding
        // constraint, not the request.
        let score = score(observation, qty(dec!(1000)), &Hurdle::default());
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::CannotAffordMinSize));
        assert_eq!(score.expected_reward_per_day, Usdc::ZERO);
    }

    #[test]
    fn a_band_with_no_room_for_the_snap_is_refused_before_anything_is_computed() {
        // Both legs snap down onto the grid, moving each away from fair value by up to
        // a tick, so a band needs two ticks of room rather than one. A 1.5-cent band on
        // a 1-cent grid looks quotable and is not: its legs land outside and score
        // nothing.
        let observation = MarketObservation {
            reward_max_spread_cents: dec!(1.5),
            tick_size: dec!(0.01),
            band_depth: dec!(1000),
            days_to_resolution: dec!(5),
            ..michigan()
        };
        let narrow = score(observation.clone(), qty(dec!(100)), &Hurdle::default());
        assert_eq!(
            narrow.verdict,
            Verdict::Skip(SkipReason::BandTooNarrowForTick)
        );

        // Two cents is the boundary, and the scanner must agree with the solver about
        // it or it hides markets the engine could quote.
        let wider = MarketObservation {
            reward_max_spread_cents: dec!(2),
            ..observation
        };
        assert_ne!(
            score(wider, qty(dec!(100)), &Hurdle::default()).verdict,
            Verdict::Skip(SkipReason::BandTooNarrowForTick)
        );
    }

    #[test]
    fn band_concentration_distinguishes_depth_on_the_mid_from_depth_at_the_edge() {
        // Two markets with identical raw depth and very different prospects. Ranking
        // on raw depth alone cannot tell them apart, which is why both figures are
        // carried.
        let piled_on_the_mid = MarketObservation {
            band_depth: dec!(1000),
            band_depth_weighted: dec!(900),
            ..michigan()
        };
        let parked_at_the_edge = MarketObservation {
            band_depth: dec!(1000),
            band_depth_weighted: dec!(50),
            ..michigan()
        };
        assert_eq!(piled_on_the_mid.band_concentration(), Some(dec!(0.9)));
        assert_eq!(parked_at_the_edge.band_concentration(), Some(dec!(0.05)));

        // No depth is no answer, not a zero -- a zero would rank an empty band as the
        // most attractive market on the board.
        let empty = MarketObservation {
            band_depth: Decimal::ZERO,
            band_depth_weighted: Decimal::ZERO,
            ..michigan()
        };
        assert_eq!(empty.band_concentration(), None);
    }

    #[test]
    fn a_balanced_two_sided_quote_scores_one_leg_not_two() {
        // The venue scores `Q_min = max(min(Q_one, Q_two), max(Q_one/c, Q_two/c))`.
        // The legs are not summed, so posting 100 on each side scores 100, not 200.
        // An earlier numerator of `quote_size * 2` made every reward estimate in the
        // scan twice the truth.
        let observation = MarketObservation {
            reward_rate_per_day: dec!(1000),
            reward_min_size: qty(dec!(10)),
            // Chosen so the arithmetic is exact and checkable by hand: our 100 against
            // 900 of competition is a tenth of the pool, so $100/day.
            band_depth: dec!(900),
            days_to_resolution: dec!(10),
            ..michigan()
        };
        let hurdle = Hurdle {
            max_band_depth_ratio: Decimal::from(1_000_000),
            ..Hurdle::default()
        };
        let score = score(observation, qty(dec!(100)), &hurdle);

        assert_eq!(score.reward_share, dec!(0.1), "100 / (900 + 100)");
        assert_eq!(score.expected_reward_per_day, Usdc::exact(dec!(100)));
    }

    #[test]
    fn the_drowned_out_gate_screens_the_same_markets_as_before_the_q_min_fix() {
        // The ratio is band_depth / Q_min, and Q_min halved when the numerator was
        // corrected. Doubling the constant to 400 keeps the gate where it was; without
        // that, fixing one bug would have silently tightened an unrelated screen.
        let observation = MarketObservation {
            reward_rate_per_day: dec!(1000),
            reward_min_size: qty(dec!(10)),
            // 50-share quote: Q_min 50, so the gate bites just above 50 * 400.
            band_depth: dec!(19_000),
            days_to_resolution: dec!(10),
            ..michigan()
        };
        let under = score(observation.clone(), qty(dec!(50)), &Hurdle::default());
        assert_ne!(under.verdict, Verdict::Skip(SkipReason::DrownedOut));

        let over = score(
            MarketObservation {
                band_depth: dec!(21_000),
                ..observation
            },
            qty(dec!(50)),
            &Hurdle::default(),
        );
        assert_eq!(over.verdict, Verdict::Skip(SkipReason::DrownedOut));
    }

    #[test]
    fn a_market_resolving_today_cannot_collect_a_full_days_rate() {
        // The other half of the same bug: a daily rate extrapolated across a market
        // with hours left produced returns of 869% per day.
        let observation = MarketObservation {
            reward_rate_per_day: dec!(11657),
            reward_min_size: qty(dec!(100)),
            band_depth: dec!(1000),
            liquidity: Usdc::exact(dec!(62921)),
            days_to_resolution: Decimal::ZERO,
            ..michigan()
        };
        let score = score(observation, qty(dec!(600)), &Hurdle::default());

        assert_eq!(score.earning_days, dec!(0.5), "half a day, not zero and not one");
        assert_eq!(
            score.expected_total_reward.get(),
            score.expected_reward_per_day.get() / Decimal::TWO
        );
    }

    #[test]
    fn a_rich_rate_with_no_time_left_is_rejected_on_total_not_on_rate() {
        let observation = MarketObservation {
            reward_rate_per_day: dec!(20),
            reward_min_size: qty(dec!(50)),
            band_depth: dec!(500000),
            liquidity: Usdc::exact(dec!(62921)),
            days_to_resolution: Decimal::ZERO,
            ..michigan()
        };
        let hurdle = Hurdle {
            max_band_depth_ratio: Decimal::from(1_000_000),
            min_daily_return_bps: Decimal::ZERO,
            ..Hurdle::default()
        };
        let score = score(observation, qty(dec!(600)), &hurdle);

        assert_eq!(score.verdict, Verdict::Skip(SkipReason::ResolvesTooSoon));
    }

    #[test]
    fn michigan_is_rejected_for_a_small_book() {
        // The finding that motivated building a scanner at all. A $1,000 book is
        // drowned out by 1.5M shares of competing reward-farming size.
        let score = score(michigan(), qty(dec!(600)), &Hurdle::default());

        assert!(!score.verdict.is_tradeable());
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::DrownedOut));
    }

    #[test]
    fn the_reward_share_on_michigan_rounds_to_pennies() {
        // Scored without the drown-out guard, to show the number it would produce.
        let hurdle = Hurdle {
            max_band_depth_ratio: Decimal::from(1_000_000),
            ..Hurdle::default()
        };
        let score = score(michigan(), qty(dec!(600)), &hurdle);

        assert!(
            score.expected_reward_per_day.get() < dec!(1),
            "expected under a dollar a day, got {}",
            score.expected_reward_per_day
        );
        // Two days at under a dollar is under two dollars in total, so it is rejected
        // on the total before the rate is even considered. Both are honest rejections;
        // the total is the more useful one to report.
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::ResolvesTooSoon));
        assert!(score.expected_total_reward.get() < dec!(2));
    }

    #[test]
    fn a_thin_incentivised_market_clears_the_hurdle() {
        // The shape the scanner is looking for: a real reward rate against little
        // competing size.
        let observation = MarketObservation {
            band_depth: dec!(4000),
            touch_depth: dec!(200),
            reward_rate_per_day: dec!(100),
            liquidity: Usdc::exact(dec!(50000)),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());

        assert!(score.verdict.is_tradeable(), "{:?}", score.verdict);
        assert!(score.daily_return_bps > Decimal::from(10));
        assert!(score.expected_reward_per_day.get() > dec!(10));
    }

    #[test]
    fn capital_required_is_the_share_count_whatever_the_price_level() {
        // Both legs of a complete-set quote together cost just under a dollar a share,
        // so a 5-cent market is no cheaper to quote than a 50-cent one.
        assert_eq!(capital_for(qty(dec!(500))).get(), dec!(500));

        let cheap = MarketObservation {
            best_bid: Some(dec!(0.04)),
            best_ask: Some(dec!(0.06)),
            band_depth: dec!(4000),
            reward_rate_per_day: dec!(100),
            liquidity: Usdc::exact(dec!(50000)),
            ..michigan()
        };
        let expensive = MarketObservation {
            best_bid: Some(dec!(0.49)),
            best_ask: Some(dec!(0.51)),
            ..cheap.clone()
        };

        let a = score(cheap, qty(dec!(500)), &Hurdle::default());
        let b = score(expensive, qty(dec!(500)), &Hurdle::default());
        assert_eq!(a.capital_required, b.capital_required);
    }

    #[test]
    fn a_market_without_rewards_or_spread_has_no_revenue_at_all() {
        let observation = MarketObservation {
            reward_rate_per_day: Decimal::ZERO,
            best_bid: Some(dec!(0.50)),
            best_ask: Some(dec!(0.51)),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());

        assert_eq!(score.verdict, Verdict::Skip(SkipReason::NothingToEarn));
        assert!(!score.has_spread_room, "one tick leaves nowhere to quote");
    }

    #[test]
    fn a_wide_spread_is_noted_but_never_converted_into_a_dollar_figure() {
        // Spread capture needs a fill rate, which needs a queue model. Reporting it as
        // revenue would look more precise than it is.
        let observation = MarketObservation {
            reward_rate_per_day: Decimal::ZERO,
            best_bid: Some(dec!(0.40)),
            best_ask: Some(dec!(0.60)),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());

        assert!(score.has_spread_room);
        assert_eq!(score.spread_ticks_or_zero(), dec!(20));
        assert_eq!(
            score.expected_reward_per_day,
            Usdc::ZERO,
            "no reward programme, and spread is not counted as revenue"
        );
    }

    #[test]
    fn a_distant_resolution_is_rejected_however_good_the_rate() {
        let observation = MarketObservation {
            band_depth: dec!(1000),
            reward_rate_per_day: dec!(500),
            days_to_resolution: dec!(400),
            liquidity: Usdc::exact(dec!(50000)),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::TooFarOut));
    }

    #[test]
    fn an_illiquid_market_is_rejected_before_anything_is_computed() {
        let observation = MarketObservation {
            liquidity: Usdc::exact(dec!(100)),
            band_depth: dec!(10),
            reward_rate_per_day: dec!(500),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::Illiquid));
    }

    #[test]
    fn a_one_sided_book_cannot_be_quoted() {
        let observation = MarketObservation {
            best_ask: None,
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());
        assert_eq!(score.verdict, Verdict::Skip(SkipReason::NoBook));
    }

    #[test]
    fn spread_is_measured_in_ticks_so_markets_are_comparable() {
        let coarse = michigan();
        assert_eq!(coarse.spread_ticks(), Some(Decimal::ONE));

        let fine = MarketObservation {
            tick_size: dec!(0.001),
            ..michigan()
        };
        assert_eq!(
            fine.spread_ticks(),
            Some(Decimal::from(10)),
            "the same cent is ten ticks on a finer grid"
        );
    }

    #[test]
    fn the_annualised_figure_is_derived_from_the_daily_one() {
        let observation = MarketObservation {
            band_depth: dec!(4000),
            reward_rate_per_day: dec!(100),
            liquidity: Usdc::exact(dec!(50000)),
            ..michigan()
        };
        let score = score(observation, qty(dec!(500)), &Hurdle::default());
        assert_eq!(
            score.annualised_return_pct(),
            score.daily_return_bps * dec!(3.65)
        );
    }
}
