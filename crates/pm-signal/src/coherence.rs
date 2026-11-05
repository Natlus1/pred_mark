//! Probability coherence across a family of thresholds.
//!
//! # A different inconsistency from sum-to-one
//!
//! A neg-risk group's outcomes partition the state space, so their prices must sum to
//! a dollar. A **threshold family** is a different shape: its events are *nested*.
//!
//! `Chiefs win by more than 21.5` implies `Chiefs win by more than 1.5`. The first
//! event is a subset of the second, so its probability can never be higher. Likewise
//! `total over 110.5` is a subset of `total over 108.5`, and `gas above 54` of
//! `gas above 52`. Whenever that ordering is violated on *executable* prices, there is
//! a riskless trade.
//!
//! # The trade, and why it suits this venue
//!
//! Let `sup` be the event that must be at least as likely, `sub` the one nested inside
//! it. Hold one `YES_sup` and one `NO_sub`:
//!
//! | state | `YES_sup` | `NO_sub` | total |
//! |---|---|---|---|
//! | `sub` occurs (so `sup` does too) | 1 | 0 | **1** |
//! | `sup` but not `sub`              | 1 | 1 | **2** |
//! | neither                          | 0 | 1 | **1** |
//!
//! The payoff is never below a dollar and is sometimes two. So the position is worth
//! buying at any cost under a dollar:
//!
//! ```text
//! cost = ask(YES_sup) + ask(NO_sub) = ask_sup + (1 - bid_sub) < 1
//!      <=>  ask_sup < bid_sub
//! ```
//!
//! Both legs are **buys**, which matters here: the venue has no shorting, so a
//! construction needing a short leg would be unexecutable from a flat book. This one
//! only locks collateral.
//!
//! # Inferring the direction is the dangerous part
//!
//! Whether probability rises or falls with the threshold depends on the template --
//! `Spread: Chiefs (-21.5)` runs the opposite way to `Rebounds O/U 5.5` -- and parsing
//! intent out of question text is brittle. So the direction is inferred from the prices
//! themselves, and **ambiguity is refused rather than guessed**.
//!
//! That refusal is not fastidiousness. Guessing the direction inverts the comparison,
//! and an inverted comparison reports the *coherent* pairs as arbitrage: a three-member
//! family where both directions fit equally well produced three confident false
//! positives before this check existed.

use pm_core::{FeeSchedule, Liquidity, Price, Qty, Tick};
use rust_decimal::Decimal;

/// One member of a threshold family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThresholdQuote {
    /// The varying number in the question: a line, a spread, a price level.
    pub threshold: Decimal,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub bid_size: Decimal,
    pub ask_size: Decimal,
    /// For reporting.
    pub label: String,
}

impl ThresholdQuote {
    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_bid? + self.best_ask?) / Decimal::TWO)
    }
}

/// Which way probability runs as the threshold increases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// A higher threshold is less likely: `over 110.5` inside `over 108.5`.
    Decreasing,
    /// A higher threshold is more likely: `Spread: Chiefs (-1.5)` contains
    /// `Spread: Chiefs (-21.5)`.
    Increasing,
}

/// Why a family could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoherenceProblem {
    /// Too few members to infer a direction with any confidence.
    TooFewMembers,
    /// Not enough two-sided quotes.
    MissingQuotes,
    /// Neither direction fits well enough to be trusted. Refused, not guessed.
    DirectionAmbiguous,
    /// The prices are so disordered that the family is probably not a threshold
    /// family at all.
    NotMonotone,
}

/// A riskless trade implied by a violated nesting relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoherenceArb {
    /// Buy this one: the event that must be at least as likely.
    pub buy_yes: String,
    pub buy_yes_price: Decimal,
    /// Buy the complement of this one: the nested, less likely event.
    pub buy_no: String,
    /// Price paid for the NO leg, i.e. `1 - bid`.
    pub buy_no_price: Decimal,
    /// `bid_sub - ask_sup`, before fees. The guaranteed profit per set.
    pub gross_edge: Decimal,
    pub fee_per_set: Decimal,
    /// Sets reachable, bounded by the thinner of the two legs.
    pub sets: Decimal,
}

impl CoherenceArb {
    pub fn net_edge(&self) -> Decimal {
        self.gross_edge - self.fee_per_set
    }

    pub fn net_profit(&self) -> Decimal {
        (self.net_edge() * self.sets).max(Decimal::ZERO)
    }

    pub fn is_profitable(&self) -> bool {
        self.net_edge() > Decimal::ZERO && self.sets > Decimal::ZERO
    }
}

/// What a family analysis produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coherence {
    Ok {
        direction: Direction,
        /// Ordered-pair inversions in the chosen direction, as a diagnostic. A healthy
        /// family has none.
        inversions: usize,
        pairs: usize,
        arbs: Vec<CoherenceArb>,
    },
    Unusable(CoherenceProblem),
}

impl Coherence {
    pub fn arbs(&self) -> &[CoherenceArb] {
        match self {
            Self::Ok { arbs, .. } => arbs,
            Self::Unusable(_) => &[],
        }
    }

    pub fn problem(&self) -> Option<CoherenceProblem> {
        match self {
            Self::Unusable(problem) => Some(*problem),
            Self::Ok { .. } => None,
        }
    }
}

/// Smallest family that can support a direction inference.
///
/// Three members give only three ordered pairs, and a single disagreement splits them
/// evenly -- which is exactly the tie that produces a confidently wrong answer.
pub const MIN_FAMILY: usize = 4;

/// Analyses a threshold family for violated nesting relations.
pub fn analyse(
    quotes: &[ThresholdQuote],
    fees: FeeSchedule,
    min_sets: Decimal,
) -> Coherence {
    if quotes.len() < MIN_FAMILY {
        return Coherence::Unusable(CoherenceProblem::TooFewMembers);
    }

    let mut usable: Vec<&ThresholdQuote> = quotes
        .iter()
        .filter(|quote| quote.best_bid.is_some() && quote.best_ask.is_some())
        .collect();
    if usable.len() < MIN_FAMILY {
        return Coherence::Unusable(CoherenceProblem::MissingQuotes);
    }
    usable.sort_by(|a, b| a.threshold.cmp(&b.threshold));

    // Count how badly each hypothesis fits, over every ordered pair rather than only
    // adjacent ones: a single misplaced member should register as the several
    // inversions it really is.
    let mut decreasing_misfits = 0usize;
    let mut increasing_misfits = 0usize;
    let mut pairs = 0usize;
    for i in 0..usable.len() {
        for j in (i + 1)..usable.len() {
            let (Some(lower), Some(higher)) = (usable[i].mid(), usable[j].mid()) else {
                continue;
            };
            pairs += 1;
            // `j` has the higher threshold.
            if higher > lower {
                decreasing_misfits += 1;
            }
            if higher < lower {
                increasing_misfits += 1;
            }
        }
    }
    if pairs == 0 {
        return Coherence::Unusable(CoherenceProblem::MissingQuotes);
    }

    let (direction, misfits, other) = if decreasing_misfits <= increasing_misfits {
        (Direction::Decreasing, decreasing_misfits, increasing_misfits)
    } else {
        (Direction::Increasing, increasing_misfits, decreasing_misfits)
    };

    // The winning hypothesis must fit well *and* clearly beat the alternative. Without
    // the second half, a flat family where every mid is identical would "fit" both
    // perfectly and the direction would be decided by a tiebreak.
    let total = Decimal::from(pairs as u64);
    let fit = Decimal::from(misfits as u64) / total;
    let rival = Decimal::from(other as u64) / total;

    if fit > Decimal::new(15, 2) {
        return Coherence::Unusable(CoherenceProblem::NotMonotone);
    }
    if rival < Decimal::new(40, 2) {
        return Coherence::Unusable(CoherenceProblem::DirectionAmbiguous);
    }

    let tick = Tick::new(Decimal::new(1, 6)).expect("a valid tick");
    let one = Qty::new(Decimal::ONE).expect("a valid unit");
    let mut arbs = Vec::new();

    for i in 0..usable.len() {
        for j in 0..usable.len() {
            if i == j {
                continue;
            }
            // Which of the pair must be at least as likely.
            let (sup, sub) = match direction {
                // Lower threshold is the superset.
                Direction::Decreasing if usable[i].threshold < usable[j].threshold => {
                    (usable[i], usable[j])
                }
                // Higher threshold is the superset.
                Direction::Increasing if usable[i].threshold > usable[j].threshold => {
                    (usable[i], usable[j])
                }
                _ => continue,
            };

            let (Some(ask_sup), Some(bid_sub)) = (sup.best_ask, sub.best_bid) else {
                continue;
            };
            if ask_sup >= bid_sub {
                continue;
            }

            // Both legs cross the spread, so both pay the taker rate.
            let no_price = Decimal::ONE - bid_sub;
            let mut fee_per_set = Decimal::ZERO;
            for price in [ask_sup, no_price] {
                if let Ok(price) = Price::new(price, tick) {
                    fee_per_set += fees.charge(Liquidity::Taker, price, one).get();
                }
            }

            let sets = sup.ask_size.min(sub.bid_size).max(Decimal::ZERO);
            let arb = CoherenceArb {
                buy_yes: sup.label.clone(),
                buy_yes_price: ask_sup,
                buy_no: sub.label.clone(),
                buy_no_price: no_price,
                gross_edge: bid_sub - ask_sup,
                fee_per_set,
                sets,
            };
            if arb.is_profitable() && sets >= min_sets {
                arbs.push(arb);
            }
        }
    }

    // Best first, and deterministic for equal profit.
    arbs.sort_by(|a, b| {
        b.net_profit()
            .cmp(&a.net_profit())
            .then(a.buy_yes.cmp(&b.buy_yes))
    });

    Coherence::Ok {
        direction,
        inversions: misfits,
        pairs,
        arbs,
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn quote(threshold: Decimal, bid: Decimal, ask: Decimal) -> ThresholdQuote {
        ThresholdQuote {
            threshold,
            best_bid: Some(bid),
            best_ask: Some(ask),
            bid_size: dec!(100),
            ask_size: dec!(100),
            label: format!("line {threshold}"),
        }
    }

    fn live_fees() -> FeeSchedule {
        FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25))
    }

    /// A healthy over/under ladder: a higher line is less likely.
    fn coherent_ladder() -> Vec<ThresholdQuote> {
        vec![
            quote(dec!(104.5), dec!(0.80), dec!(0.82)),
            quote(dec!(106.5), dec!(0.70), dec!(0.72)),
            quote(dec!(108.5), dec!(0.58), dec!(0.60)),
            quote(dec!(110.5), dec!(0.45), dec!(0.47)),
            quote(dec!(112.5), dec!(0.33), dec!(0.35)),
        ]
    }

    #[test]
    fn a_coherent_ladder_yields_no_arbitrage() {
        let result = analyse(&coherent_ladder(), FeeSchedule::ZERO, Decimal::ZERO);

        match result {
            Coherence::Ok {
                direction,
                inversions,
                arbs,
                ..
            } => {
                assert_eq!(direction, Direction::Decreasing);
                assert_eq!(inversions, 0);
                assert!(arbs.is_empty());
            }
            other => panic!("expected a usable family, got {other:?}"),
        }
    }

    #[test]
    fn a_nesting_violation_becomes_a_riskless_two_buy_trade() {
        // The 110.5 line is offered below what the 108.5 line bids, even though
        // "over 110.5" is strictly contained in "over 108.5".
        let mut ladder = coherent_ladder();
        ladder[3] = quote(dec!(110.5), dec!(0.45), dec!(0.52));
        ladder[2] = quote(dec!(108.5), dec!(0.56), dec!(0.60));
        // Now ask(108.5) = 0.60 vs bid(110.5) = 0.45 -- still coherent. Introduce the
        // real violation: the wider event offered cheaper than the narrower one bids.
        ladder[2] = quote(dec!(108.5), dec!(0.56), dec!(0.40));

        let result = analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO);
        let arbs = result.arbs();

        assert!(!arbs.is_empty(), "expected an arbitrage, got {result:?}");
        let best = &arbs[0];
        assert_eq!(best.buy_yes, "line 108.5", "buy the event that must be likelier");
        assert_eq!(best.buy_yes_price, dec!(0.40));
        assert_eq!(best.gross_edge, dec!(0.05), "0.45 bid less 0.40 ask");

        // Both legs are buys, so the trade is executable from a flat book on a venue
        // with no shorting.
        assert_eq!(best.buy_no_price, dec!(0.55), "1 - 0.45");
        assert_eq!(
            best.buy_yes_price + best.buy_no_price,
            dec!(0.95),
            "under a dollar for a payoff that is never below one"
        );
    }

    #[test]
    fn an_increasing_family_is_handled_the_other_way_round() {
        // Point spreads run the opposite way: a smaller handicap is easier to cover.
        let ladder = vec![
            quote(dec!(-21.5), dec!(0.02), dec!(0.04)),
            quote(dec!(-14.5), dec!(0.08), dec!(0.10)),
            quote(dec!(-8.5), dec!(0.18), dec!(0.20)),
            quote(dec!(-4.5), dec!(0.32), dec!(0.34)),
            quote(dec!(-1.5), dec!(0.46), dec!(0.48)),
        ];
        let result = analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO);

        match result {
            Coherence::Ok {
                direction, arbs, ..
            } => {
                assert_eq!(direction, Direction::Increasing);
                assert!(arbs.is_empty());
            }
            other => panic!("expected a usable family, got {other:?}"),
        }
    }

    #[test]
    fn an_ambiguous_direction_is_refused_rather_than_guessed() {
        // A flat family fits both hypotheses perfectly. Guessing inverts the
        // comparison, which turns every coherent pair into a reported arbitrage --
        // the exact failure that motivated this check.
        let flat = vec![
            quote(dec!(1), dec!(0.40), dec!(0.42)),
            quote(dec!(2), dec!(0.40), dec!(0.42)),
            quote(dec!(3), dec!(0.40), dec!(0.42)),
            quote(dec!(4), dec!(0.40), dec!(0.42)),
        ];
        let result = analyse(&flat, FeeSchedule::ZERO, Decimal::ZERO);

        assert_eq!(
            result.problem(),
            Some(CoherenceProblem::DirectionAmbiguous)
        );
        assert!(result.arbs().is_empty());
    }

    #[test]
    fn a_family_too_small_to_read_is_refused() {
        // Three members give three ordered pairs, and one disagreement splits them
        // evenly. That tie is where a confidently wrong direction comes from.
        let tiny = vec![
            quote(dec!(3.5), dec!(0.45), dec!(0.48)),
            quote(dec!(4.5), dec!(0.35), dec!(0.38)),
            quote(dec!(5.5), dec!(0.24), dec!(0.26)),
        ];
        assert_eq!(
            analyse(&tiny, FeeSchedule::ZERO, Decimal::ZERO).problem(),
            Some(CoherenceProblem::TooFewMembers)
        );
    }

    #[test]
    fn a_disordered_family_is_not_treated_as_a_threshold_ladder() {
        let noise = vec![
            quote(dec!(1), dec!(0.20), dec!(0.22)),
            quote(dec!(2), dec!(0.70), dec!(0.72)),
            quote(dec!(3), dec!(0.10), dec!(0.12)),
            quote(dec!(4), dec!(0.60), dec!(0.62)),
            quote(dec!(5), dec!(0.30), dec!(0.32)),
        ];
        let problem = analyse(&noise, FeeSchedule::ZERO, Decimal::ZERO).problem();
        assert!(
            matches!(
                problem,
                Some(CoherenceProblem::NotMonotone)
                    | Some(CoherenceProblem::DirectionAmbiguous)
            ),
            "got {problem:?}"
        );
    }

    #[test]
    fn fees_on_both_legs_can_erase_a_thin_violation() {
        let mut ladder = coherent_ladder();
        // A one-cent violation.
        ladder[2] = quote(dec!(108.5), dec!(0.58), dec!(0.44));
        ladder[3] = quote(dec!(110.5), dec!(0.45), dec!(0.47));

        let gross = analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO);
        assert!(!gross.arbs().is_empty());

        let net = analyse(&ladder, live_fees(), Decimal::ZERO);
        let survived = net.arbs().iter().any(|arb| arb.gross_edge == dec!(0.01));
        assert!(
            !survived,
            "a one-cent edge cannot pay two taker fees: {:?}",
            net.arbs()
        );
    }

    #[test]
    fn an_arbitrage_with_no_size_behind_it_is_discarded() {
        let mut ladder = coherent_ladder();
        ladder[2] = ThresholdQuote {
            threshold: dec!(108.5),
            best_bid: Some(dec!(0.56)),
            best_ask: Some(dec!(0.40)),
            bid_size: dec!(100),
            // Only two shares offered on the leg we would have to buy.
            ask_size: dec!(2),
            label: "line 108.5".into(),
        };

        let plenty = analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO);
        assert_eq!(plenty.arbs()[0].sets, dec!(2));
        assert_eq!(plenty.arbs()[0].net_profit(), dec!(0.10));

        // With a floor on executable size, it is not reported at all.
        let filtered = analyse(&ladder, FeeSchedule::ZERO, dec!(25));
        assert!(filtered.arbs().is_empty());
    }

    #[test]
    fn the_payoff_of_the_position_is_never_below_a_dollar() {
        // Spelled out because the whole construction rests on it: holding YES on the
        // wider event and NO on the narrower one pays 1 or 2, never 0.
        let mut ladder = coherent_ladder();
        ladder[2] = quote(dec!(108.5), dec!(0.56), dec!(0.40));
        let arb = analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO).arbs()[0].clone();

        // sub occurs => sup occurs: 1 + 0.  sup only: 1 + 1.  neither: 0 + 1.
        for (yes_sup, no_sub) in [(1, 0), (1, 1), (0, 1)] {
            assert!(yes_sup + no_sub >= 1);
        }
        assert!(arb.buy_yes_price + arb.buy_no_price < Decimal::ONE);
    }

    #[test]
    fn members_without_two_sided_quotes_are_dropped_not_guessed() {
        let mut ladder = coherent_ladder();
        ladder[1].best_ask = None;
        ladder[4].best_bid = None;

        // Three usable members left, which is below the floor.
        assert_eq!(
            analyse(&ladder, FeeSchedule::ZERO, Decimal::ZERO).problem(),
            Some(CoherenceProblem::MissingQuotes)
        );
    }
}
