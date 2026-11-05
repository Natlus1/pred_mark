//! The scoring rule itself.
//!
//! # The rule, stated once
//!
//! For each side of the book, sum the resting size inside the band, each level weighted
//! by how close it sits to the scoring midpoint:
//!
//! ```text
//! w(s) = ((v - s) / v)^2        for s <= v, else 0
//! Q_one = sum over bids of w(s_i) * size_i
//! Q_two = sum over asks of w(s_i) * size_i
//! Q_min = max( min(Q_one, Q_two), max(Q_one, Q_two) / c )
//! ```
//!
//! The last line is the one everything hinges on. The legs are **not added**. A
//! balanced two-sided quote of `x` on each side scores `x`, not `2x`, and a quote that
//! is entirely on one side scores that side divided by `c`.
//!
//! Three consequences worth stating because they shape the strategy rather than merely
//! the arithmetic.
//!
//! Growing the heavier side buys nothing while the lighter one is the `min`, which is
//! why inventory skew has to be expressed as *reducing* the heavy side rather than
//! growing the light one.
//!
//! But only up to a point: `max(one, two) / c` overtakes `min(one, two)` once the heavy
//! side exceeds `c` times the light one. Past that ratio the quote is scored as though
//! the light leg were not there, so **`c` is the ceiling on how far size skew may go**
//! before it stops being a skew and becomes a one-sided quote. With `c = 3` — itself
//! unverified — that is a 3:1 bound.
//!
//! And because `w` is quadratic, moving a quote from the band edge to half the band
//! quadruples its score: on a 6.5-cent band `w(6.5c) = 0` but `w(3.25c) = 0.25`.

use pm_core::Qty;
use rust_decimal::Decimal;

use crate::params::RewardParams;

/// One price level of resting size, venue-neutral.
///
/// Deliberately not `pm-md`'s book type or `pm-scan`'s wire type: this crate stays free
/// of both so it can be a dependency of either without dragging a socket behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestingLevel {
    pub price: Decimal,
    pub size: Decimal,
}

impl RestingLevel {
    pub fn new(price: Decimal, size: Decimal) -> Self {
        Self { price, size }
    }
}

/// The quadratic distance weight, `((v - s) / v)^2`.
///
/// Zero at and beyond the band edge — an order exactly `v` from the mid is eligible but
/// scores nothing, which is why "inside the band" and "earning" are different questions.
/// Negative distances are treated as their magnitude; a caller that has not taken an
/// absolute value should still not be rewarded for it.
pub fn level_weight(distance: Decimal, max_spread: Decimal) -> Decimal {
    if max_spread <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let distance = distance.abs();
    if distance >= max_spread {
        return Decimal::ZERO;
    }
    let linear = (max_spread - distance) / max_spread;
    linear * linear
}

/// One side's weighted score, dropping levels the programme does not count.
///
/// Levels below [`RewardParams::min_size`] are dropped entirely rather than weighted to
/// something small: the minimum is a cliff, not a taper.
///
/// # The aggregation caveat
///
/// A book level is the sum of every participant's orders at that price, so applying an
/// order-level minimum to it is only exact when the level *is* one order. For our own
/// quote it is. For competition it is not, and this over-counts: ten 5-share orders
/// under a 50-share minimum look like one eligible 50-share order. Over-counting
/// competition under-states our share, which is the safe direction, and
/// [`band_depth_weighted`] carries the same caveat by construction.
pub fn side_score(levels: &[RestingLevel], mid: Decimal, params: &RewardParams) -> Decimal {
    levels
        .iter()
        .filter(|level| level.size >= params.min_size.get())
        .map(|level| level_weight(level.price - mid, params.max_spread) * level.size)
        .sum()
}

/// `Q_min`: what the venue scores a participant's resting orders in one market.
///
/// # Why the one-sided penalty is applied at every midpoint
///
/// The venue is believed to treat one-sided quotes differently when the midpoint sits
/// outside [`RewardParams::in_money_floor`]..=[`RewardParams::in_money_ceiling`], but
/// that belief is **unverified**. Applying the penalty everywhere can only under-credit
/// us; skipping it inside a range we have guessed wrong would over-credit us, and an
/// over-credit is the one that spends real money on a quote that earns nothing. So the
/// bounds are recorded and reported ([`RewardParams::midpoint_is_in_money`]) and the
/// formula stays single-branched until Phase 2b settles it.
pub fn market_score(
    bids: &[RestingLevel],
    asks: &[RestingLevel],
    mid: Decimal,
    params: &RewardParams,
) -> Decimal {
    let one = side_score(bids, mid, params);
    let two = side_score(asks, mid, params);

    let balanced = one.min(two);
    let one_sided = if params.one_sided_divisor > Decimal::ZERO {
        one.max(two) / params.one_sided_divisor
    } else {
        Decimal::ZERO
    };
    balanced.max(one_sided)
}

/// The weighted resting size inside the band, across both sides.
///
/// This is the **competition** estimate, and it is a different quantity from
/// [`market_score`] on purpose. The denominator of a share is the sum of every
/// participant's `Q_min`, which is unobservable: the venue publishes aggregate levels,
/// not who owns what. Summing both sides' weighted depth over-states that sum — if
/// every competitor were balanced two-sided, theirs would be about half of this — and
/// over-stating competition under-states our share.
///
/// Reported *alongside* the unweighted depth rather than replacing it. Their ratio says
/// how concentrated the competition is near the midpoint, which is exactly what decides
/// whether quoting tight is worth it: a market whose depth is all parked at the band
/// edge is much cheaper to compete in than one whose depth sits on the mid.
pub fn band_depth_weighted(
    bids: &[RestingLevel],
    asks: &[RestingLevel],
    mid: Decimal,
    params: &RewardParams,
) -> Decimal {
    side_score(bids, mid, params) + side_score(asks, mid, params)
}

/// Our fraction of the pool: `ours / (ours + competition)`.
///
/// `competition` must **exclude** our own orders. If it is read from a public book that
/// already contains them, subtract first — double-counting ourselves understates the
/// share, and silently so.
pub fn share(ours: Decimal, competition: Decimal) -> Decimal {
    if ours <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let total = ours + competition.max(Decimal::ZERO);
    if total <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    ours / total
}

/// The midpoint the venue measures distances from.
///
/// **Deliberately not the strategy's fair value.** They answer different questions: fair
/// value is where we think the contract is worth, this is where the programme says the
/// band is centred. A one-tick disagreement between them is the difference between
/// scoring and not scoring, so conflating them would make the engine quote around a
/// number the venue has never heard of.
///
/// Orders below `cutoff` are ignored, which is the point: a one-share order parked a
/// cent inside the touch would otherwise drag the whole band with it for free.
///
/// `None` when either side has no level at or above the cutoff — a midpoint invented
/// from one side is not a midpoint.
pub fn scoring_mid(bids: &[RestingLevel], asks: &[RestingLevel], cutoff: Qty) -> Option<Decimal> {
    let eligible = |levels: &[RestingLevel]| -> Vec<Decimal> {
        levels
            .iter()
            .filter(|level| level.size >= cutoff.get())
            .map(|level| level.price)
            .collect()
    };
    let best_bid = eligible(bids).into_iter().max_by(Decimal::cmp)?;
    let best_ask = eligible(asks).into_iter().min_by(Decimal::cmp)?;
    if best_ask <= best_bid {
        // A crossed or locked book has no meaningful midpoint, and averaging one
        // produces a number that sits inside nobody's spread.
        return None;
    }
    Some((best_bid + best_ask) / Decimal::TWO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    /// A 6.5-cent band with a 50-share minimum: the live Michigan market's programme.
    fn michigan() -> RewardParams {
        RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600))
    }

    /// A 10-cent band and no minimum, so the arithmetic is hand-checkable.
    fn clean() -> RewardParams {
        RewardParams {
            min_size: Qty::ZERO,
            ..RewardParams::from_venue(dec!(10), qty(dec!(0)), dec!(1000))
        }
    }

    #[test]
    fn the_weight_is_one_at_the_midpoint_and_zero_at_the_band_edge() {
        let v = dec!(0.065);
        assert_eq!(level_weight(Decimal::ZERO, v), Decimal::ONE);
        assert_eq!(level_weight(v, v), Decimal::ZERO);
        // Beyond the edge is zero, not negative, and not a squared positive.
        assert_eq!(level_weight(dec!(0.10), v), Decimal::ZERO);
    }

    #[test]
    fn halving_the_distance_quadruples_the_weight() {
        // The quadratic is the whole reason a reward-aware quote sits well inside the
        // band rather than at its edge.
        let v = dec!(0.10);
        assert_eq!(level_weight(dec!(0.05), v), dec!(0.25));
        assert_eq!(level_weight(dec!(0.025), v), dec!(0.5625));
    }

    #[test]
    fn the_weight_is_symmetric_so_a_bid_and_an_ask_equally_far_score_alike() {
        let v = dec!(0.10);
        assert_eq!(level_weight(dec!(-0.03), v), level_weight(dec!(0.03), v));
    }

    #[test]
    fn a_balanced_two_sided_quote_scores_one_leg_not_two() {
        // The rule the whole crate exists to hold in one place. 100 on each side, both
        // half a band from the mid, so w = 0.25 and each side scores 25. Q_min is 25.
        let params = clean();
        let bids = [RestingLevel::new(dec!(0.45), dec!(100))];
        let asks = [RestingLevel::new(dec!(0.55), dec!(100))];
        let scored = market_score(&bids, &asks, dec!(0.50), &params);

        assert_eq!(side_score(&bids, dec!(0.50), &params), dec!(25));
        assert_eq!(scored, dec!(25), "the legs are min-ed, never summed");
    }

    #[test]
    fn growing_the_heavy_side_buys_nothing_while_the_light_side_is_the_min() {
        // Why inventory skew shrinks the heavy side rather than growing the light one.
        // Doubling the bid moves `one` from 25 to 50 and `min` stays pinned at the
        // ask's 25, so the extra 100 shares of capital earn exactly zero.
        let params = clean();
        let asks = [RestingLevel::new(dec!(0.55), dec!(100))];
        let balanced = market_score(
            &[RestingLevel::new(dec!(0.45), dec!(100))],
            &asks,
            dec!(0.50),
            &params,
        );
        let heavier = market_score(
            &[RestingLevel::new(dec!(0.45), dec!(200))],
            &asks,
            dec!(0.50),
            &params,
        );
        assert_eq!(balanced, dec!(25));
        assert_eq!(heavier, dec!(25), "the light side is still the min");
    }

    #[test]
    fn past_an_imbalance_of_c_the_one_sided_branch_takes_over() {
        // The crossover, and it is not a curiosity -- it bounds how far Phase 3 may
        // skew by size. `min(one, two)` beats `max(one, two) / c` only while the heavy
        // side is under `c` times the light one. At 4:1 with c = 3 the penalised
        // branch wins, which means the quote is being scored as though the light leg
        // were not there at all.
        let params = clean();
        let asks = [RestingLevel::new(dec!(0.55), dec!(100))];
        let at_the_limit = market_score(
            &[RestingLevel::new(dec!(0.45), dec!(300))],
            &asks,
            dec!(0.50),
            &params,
        );
        let beyond = market_score(
            &[RestingLevel::new(dec!(0.45), dec!(400))],
            &asks,
            dec!(0.50),
            &params,
        );

        // one = 75, two = 25: min is 25, max/c is 25. The branches meet exactly at c.
        assert_eq!(at_the_limit, dec!(25));
        // one = 100, two = 25: min is 25, max/c is 33.33 and wins.
        assert_eq!(beyond, dec!(100) / dec!(3));
        assert!(beyond > at_the_limit);
    }

    #[test]
    fn a_one_sided_quote_is_divided_by_c_rather_than_scoring_zero() {
        // 400 at w = 0.25 is 100 on one side and nothing on the other. min() would be
        // zero; the max(.., one/c) term rescues a third of it.
        let params = clean();
        let bids = [RestingLevel::new(dec!(0.45), dec!(400))];
        let scored = market_score(&bids, &[], dec!(0.50), &params);

        assert_eq!(scored, dec!(100) / dec!(3));
        assert!(scored > Decimal::ZERO, "one-sided is penalised, not excluded");
    }

    #[test]
    fn an_order_below_the_programmes_minimum_scores_nothing_at_all() {
        // A cliff, not a taper. 49 shares against a 50-share minimum earns zero however
        // well placed it is -- which is why a shrunken quote is worse than no quote.
        let params = michigan();
        let mid = dec!(0.50);
        let under = [RestingLevel::new(dec!(0.49), dec!(49))];
        let over = [RestingLevel::new(dec!(0.49), dec!(50))];

        assert_eq!(side_score(&under, mid, &params), Decimal::ZERO);
        assert!(side_score(&over, mid, &params) > Decimal::ZERO);
    }

    #[test]
    fn an_order_at_the_band_edge_is_eligible_but_earns_nothing() {
        // "Inside the band" and "earning" are different questions, and conflating them
        // is how a quote parked at the edge looks like income.
        let params = michigan();
        let edge = [RestingLevel::new(dec!(0.565), dec!(100))];
        assert_eq!(side_score(&edge, dec!(0.50), &params), Decimal::ZERO);
    }

    #[test]
    fn weighted_band_depth_is_never_above_the_raw_depth() {
        // The weighting can only discount, so the weighted figure is a floor under the
        // raw one. Their ratio is the concentration signal.
        let params = clean();
        let bids = [
            RestingLevel::new(dec!(0.49), dec!(100)),
            RestingLevel::new(dec!(0.44), dec!(900)),
        ];
        let asks = [RestingLevel::new(dec!(0.51), dec!(200))];
        let raw: Decimal = bids.iter().chain(asks.iter()).map(|l| l.size).sum();
        let weighted = band_depth_weighted(&bids, &asks, dec!(0.50), &params);

        assert!(weighted < raw, "{weighted} should discount {raw}");
        assert!(weighted > Decimal::ZERO);
    }

    #[test]
    fn a_share_of_a_pool_we_are_not_in_is_zero_rather_than_a_division_by_zero() {
        assert_eq!(share(Decimal::ZERO, dec!(1000)), Decimal::ZERO);
        assert_eq!(share(Decimal::ZERO, Decimal::ZERO), Decimal::ZERO);
        // Alone in an empty band is the whole pool, not an error.
        assert_eq!(share(dec!(50), Decimal::ZERO), Decimal::ONE);
        assert_eq!(share(dec!(100), dec!(900)), dec!(0.1));
    }

    #[test]
    fn the_scoring_midpoint_ignores_orders_under_the_size_cutoff() {
        // The dust-order problem: one share parked a cent inside the touch would
        // otherwise drag the band with it for free.
        let bids = [
            RestingLevel::new(dec!(0.49), dec!(1)),
            RestingLevel::new(dec!(0.40), dec!(500)),
        ];
        let asks = [RestingLevel::new(dec!(0.60), dec!(500))];

        assert_eq!(
            scoring_mid(&bids, &asks, Qty::ZERO),
            Some(dec!(0.545)),
            "with no cutoff the dust order sets the bid"
        );
        assert_eq!(
            scoring_mid(&bids, &asks, qty(dec!(100))),
            Some(dec!(0.50)),
            "with a cutoff the real bid does"
        );
    }

    #[test]
    fn a_one_sided_or_crossed_book_has_no_scoring_midpoint() {
        let bids = [RestingLevel::new(dec!(0.40), dec!(500))];
        let asks = [RestingLevel::new(dec!(0.60), dec!(500))];
        assert_eq!(scoring_mid(&bids, &[], Qty::ZERO), None);
        assert_eq!(scoring_mid(&[], &asks, Qty::ZERO), None);
        // Crossed: averaging it invents a price inside nobody's spread.
        let crossed_ask = [RestingLevel::new(dec!(0.30), dec!(500))];
        assert_eq!(scoring_mid(&bids, &crossed_ask, Qty::ZERO), None);
    }

    #[test]
    fn the_michigan_market_scores_the_way_it_was_hand_computed() {
        // The live market the scanner was built around: 6.5c band, 50-share minimum.
        // A 600-share quote one cent from the mid on both sides weighs
        // ((6.5 - 1) / 6.5)^2 = (5.5/6.5)^2, so each side scores 600 * that and Q_min
        // takes one of them.
        let params = michigan();
        let expected = dec!(600) * (dec!(5.5) / dec!(6.5)) * (dec!(5.5) / dec!(6.5));
        let scored = market_score(
            &[RestingLevel::new(dec!(0.80), dec!(600))],
            &[RestingLevel::new(dec!(0.82), dec!(600))],
            dec!(0.81),
            &params,
        );
        assert_eq!(scored, expected);

        // And against 1.5M shares of unweighted competition, the share is the pittance
        // the scanner reported: well under a percent.
        assert!(share(scored, dec!(1_500_000)) < dec!(0.01));
    }
}
