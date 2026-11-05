//! Fitting the fill curve to what actually happened.
//!
//! # The loop this closes
//!
//! [`FillCurve::unmeasured`] makes the band solver park every quote at the outermost
//! eligible tick. That is the right posture while the fill rate is unknown — it takes
//! the least adverse selection on offer — but it is also the *least* the band can pay.
//! On a 6.5-cent band with a 1-cent grid the outer tick scores `w = 0.0059` against
//! `0.716` one tick in, a factor of about 120. Cold start is therefore an expensive
//! place to stay, and without something to fit a curve from, it is the only place the
//! engine can ever be.
//!
//! # The unit of observation is a rung, not an order
//!
//! `lambda_one` is the **one-sided** fill rate. A rung whose two legs both fill leaves
//! a matched complete set worth exactly $1 at resolution — that is profit, and counting
//! it as adverse selection would teach the engine to flee the thing it is trying to do.
//! So observations are recorded per `(market, level)` rung, with the outcome of *both*
//! legs, and only [`RungOutcome::OneSide`] counts toward the rate.
//!
//! # Refusing is the safe direction
//!
//! A fitted curve that is too *flat* or too *low* makes the engine quote tighter, which
//! is the one direction a measurement error must never push it. Every refusal below
//! exists because the alternative is a confident number derived from not enough
//! evidence.

use std::collections::BTreeMap;

use rust_decimal::{Decimal, MathematicalOps};

use crate::band::{FillCurve, MIN_FILL_EXPONENT};

/// Rungs required before a curve is fitted at all.
pub const MIN_RUNGS: usize = 200;
/// Distinct distance buckets that must show a one-sided fill.
///
/// Two, because one point cannot identify a slope: a single bucket fits infinitely many
/// `(at_mid, exponent)` pairs and choosing among them would be invention.
pub const MIN_BUCKETS: usize = 2;
/// Width of a distance bucket, as a fraction of the band.
const BUCKET_WIDTH: Decimal = Decimal::from_parts(1, 0, 0, false, 1);
/// Seconds in a day, for turning resting time into a daily rate.
const SECONDS_PER_DAY: i64 = 86_400;

/// What became of one rung while it rested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RungOutcome {
    /// Neither leg traded. The common case, and the one we are quoting for.
    Neither,
    /// Exactly one leg traded. **This is the cost** the objective prices.
    OneSide,
    /// Both legs traded, leaving a matched complete set. Profit, not adverse selection.
    Both,
}

/// One rung's life, from posting to leaving the book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RungObservation {
    /// `h`, the half-spread actually quoted.
    pub half_spread: Decimal,
    /// `v`, the band it was quoted inside, so `u = (v-h)/v` is recoverable.
    pub max_spread: Decimal,
    pub resting_seconds: Decimal,
    pub outcome: RungOutcome,
}

impl RungObservation {
    /// `u = (v - h) / v`: 1 at the midpoint, 0 at the band edge.
    fn closeness(&self) -> Option<Decimal> {
        if self.max_spread <= Decimal::ZERO {
            return None;
        }
        let u = (self.max_spread - self.half_spread.abs()) / self.max_spread;
        (u > Decimal::ZERO && u <= Decimal::ONE).then_some(u)
    }

    fn resting_days(&self) -> Decimal {
        self.resting_seconds.max(Decimal::ZERO) / Decimal::from(SECONDS_PER_DAY)
    }
}

/// Why no curve was fitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitRefusal {
    /// Not enough rungs to say anything.
    TooFewRungs { have: usize, need: usize },
    /// One-sided fills seen in too few distinct distance buckets. A slope needs two
    /// points, and inventing the second is how a curve becomes a guess with a decimal
    /// point on it.
    TooFewBuckets { have: usize, need: usize },
    /// No resting time, or no one-sided fills at all — nothing to fit.
    NoSignal,
    /// The fitted fall-off is shallower than the venue's reward weight. Below that the
    /// objective stops having an interior optimum and the engine loses its ability to
    /// widen, so the fit is rejected rather than clamped into a shape it did not have.
    ExponentTooLow { fitted: Decimal, floor: Decimal },
}

/// One distance bucket's observed one-sided fill rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    /// Representative `u` for the bucket.
    closeness: Decimal,
    one_sided: Decimal,
    resting_days: Decimal,
}

impl Bucket {
    fn rate(&self) -> Option<Decimal> {
        (self.resting_days > Decimal::ZERO && self.one_sided > Decimal::ZERO)
            .then(|| self.one_sided / self.resting_days)
    }
}

/// Fits `lambda_one(u) = at_mid * u^k` to observed rungs.
///
/// Least squares on `ln(rate) = ln(at_mid) + k * ln(u)`, which is exact in `Decimal`
/// through the `maths` feature rather than going via floats.
pub fn fit_fill_curve(observations: &[RungObservation]) -> Result<FillCurve, FitRefusal> {
    // Count what is *usable*, not what was recorded. A rung that rested outside its
    // band carries no information about the fill curve, and counting it would let a bot
    // quoting ineligibly report "not enough data yet" indefinitely — the same refusal a
    // healthy bot shows in its first hour, which is the one confusion this must avoid.
    let usable: Vec<(&RungObservation, Decimal)> = observations
        .iter()
        .filter_map(|observation| Some((observation, observation.closeness()?)))
        .collect();
    if usable.len() < MIN_RUNGS {
        return Err(FitRefusal::TooFewRungs {
            have: usable.len(),
            need: MIN_RUNGS,
        });
    }

    // Bucket by closeness, so repeated quoting at one distance becomes one data point
    // rather than a thousand identical ones.
    let mut buckets: BTreeMap<i64, Bucket> = BTreeMap::new();
    for (observation, u) in usable {
        let key = (u / BUCKET_WIDTH).floor();
        let key = i64::try_from(key).unwrap_or(0);
        let entry = buckets.entry(key).or_insert(Bucket {
            closeness: Decimal::ZERO,
            one_sided: Decimal::ZERO,
            resting_days: Decimal::ZERO,
        });
        // Resting-time weighted centre, so a bucket's representative distance is where
        // the time was actually spent.
        let days = observation.resting_days();
        entry.closeness = if entry.resting_days + days > Decimal::ZERO {
            (entry.closeness * entry.resting_days + u * days) / (entry.resting_days + days)
        } else {
            u
        };
        entry.resting_days += days;
        if observation.outcome == RungOutcome::OneSide {
            entry.one_sided += Decimal::ONE;
        }
    }

    let points: Vec<(Decimal, Decimal)> = buckets
        .values()
        .filter_map(|bucket| Some((bucket.closeness, bucket.rate()?)))
        .filter(|(u, rate)| *u > Decimal::ZERO && *u < Decimal::ONE && *rate > Decimal::ZERO)
        .collect();

    if points.is_empty() {
        return Err(FitRefusal::NoSignal);
    }
    if points.len() < MIN_BUCKETS {
        return Err(FitRefusal::TooFewBuckets {
            have: points.len(),
            need: MIN_BUCKETS,
        });
    }

    // Least squares in log space.
    let n = Decimal::from(points.len() as u64);
    let logs: Vec<(Decimal, Decimal)> = points
        .iter()
        .map(|(u, rate)| (u.ln(), rate.ln()))
        .collect();
    let sum_x: Decimal = logs.iter().map(|(x, _)| *x).sum();
    let sum_y: Decimal = logs.iter().map(|(_, y)| *y).sum();
    let sum_xy: Decimal = logs.iter().map(|(x, y)| *x * *y).sum();
    let sum_xx: Decimal = logs.iter().map(|(x, _)| *x * *x).sum();

    let denominator = n * sum_xx - sum_x * sum_x;
    if denominator == Decimal::ZERO {
        // Every bucket at the same distance: a vertical fit, which says nothing about
        // the slope.
        return Err(FitRefusal::TooFewBuckets {
            have: 1,
            need: MIN_BUCKETS,
        });
    }
    let exponent = (n * sum_xy - sum_x * sum_y) / denominator;
    if exponent < MIN_FILL_EXPONENT {
        return Err(FitRefusal::ExponentTooLow {
            fitted: exponent,
            floor: MIN_FILL_EXPONENT,
        });
    }

    let intercept = (sum_y - exponent * sum_x) / n;
    let at_mid = intercept.exp();
    if at_mid <= Decimal::ZERO {
        return Err(FitRefusal::NoSignal);
    }

    Ok(FillCurve::measured_with_exponent(at_mid, exponent))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// Rungs generated from a known curve, so the fit has a right answer to find.
    ///
    /// Distances are kept to the inner half of the band and the rate low enough that no
    /// bucket saturates. Saturation is not a detail: capping a bucket at "every rung
    /// filled" flattens the measured curve and pulls the fitted exponent down, which is
    /// exactly the error the fitter exists to avoid making on real data.
    fn from_curve(at_mid: Decimal, exponent: Decimal, per_distance: usize) -> Vec<RungObservation> {
        let band = dec!(0.065);
        let mut out = Vec::new();
        for ticks in [1_i64, 2, 3, 4] {
            let half_spread = Decimal::from(ticks) / Decimal::from(100);
            let u = (band - half_spread) / band;
            let rate = at_mid * u.powd(exponent);
            // `rate` one-sided fills per resting-day, over `per_distance` rung-days.
            let wanted = rate * Decimal::from(per_distance as u64);
            assert!(
                wanted < Decimal::from(per_distance as u64),
                "the fixture saturates at {half_spread}: {wanted} fills from {per_distance}                  rung-days would clamp and flatten the curve"
            );
            let fills = i64::try_from(wanted.round()).unwrap_or(0).max(0) as usize;
            for index in 0..per_distance {
                out.push(RungObservation {
                    half_spread,
                    max_spread: band,
                    resting_seconds: Decimal::from(SECONDS_PER_DAY),
                    outcome: if index < fills {
                        RungOutcome::OneSide
                    } else {
                        RungOutcome::Neither
                    },
                });
            }
        }
        out
    }

    #[test]
    fn a_curve_fitted_to_its_own_output_recovers_its_parameters() {
        // The fitter has a right answer here, so this is a test of arithmetic rather
        // than of plausibility.
        let observations = from_curve(dec!(0.5), dec!(3), 1000);
        let fitted = fit_fill_curve(&observations).expect("enough signal to fit");

        assert!(
            (fitted.exponent - dec!(3)).abs() < dec!(0.35),
            "exponent {} should be near 3",
            fitted.exponent
        );
        assert!(
            fitted.at_mid > dec!(0.3) && fitted.at_mid < dec!(0.8),
            "at_mid {} should be near 0.5",
            fitted.at_mid
        );
        assert!(fitted.measured, "a fitted curve is a measured one");
    }

    #[test]
    fn too_few_rungs_is_refused_rather_than_fitted_confidently() {
        let few = from_curve(dec!(0.5), dec!(3), 2);
        assert!(matches!(
            fit_fill_curve(&few),
            Err(FitRefusal::TooFewRungs { .. })
        ));
    }

    #[test]
    fn rungs_that_rested_outside_their_band_do_not_count_towards_the_sample() {
        // A real bug produced exactly this: a snap pushed both legs past `v`, so every
        // rung recorded `h > v`. Those carry no information about the fill curve, and
        // the refusal must say the sample is empty rather than claim it is full.
        let ineligible: Vec<RungObservation> = (0..MIN_RUNGS * 2)
            .map(|_| RungObservation {
                half_spread: dec!(0.067),
                max_spread: dec!(0.065),
                resting_seconds: Decimal::from(SECONDS_PER_DAY),
                outcome: RungOutcome::Neither,
            })
            .collect();
        assert_eq!(
            fit_fill_curve(&ineligible),
            Err(FitRefusal::TooFewRungs {
                have: 0,
                need: MIN_RUNGS
            }),
            "ineligible rungs must not pad the count"
        );
    }

    #[test]
    fn one_distance_cannot_identify_a_slope() {
        // A single bucket fits infinitely many (at_mid, exponent) pairs. Choosing among
        // them would be invention with a decimal point on it.
        let single: Vec<RungObservation> = (0..MIN_RUNGS + 10)
            .map(|index| RungObservation {
                half_spread: dec!(0.01),
                max_spread: dec!(0.065),
                resting_seconds: Decimal::from(SECONDS_PER_DAY),
                outcome: if index % 2 == 0 {
                    RungOutcome::OneSide
                } else {
                    RungOutcome::Neither
                },
            })
            .collect();
        assert!(matches!(
            fit_fill_curve(&single),
            Err(FitRefusal::TooFewBuckets { .. })
        ));
    }

    #[test]
    fn a_fall_off_shallower_than_the_reward_weight_is_rejected_not_clamped() {
        // Below the venue's own exponent the objective stops having an interior optimum
        // and the engine can no longer widen. A curve that shape is not usable, and
        // clamping it would report a fit the data did not support.
        let flat = from_curve(dec!(0.5), Decimal::ONE, 1000);
        assert!(
            matches!(fit_fill_curve(&flat), Err(FitRefusal::ExponentTooLow { .. })),
            "a linear fall-off must be refused"
        );
    }

    #[test]
    fn rungs_that_never_filled_leave_nothing_to_fit() {
        // A perfectly quiet soak is a real outcome and must refuse, not return a curve
        // asserting a fill rate of zero everywhere.
        let quiet: Vec<RungObservation> = (0..MIN_RUNGS + 10)
            .map(|index| RungObservation {
                half_spread: Decimal::from(index as i64 % 6 + 1) / Decimal::from(100),
                max_spread: dec!(0.065),
                resting_seconds: Decimal::from(SECONDS_PER_DAY),
                outcome: RungOutcome::Neither,
            })
            .collect();
        assert_eq!(fit_fill_curve(&quiet), Err(FitRefusal::NoSignal));
    }

    #[test]
    fn both_legs_filling_is_not_counted_as_adverse_selection() {
        // The distinction the whole objective rests on: a matched set is profit. If
        // `Both` counted, a soak that went perfectly would teach the engine to flee.
        let mut matched = from_curve(dec!(0.5), dec!(3), 1000);
        for observation in &mut matched {
            if observation.outcome == RungOutcome::OneSide {
                observation.outcome = RungOutcome::Both;
            }
        }
        assert_eq!(fit_fill_curve(&matched), Err(FitRefusal::NoSignal));
    }
}
