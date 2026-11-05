//! The programme's parameters for one market.
//!
//! Every constant is a **field, never a literal**. Two reasons, and the second is the
//! one that matters: the venue publishes `max_spread`, `min_size` and `daily_rate`
//! per market so they genuinely vary, and the rest are guesses that a live probe will
//! overwrite. A literal buried in a scoring function is a guess nobody can find later.

use pm_core::Qty;
use rust_decimal::Decimal;

/// The one-sided divisor `c` the venue is believed to apply.
///
/// **UNVERIFIED.** Carried as a named constant rather than inlined so that the Phase 2b
/// probe has exactly one thing to correct.
pub const DEFAULT_ONE_SIDED_DIVISOR: Decimal = Decimal::from_parts(3, 0, 0, false, 0);

/// Everything the reward programme says about one market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewardParams {
    /// `v`: the eligibility band, as a **price** distance from the scoring midpoint.
    ///
    /// Gamma publishes this in cents, so it is converted exactly once, at the crawl
    /// boundary. A band of 6.5 cents is `0.065` here. Mixing the two units is the
    /// obvious way to be wrong by a factor of a hundred, and `max_spread` reading
    /// `6.5` would silently make every order in the book eligible.
    pub max_spread: Decimal,
    /// Orders below this do not score at all. Not nominal: NFL game markets have asked
    /// for 1,000 shares.
    pub min_size: Qty,
    /// USDC per day in the pool, split across all scoring participants.
    pub daily_rate: Decimal,
    /// `c`, the divisor applied to a one-sided quote. **UNVERIFIED.**
    pub one_sided_divisor: Decimal,
    /// Lower bound of the midpoint range in which the venue is believed to treat
    /// one-sided quotes differently. **UNVERIFIED.**
    pub in_money_floor: Decimal,
    /// Upper bound of the same range. **UNVERIFIED.**
    pub in_money_ceiling: Decimal,
    /// Orders smaller than this are ignored when the venue computes the midpoint it
    /// scores distances from. **UNVERIFIED.**
    pub mid_size_cutoff: Qty,
    /// Whether a live probe has confirmed the unverified fields above.
    ///
    /// Never defaulted to `true`. A caller that needs certainty — sizing real money
    /// against a predicted payout, say — checks this rather than trusting the numbers.
    pub verified_against_venue: bool,
}

impl RewardParams {
    /// Parameters for a market the venue publishes a reward programme for.
    ///
    /// `max_spread_cents` is converted here and only here.
    pub fn from_venue(max_spread_cents: Decimal, min_size: Qty, daily_rate: Decimal) -> Self {
        Self {
            max_spread: max_spread_cents / Decimal::ONE_HUNDRED,
            min_size,
            daily_rate,
            one_sided_divisor: DEFAULT_ONE_SIDED_DIVISOR,
            in_money_floor: Decimal::new(10, 2),
            in_money_ceiling: Decimal::new(90, 2),
            mid_size_cutoff: Qty::ZERO,
            verified_against_venue: false,
        }
    }

    /// Whether this market pays anything at all.
    pub fn is_incentivised(&self) -> bool {
        self.daily_rate > Decimal::ZERO && self.max_spread > Decimal::ZERO
    }

    /// Whether the midpoint sits inside the range whose rules are least certain.
    ///
    /// Reported, never acted on. [`crate::market_score`] applies the one-sided penalty
    /// at every midpoint, because applying it everywhere can only under-credit us,
    /// while skipping it in a range we have guessed wrong would over-credit us. A
    /// caller that wants to avoid the uncertain regime entirely can decline to quote
    /// when this is false.
    pub fn midpoint_is_in_money(&self, mid: Decimal) -> bool {
        mid >= self.in_money_floor && mid <= self.in_money_ceiling
    }

    /// Whether the band is wide enough to hold a quote at all.
    ///
    /// The bound is **two** ticks, for a reason that is not obvious.
    ///
    /// A quote needs `h >= tick` to be representable at all. But both legs snap *down*
    /// onto the grid — a snap must never make a quote more aggressive than asked for —
    /// and that moves each leg *away* from fair value by up to one more tick. So a
    /// chosen `h` only keeps both legs eligible if `h + tick <= max_spread`, and with
    /// `h >= tick` that needs `max_spread >= 2 * tick`.
    ///
    /// This went back and forth. It was `>= 2*tick`, was loosened to `> tick` on the
    /// reasoning that a 1.5-cent band on a 1-cent grid admits a quote at one cent, and
    /// is now `>= 2*tick` again — because that quote's snapped legs land up to two
    /// cents out, outside the band, scoring nothing. The soak's own recordings showed
    /// rungs at `h/v = 1.03`, which is what settled it.
    pub fn band_holds_a_quote(&self, tick: Decimal) -> bool {
        tick > Decimal::ZERO && self.max_spread >= tick * Decimal::TWO
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    #[test]
    fn the_band_is_converted_from_cents_exactly_once() {
        // The factor-of-a-hundred bug. A 6.5-cent band is 0.065 in price units; left
        // as 6.5 it would make every order in the book eligible and every weight 1.
        let params = RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600));
        assert_eq!(params.max_spread, dec!(0.065));
    }

    #[test]
    fn freshly_read_params_are_never_marked_verified() {
        // The flag exists to be earned. Defaulting it to true would make the whole
        // mechanism decorative.
        let params = RewardParams::from_venue(dec!(2.5), qty(dec!(1000)), dec!(11657));
        assert!(!params.verified_against_venue);
    }

    #[test]
    fn a_market_with_no_pool_or_no_band_is_not_incentivised() {
        let base = RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600));
        assert!(base.is_incentivised());
        assert!(!RewardParams {
            daily_rate: Decimal::ZERO,
            ..base.clone()
        }
        .is_incentivised());
        // A pool with no band is unreachable, not merely unattractive.
        assert!(!RewardParams {
            max_spread: Decimal::ZERO,
            ..base
        }
        .is_incentivised());
    }

    #[test]
    fn a_band_must_leave_room_for_both_legs_after_snapping() {
        // Two ticks, not one. A 1.5-cent band on a 1-cent grid looks like it holds a
        // quote at one cent -- but both legs snap down and land up to two cents from
        // fair value, outside the band, scoring nothing.
        let narrow = RewardParams::from_venue(dec!(1.5), qty(dec!(50)), dec!(600));
        assert!(!narrow.band_holds_a_quote(dec!(0.01)));
        // The same band on a finer grid is fine: the snap can only move a leg by a tick.
        assert!(narrow.band_holds_a_quote(dec!(0.001)));

        // Exactly two ticks is the boundary, and it holds.
        let exact = RewardParams::from_venue(dec!(2), qty(dec!(50)), dec!(600));
        assert!(exact.band_holds_a_quote(dec!(0.01)));

        let wide = RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600));
        assert!(wide.band_holds_a_quote(dec!(0.01)));
    }

    #[test]
    fn the_in_money_range_is_reported_inclusively_at_both_bounds() {
        let params = RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600));
        assert!(params.midpoint_is_in_money(dec!(0.10)));
        assert!(params.midpoint_is_in_money(dec!(0.90)));
        assert!(params.midpoint_is_in_money(dec!(0.50)));
        assert!(!params.midpoint_is_in_money(dec!(0.09)));
        assert!(!params.midpoint_is_in_money(dec!(0.91)));
    }
}
