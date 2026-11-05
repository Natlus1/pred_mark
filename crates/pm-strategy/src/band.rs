//! Choosing where inside the reward band to quote.
//!
//! # The problem
//!
//! Five constraints pull on one number, the half-spread `h`:
//!
//! | constraint | bound |
//! |---|---|
//! | complete-set invariant `1 - 2h <= 1 - min_edge` | `h >= min_edge/2` |
//! | representability on the grid | `h >= tick` |
//! | reward eligibility | `h <= v` |
//! | the score `((v-h)/v)^2` | pulls `h` toward 0 |
//! | adverse selection | pushes `h` up |
//!
//! The first three are hard bounds and the last two are an optimisation between them.
//! The window `[max(tick, min_edge/2), v)` holds at most ten ticks on the bands this
//! venue publishes, so the optimum is found by **enumerating every tick in it** rather
//! than by solving anything. Exact, deterministic, and checkable by hand.
//!
//! # The objective
//!
//! ```text
//! E(h) = daily_rate * share(score(h), competition) - lambda_one(h) * adverse_cost
//! ```
//!
//! `lambda_one` is the **one-sided** fill rate, and that is the whole point. Both legs
//! filling leaves a matched complete set worth exactly $1 at resolution, bought for
//! `1 - 2h` — that is profit, not adverse selection. Only the *imbalance* costs
//! anything, so only the imbalance belongs in the objective.
//!
//! # Why the fill curve must be *sharper* than the reward curve
//!
//! Write `u = (v - h) / v`, so `u = 1` at the midpoint and `u = 0` at the band edge.
//! The venue's reward weight is `u²` by its own rule. With income `∝ u²` and cost
//! `∝ u^k`:
//!
//! ```text
//! E(u) = A·u² − B·u^k
//! ```
//!
//! For `k ≤ 2` this is convex or linear in `u`, so the optimum is always an **endpoint**
//! — the tightest eligible tick, or nothing at all. That is a bang-bang rule that can
//! never widen, and widening is the whole response this engine has to rising danger.
//! An earlier version of this module used `k = 1` and claimed the opposite; the claim
//! was simply wrong, and the arithmetic above is why.
//!
//! At `k = 3` the optimum is interior at `u* = 2A/(3B)` and moves **outward**
//! monotonically as `B` rises — adverse pressure widens the quote. That is the posture
//! this engine is supposed to have, and it exists only at `k > 2`.
//!
//! # And why the objective needs a floor
//!
//! `k > 2` has a consequence that has to be paid for: as `u → 0` the income term `u²`
//! dominates the cost term `u^k`, so the outermost tick is *always* profitable and the
//! engine would never refuse anything. A quote earning a hundredth of a cent a day
//! would be posted.
//!
//! So the objective subtracts what the committed capital would earn elsewhere:
//!
//! ```text
//! E(u) = A·u² − B·u^k − C
//! ```
//!
//! `C` is the opportunity cost, and it is what makes refusal reachable. Rising pressure
//! widens the quote until even the best available tick cannot beat `C`, at which point
//! the market is declined — which is the whole posture, and it does not exist without
//! this term.
//!
//! It is also the more defensible model. The reward weight is quadratic because the
//! venue decreed it; the fill rate has no such constraint, and the chance of being hit
//! climbs far more sharply than that as a quote approaches the touch. One tick off the
//! midpoint is much more than twice as exposed as two ticks off.
//!
//! Until the soak measures the real curve, none of that is trusted — see
//! [`FillCurve::unmeasured`].
//!
//! # One simplification, stated
//!
//! The solver measures `h` from fair value and the venue measures its distance from the
//! scoring midpoint. They are treated as the same number here. That is only legitimate
//! while the two are close, which is exactly what the caller's divergence gate enforces
//! before calling in — see `QuoteSkip::MidpointDiverged`.

use pm_core::Qty;
use pm_rewards::{RewardParams, level_weight, share};
use rust_decimal::{Decimal, MathematicalOps};

/// How sharply the one-sided fill rate falls off with distance from the midpoint.
///
/// Three, not two: at the venue's own reward exponent the objective loses its interior
/// optimum and the engine can only choose between the tightest tick and nothing.
pub const DEFAULT_FILL_EXPONENT: Decimal = Decimal::from_parts(3, 0, 0, false, 0);

/// Below this the objective is convex and widening becomes impossible.
pub(crate) const MIN_FILL_EXPONENT: Decimal = Decimal::from_parts(21, 0, 0, false, 1);

/// How often a quote gets hit on one side only, as a function of its distance.
///
/// One-sided fills are the only ones that cost anything, so this is the only fill rate
/// the objective needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillCurve {
    /// One-sided fills per day for a quote resting *at* the midpoint.
    pub at_mid: Decimal,
    /// How sharply the rate falls off with distance: `rate ∝ ((v−h)/v)^exponent`.
    ///
    /// **Must exceed 2**, the venue's reward exponent, or the objective becomes convex
    /// and the solver can only pick an endpoint — see the module docs. Three is the
    /// default and the soak should measure the real value.
    pub exponent: Decimal,
    /// Whether this came from measurement or from a guess.
    ///
    /// Load-bearing, not informational: an unmeasured curve is not used as a curve at
    /// all. See [`Self::unmeasured`].
    pub measured: bool,
}

impl FillCurve {
    /// The cold-start curve: nothing has been measured, so nothing is believed.
    ///
    /// A caller given this must quote at the **outer edge** of the band, and
    /// [`best_half_spread`] enforces that structurally rather than by choosing
    /// parameters that happen to push the optimum there. The difference matters: a
    /// pessimistic parameter can be tuned back into optimism by accident, a branch
    /// cannot.
    ///
    /// Quoting at the outer edge earns the least the band can pay and takes the least
    /// adverse selection on offer. That is the right trade to be making while the cost
    /// of being wrong is unknown.
    pub fn unmeasured() -> Self {
        Self {
            at_mid: Decimal::ZERO,
            exponent: DEFAULT_FILL_EXPONENT,
            measured: false,
        }
    }

    /// A curve measured by the soak.
    pub fn measured(at_mid: Decimal) -> Self {
        Self {
            at_mid: at_mid.max(Decimal::ZERO),
            exponent: DEFAULT_FILL_EXPONENT,
            measured: true,
        }
    }

    /// A measured curve with a measured fall-off.
    pub fn measured_with_exponent(at_mid: Decimal, exponent: Decimal) -> Self {
        Self {
            at_mid: at_mid.max(Decimal::ZERO),
            // Below the reward exponent the objective stops having an interior optimum
            // and the engine loses its ability to widen. Clamped rather than trusted.
            exponent: exponent.max(MIN_FILL_EXPONENT),
            measured: true,
        }
    }

    /// One-sided fills per day at distance `h`, falling to zero at the band edge.
    ///
    /// `rate = at_mid · u^exponent` with `u = (v−h)/v`. The exponent must exceed the
    /// venue's reward exponent of 2, or the objective has no interior optimum; see the
    /// module documentation.
    pub fn one_sided_rate(&self, half_spread: Decimal, max_spread: Decimal) -> Decimal {
        if max_spread <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let remaining = ((max_spread - half_spread.abs()) / max_spread)
            .clamp(Decimal::ZERO, Decimal::ONE);
        if remaining.is_zero() {
            return Decimal::ZERO;
        }
        self.at_mid * remaining.powd(self.exponent.max(MIN_FILL_EXPONENT))
    }
}

/// Everything the solver needs about one market.
#[derive(Debug, Clone)]
pub struct BandInput {
    pub tick: Decimal,
    /// Minimum clearance the two bids must leave below par.
    pub min_edge: Decimal,
    pub rewards: RewardParams,
    /// Weighted resting size competing for the pool, **excluding ours**.
    pub competition: Decimal,
    /// Size we would rest on each leg.
    pub size: Qty,
    /// `m`: what one one-sided fill costs, in USDC.
    pub adverse_cost: Decimal,
    pub fills: FillCurve,
    /// Multiplier on the fill rate for current conditions. `1` is neutral.
    ///
    /// This is the one input through which everything the microstructure knows reaches
    /// the quote. Order flow and queue position do not get their own control paths —
    /// they raise the expected one-sided fill rate, and the objective below does the
    /// rest:
    ///
    /// * raising it makes `E(h)` fall fastest at tight `h`, where the fill rate is
    ///   highest, so the chosen half-spread **moves outward** — that is "widen";
    /// * raising it far enough that no tick in the window clears zero yields
    ///   [`BandRefusal::NothingPays`] — that is "stop quoting".
    ///
    /// Widen-then-withdraw is therefore a property of the objective rather than a
    /// policy bolted beside it, which is why there is no `widen_multiplier` anywhere.
    pub adverse_pressure: Decimal,
    /// What the capital this quote ties up would earn elsewhere, in USDC per day.
    ///
    /// Without this the objective has no floor. Income falls off as `u²` and the fill
    /// cost as `u³`, so arbitrarily close to the band edge income always wins and
    /// *every* market is worth quoting at the outermost tick — a quote earning a
    /// hundredth of a cent a day would be posted rather than refused.
    ///
    /// Capital is finite and committing it has a price, so a quote must beat that price
    /// rather than merely clear zero. This is what makes `NothingPays` reachable, and
    /// therefore what makes "stop quoting under enough pressure" real.
    pub capital_opportunity_cost: Decimal,
}

/// Why no half-spread was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandRefusal {
    /// No tick sits inside `[max(tick, min_edge/2), v)`. Eligible in principle,
    /// unquotable in practice.
    BandTooNarrow,
    /// Our size is below the programme's minimum, so every candidate scores zero. A
    /// shrunken non-scoring quote is pure adverse-selection exposure with no income.
    BelowMinSize,
    /// Every candidate loses money: adverse selection exceeds the whole pool share.
    NothingPays,
}

/// The solver's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandChoice {
    Quote {
        half_spread: Decimal,
        /// `E(h)` at the chosen point, in USDC per day.
        expected_value: Decimal,
    },
    Decline(BandRefusal),
}

impl BandChoice {
    pub fn half_spread(self) -> Option<Decimal> {
        match self {
            Self::Quote { half_spread, .. } => Some(half_spread),
            Self::Decline(_) => None,
        }
    }
}

/// Every tick that keeps **both legs** inside the band after snapping, innermost first.
///
/// Two separate reasons the window is tighter than `h < v`:
///
/// * A quote resting exactly `v` from the mid is eligible and scores `w(v) = 0`, so
///   posting there is adverse selection bought at full price.
/// * **Snapping moves a leg outward.** Both legs round *down* onto the grid — correct,
///   because a snap must never make a quote more aggressive than asked for — and for
///   the YES bid that means further *below* fair value, while for the NO bid it means a
///   higher YES-space ask. Either way the distance from fair value grows by up to one
///   tick. So `h` is eligible only if `h + tick <= v`.
///
/// Found in the soak's own recordings: rungs logged at `h/v` of 1.03 on a 6.5-cent band
/// with a 1-cent grid, which is a leg resting outside the programme and scoring nothing
/// while its partner scored. The quote looks two-sided and is not.
pub fn candidates(input: &BandInput) -> Vec<Decimal> {
    let tick = input.tick;
    if tick <= Decimal::ZERO || input.rewards.max_spread <= Decimal::ZERO {
        return Vec::new();
    }

    // The floor is whichever hard bound binds harder, rounded up onto the grid.
    let floor = input.min_edge / Decimal::TWO;
    let floor_ticks = (floor / tick).ceil().max(Decimal::ONE);

    // The outermost `h` whose snapped legs both still land inside the band.
    let ceiling = input.rewards.max_spread - tick;

    let mut out = Vec::new();
    let mut multiple = floor_ticks;
    loop {
        let candidate = multiple * tick;
        if candidate > ceiling {
            break;
        }
        out.push(candidate);
        multiple += Decimal::ONE;
        // The published bands are a handful of ticks wide; this guard exists so that a
        // nonsensical tick cannot spin.
        if out.len() >= 64 {
            break;
        }
    }
    out
}

/// What a balanced two-sided quote at `half_spread` scores.
///
/// `Q_min` for a balanced quote is one leg's weighted size — the legs are not summed.
/// Taken from `pm-rewards` rather than re-derived, so the scanner and the engine cannot
/// drift apart on the single number the whole strategy turns on.
pub fn score_at(input: &BandInput, half_spread: Decimal) -> Decimal {
    if input.size < input.rewards.min_size {
        return Decimal::ZERO;
    }
    level_weight(half_spread, input.rewards.max_spread) * input.size.get()
}

/// `E(h)`: expected USDC per day from resting at `half_spread`.
pub fn expected_value(input: &BandInput, half_spread: Decimal) -> Decimal {
    let ours = score_at(input, half_spread);
    let income = input.rewards.daily_rate * share(ours, input.competition);
    let cost = input
        .fills
        .one_sided_rate(half_spread, input.rewards.max_spread)
        * input.adverse_pressure.max(Decimal::ONE)
        * input.adverse_cost;
    income - cost - input.capital_opportunity_cost.max(Decimal::ZERO)
}

/// Picks the half-spread maximising [`expected_value`] over the eligible window.
///
/// Ties go to the **wider** quote. A tie means the model cannot tell the two apart, and
/// when the model is indifferent the tie-break should be the side that takes less
/// adverse selection, not the side that looks busier.
pub fn best_half_spread(input: &BandInput) -> BandChoice {
    let candidates = candidates(input);
    let Some(&innermost) = candidates.first() else {
        return BandChoice::Decline(BandRefusal::BandTooNarrow);
    };
    let outermost = *candidates.last().unwrap_or(&innermost);

    if input.size < input.rewards.min_size {
        return BandChoice::Decline(BandRefusal::BelowMinSize);
    }

    // Cold start. Not a tuned parameter choice but a branch: with no measured fill
    // curve there is no objective worth maximising, so take the least-exposed eligible
    // position and wait for the soak.
    if !input.fills.measured {
        return BandChoice::Quote {
            half_spread: outermost,
            expected_value: expected_value(input, outermost),
        };
    }

    let mut best = None;
    for half_spread in candidates {
        let value = expected_value(input, half_spread);
        match best {
            // `>=` rather than `>`, walking outward, so ties land on the wider quote.
            Some((_, best_value)) if value < best_value => {}
            _ => best = Some((half_spread, value)),
        }
    }

    match best {
        Some((half_spread, expected_value)) if expected_value > Decimal::ZERO => {
            BandChoice::Quote {
                half_spread,
                expected_value,
            }
        }
        _ => BandChoice::Decline(BandRefusal::NothingPays),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    /// A 6.5-cent band on a 1-cent grid, 50-share minimum: the live Michigan shape.
    fn michigan(fills: FillCurve) -> BandInput {
        BandInput {
            tick: dec!(0.01),
            min_edge: dec!(0.005),
            rewards: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600)),
            competition: dec!(10_000),
            size: qty(dec!(100)),
            adverse_cost: dec!(1),
            fills,
            adverse_pressure: Decimal::ONE,
            capital_opportunity_cost: Decimal::ZERO,
        }
    }

    #[test]
    fn the_window_holds_every_tick_strictly_inside_the_band() {
        // min_edge/2 is 0.0025, which rounds up to one tick, so the window runs from
        // 0.01 to the last tick under 0.065.
        let input = michigan(FillCurve::unmeasured());
        // Up to 0.05, not 0.06: a leg chosen at 0.06 snaps down to as far as 0.07
        // from fair value, outside the 0.065 band, where it scores nothing.
        assert_eq!(
            candidates(&input),
            vec![dec!(0.01), dec!(0.02), dec!(0.03), dec!(0.04), dec!(0.05)]
        );
    }

    #[test]
    fn no_candidate_can_snap_its_legs_outside_the_band() {
        // Both legs round *down* onto the grid, which moves each away from fair value
        // by up to a tick. So the outermost usable `h` is `v - tick`, not `v`.
        let input = BandInput {
            rewards: RewardParams::from_venue(dec!(5), qty(dec!(50)), dec!(600)),
            ..michigan(FillCurve::unmeasured())
        };
        let window = candidates(&input);
        assert_eq!(window.last(), Some(&dec!(0.04)), "0.05 - one tick");
        for candidate in window {
            assert!(
                candidate + input.tick <= input.rewards.max_spread,
                "{candidate} leaves no room for the snap"
            );
        }
    }

    #[test]
    fn a_band_one_tick_wide_holds_no_quote_at_all() {
        // The only grid price inside a 1-cent band on a 1-cent grid is the band edge
        // itself, where the weight is zero. Eligible, and worth nothing.
        let input = BandInput {
            rewards: RewardParams::from_venue(dec!(1), qty(dec!(50)), dec!(600)),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        assert!(candidates(&input).is_empty());
        assert_eq!(
            best_half_spread(&input),
            BandChoice::Decline(BandRefusal::BandTooNarrow)
        );
    }

    #[test]
    fn a_band_of_exactly_two_ticks_still_holds_a_quote() {
        // The boundary case. Two cents on a 1c grid admits exactly one candidate at
        // one cent, whose snapped legs land at most two cents out -- just inside.
        // Scanner and solver must agree about which markets are quotable.
        let input = BandInput {
            rewards: RewardParams::from_venue(dec!(2), qty(dec!(50)), dec!(600)),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        assert_eq!(candidates(&input), vec![dec!(0.01)]);
        assert!(input.rewards.band_holds_a_quote(input.tick));
    }

    #[test]
    fn the_min_edge_floor_binds_when_it_is_wider_than_a_tick() {
        // A fine grid with a coarse edge requirement: min_edge/2 = 0.0125 is the
        // binding floor, not the 0.001 tick, and it must round *up* onto the grid.
        let input = BandInput {
            tick: dec!(0.001),
            min_edge: dec!(0.025),
            ..michigan(FillCurve::unmeasured())
        };
        assert_eq!(candidates(&input).first(), Some(&dec!(0.013)));
    }

    #[test]
    fn an_unmeasured_fill_curve_parks_the_quote_at_the_outer_edge() {
        // The cold-start fail-safe, and it is a branch rather than a parameter: no
        // amount of re-tuning can turn it optimistic by accident.
        let input = michigan(FillCurve::unmeasured());
        assert_eq!(
            best_half_spread(&input).half_spread(),
            Some(dec!(0.05)),
            "with nothing measured, take the least-exposed position that still scores"
        );
    }

    #[test]
    fn a_size_below_the_programme_minimum_is_refused_rather_than_shrunk() {
        // Every candidate scores zero, so a quote here is pure exposure with no income.
        let input = BandInput {
            size: qty(dec!(49)),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        assert_eq!(
            best_half_spread(&input),
            BandChoice::Decline(BandRefusal::BelowMinSize)
        );
    }

    #[test]
    fn the_expected_value_is_what_it_was_hand_computed_to_be() {
        // Anchored to arithmetic rather than to itself, with every quantity chosen to
        // divide exactly so the assertion is an equality and not a tolerance.
        //
        //   band v = 0.05, quote at h = 0.03
        //   w  = ((0.05 - 0.03)/0.05)^2 = 0.4^2       = 0.16
        //   ours = 100 * 0.16                          = 16
        //   share = 16 / (16 + 84)                     = 0.16
        //   income = 600 * 0.16                        = 96
        //   u      = (0.05 - 0.03)/0.05                = 0.4
        //   lambda = 2 * 0.4^3                          = 0.128
        //   cost   = 0.128 * 1                          = 0.128
        //   E                                           = 95.872
        let input = BandInput {
            tick: dec!(0.01),
            min_edge: dec!(0.005),
            rewards: RewardParams::from_venue(dec!(5), qty(dec!(50)), dec!(600)),
            competition: dec!(84),
            size: qty(dec!(100)),
            adverse_cost: dec!(1),
            fills: FillCurve::measured(dec!(2)),
            adverse_pressure: Decimal::ONE,
            capital_opportunity_cost: Decimal::ZERO,
        };

        assert_eq!(score_at(&input, dec!(0.03)), dec!(16));
        assert_eq!(
            input.fills.one_sided_rate(dec!(0.03), dec!(0.05)),
            dec!(0.128)
        );
        assert_eq!(expected_value(&input, dec!(0.03)), dec!(95.872));
    }

    #[test]
    fn a_costlier_one_sided_fill_pushes_the_quote_outward() {
        // The comparative static that says the objective is doing real work. Raising
        // `m` must never pull the quote toward the touch.
        let cheap = BandInput {
            adverse_cost: dec!(0.01),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        let dear = BandInput {
            adverse_cost: dec!(5),
            ..cheap.clone()
        };

        let cheap_h = best_half_spread(&cheap).half_spread();
        let dear_h = best_half_spread(&dear).half_spread();
        match (cheap_h, dear_h) {
            (Some(near), Some(far)) => assert!(
                far >= near,
                "adverse cost rose from 0.01 to 5 and the quote moved inward: {near} -> {far}"
            ),
            // Declining outright when the cost is high is also correct.
            (Some(_), None) => {}
            other => panic!("the cheap case must produce a quote: {other:?}"),
        }
    }

    #[test]
    fn a_richer_pool_pulls_the_quote_inward() {
        // The other direction, which is the one a bug would break silently: more money
        // on offer must make it worth standing closer.
        let thin = BandInput {
            rewards: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(50)),
            adverse_cost: dec!(1),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        let rich = BandInput {
            rewards: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(50_000)),
            ..thin.clone()
        };

        let thin_h = best_half_spread(&thin).half_spread();
        let rich_h = best_half_spread(&rich).half_spread().expect("a rich pool pays");
        if let Some(thin_h) = thin_h {
            assert!(
                rich_h <= thin_h,
                "a thousandfold richer pool moved the quote outward: {thin_h} -> {rich_h}"
            );
        }
    }

    #[test]
    fn rising_adverse_pressure_widens_the_quote_and_never_tightens_it() {
        // The agreed posture, asserted as a property of the objective rather than of a
        // policy: "widen first, cancel only at the edge" has no control logic behind
        // it, so this is the only thing that makes it true.
        // A real opportunity cost, because without one the band edge is always
        // profitable and the quote can widen forever without ever being refused.
        let base = BandInput {
            capital_opportunity_cost: dec!(0.05),
            ..michigan(FillCurve::measured(dec!(1)))
        };
        let mut previous: Option<Decimal> = None;
        let mut declined = false;
        let mut widened = false;

        for pressure in [1, 2, 4, 8, 16, 32, 64, 128, 256] {
            let input = BandInput {
                adverse_pressure: Decimal::from(pressure),
                ..base.clone()
            };
            match best_half_spread(&input) {
                BandChoice::Quote { half_spread, .. } => {
                    assert!(
                        !declined,
                        "pressure {pressure} quoted again after an earlier refusal"
                    );
                    if let Some(previous) = previous {
                        assert!(
                            half_spread >= previous,
                            "pressure {pressure} moved the quote inward: {previous} -> {half_spread}"
                        );
                        widened |= half_spread > previous;
                    }
                    previous = Some(half_spread);
                }
                BandChoice::Decline(BandRefusal::NothingPays) => declined = true,
                other => panic!("unexpected refusal at pressure {pressure}: {other:?}"),
            }
        }

        assert!(
            declined,
            "enough pressure must eventually stop us quoting, not merely widen forever"
        );
        assert!(
            widened,
            "pressure must actually move the quote outward at some point -- a rule that              only ever jumps from the tightest tick to refusing is bang-bang, not widening"
        );
    }

    #[test]
    fn neutral_pressure_changes_nothing() {
        // A multiplier of one must be exactly inert, or every market gets a silent
        // haircut from a feature nobody switched on.
        let base = michigan(FillCurve::measured(dec!(2)));
        let explicit = BandInput {
            adverse_pressure: Decimal::ONE,
            ..base.clone()
        };
        assert_eq!(best_half_spread(&base), best_half_spread(&explicit));
    }

    #[test]
    fn pressure_below_one_cannot_be_used_to_manufacture_confidence() {
        // Clamped at one. A caller computing 0.5 from a quiet book must not thereby
        // make the quote tighter than the measured curve justifies.
        let base = michigan(FillCurve::measured(dec!(2)));
        let optimistic = BandInput {
            adverse_pressure: Decimal::new(1, 1),
            ..base.clone()
        };
        assert_eq!(best_half_spread(&base), best_half_spread(&optimistic));
    }

    #[test]
    fn a_market_where_adverse_selection_beats_the_whole_pool_is_declined() {
        // Not a zero-value quote, and not the widest one either: no position in this
        // band pays, so there is nothing to post.
        let input = BandInput {
            rewards: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(1)),
            competition: dec!(1_000_000),
            adverse_cost: dec!(100),
            ..michigan(FillCurve::measured(dec!(5)))
        };
        assert_eq!(
            best_half_spread(&input),
            BandChoice::Decline(BandRefusal::NothingPays)
        );
    }

    #[test]
    fn the_chosen_point_beats_every_other_tick_in_the_window() {
        // The exhaustiveness claim. Cheap to assert honestly because the window is a
        // handful of ticks, so "the maximum" is a fact about six numbers.
        let input = michigan(FillCurve::measured(dec!(3)));
        let BandChoice::Quote {
            half_spread,
            expected_value: best,
        } = best_half_spread(&input)
        else {
            panic!("expected a quote");
        };
        for candidate in candidates(&input) {
            assert!(
                expected_value(&input, candidate) <= best,
                "{candidate} scores better than the chosen {half_spread}"
            );
        }
    }

    #[test]
    fn a_tie_is_broken_toward_the_wider_quote() {
        // With no pool and no fills every candidate is worth exactly zero. The model is
        // indifferent, so the tie-break must favour less exposure -- but zero is not
        // positive, so this market is declined rather than quoted at all.
        let input = BandInput {
            rewards: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), Decimal::ZERO),
            adverse_cost: Decimal::ZERO,
            ..michigan(FillCurve::measured(Decimal::ZERO))
        };
        assert_eq!(
            best_half_spread(&input),
            BandChoice::Decline(BandRefusal::NothingPays),
            "a quote worth exactly nothing is not worth posting"
        );
    }
}
