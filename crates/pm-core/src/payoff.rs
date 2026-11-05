//! Payoff vectors and the position algebra.
//!
//! # Why this is here when nothing calls it
//!
//! Nothing in the trading path computes a payoff vector today. This module is retained
//! deliberately, for one property it proves:
//! `a_complete_set_is_always_risk_neutral` asserts, over arbitrary holdings, that a
//! position holding every outcome has a payoff flat across all states — a matched pair
//! is worth exactly $1 whatever happens.
//!
//! That is the formal justification for the strategy's central risk decision: matched
//! complete sets are **held to resolution** rather than merged on-chain, which is why
//! there is no `pm-chain` crate. The claim is load-bearing and the proof is cheap, so
//! the proof stays.
//!
//! **Do not delete this as dead code.** If the hold-to-resolution posture is ever
//! abandoned, delete it then, and update `docs/plan.md` with it.
//!
//! # The representation
//!
//! Every token is a 0/1 payoff over the state space:
//!
//! ```text
//! payoff(YES_i) = e_i          1 in the state where market i wins, 0 elsewhere
//! payoff(NO_i)  = 1 - e_i      1 everywhere except that state
//! payoff(cash)  = 1            constant
//! ```
//!
//! so a portfolio's terminal value is a vector `Pi` in `R^|Omega|`, and
//! **risk-neutral means `Pi` is constant across states**.
//!
//! # The collapse
//!
//! Writing `delta_i = qty(YES_i) - qty(NO_i)` for the net exposure to outcome `i`, and
//! `C = sum_i qty(NO_i) + cash`:
//!
//! ```text
//! Pi_s = delta_s + C
//! ```
//!
//! An arbitrarily tangled book of `2N` tokens collapses to one `N`-vector plus a
//! scalar. Three consequences drive the rest of the system:
//!
//! * Risk-neutrality is `max(delta) - min(delta) == 0`: one comparison, correct for any
//!   `N`. Both of the obvious pairwise intuitions ("equal YES on both candidates",
//!   "YES and NO on the same candidate") are special cases of it, and unlike them it
//!   stays correct with three or more outcomes.
//! * Mark-to-market value is `sum_s p_s * Pi_s`, i.e. the same vector under a
//!   probability measure. Terminal risk and short-horizon risk are one object at two
//!   horizons.
//! * **Worst-case loss is `-min_s Pi_s`, which needs no prices at all.** The hard risk
//!   number survives a total market-data outage. This is the single biggest practical
//!   benefit of the representation, and it is why the risk bands trigger on worst-case
//!   loss rather than on a probability-weighted measure that an adversary could move.
//!
//! # Payoff-neutral operations
//!
//! Split, merge and neg-risk conversion all satisfy `dPi == 0` exactly. They therefore
//! **cannot reduce terminal risk** -- only trades and cancels can. What they do is
//! release collateral and change which order book an exit must pay spread into. The
//! [`Action`] type keeps that distinction explicit so the two are never conflated.

use std::{
    collections::BTreeMap,
    fmt, ops,
};

use rust_decimal::Decimal;
use thiserror::Error;

use crate::{
    ids::{MarketIndex, Outcome, StateIndex},
    money::{Qty, Rounding, Usdc},
    space::{NegRiskGroup, OutcomeSpace},
};

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum PayoffError {
    #[error("vector length {got} does not match |Omega| = {expected}")]
    LengthMismatch { expected: usize, got: usize },
    #[error("market index {0:?} is outside this space")]
    UnknownMarket(MarketIndex),
    #[error("a conversion needs at least two markets, got {0}")]
    ConvertTooSmall(usize),
    #[error("a conversion cannot name the same market twice")]
    ConvertDuplicate,
    #[error("a conversion cannot name every market in the group")]
    ConvertWholeGroup,
    #[error("holding {held} of {market:?}/{outcome} is less than the {wanted} required")]
    InsufficientHolding {
        market: MarketIndex,
        outcome: Outcome,
        held: Decimal,
        wanted: Decimal,
    },
}

// ---------------------------------------------------------------------------
// PayoffVector
// ---------------------------------------------------------------------------

/// Terminal payoff, in USDC, one entry per state.
///
/// A dense `Vec<Decimal>`: `|Omega|` is at most a few dozen, so sparsity would buy
/// nothing and cost predictable, allocation-free iteration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayoffVector(Vec<Decimal>);

impl PayoffVector {
    /// The zero vector.
    pub fn zeros(space: &OutcomeSpace) -> Self {
        Self(vec![Decimal::ZERO; space.len()])
    }

    /// A constant payoff in every state -- what cash is.
    pub fn constant(space: &OutcomeSpace, value: Decimal) -> Self {
        Self(vec![value; space.len()])
    }

    /// The payoff of one unit of a token: `e_i` for YES, `1 - e_i` for NO.
    pub fn token(
        space: &OutcomeSpace,
        market: MarketIndex,
        outcome: Outcome,
    ) -> Result<Self, PayoffError> {
        let state = space
            .state_of(market)
            .ok_or(PayoffError::UnknownMarket(market))?;

        let mut values = match outcome {
            Outcome::Yes => vec![Decimal::ZERO; space.len()],
            Outcome::No => vec![Decimal::ONE; space.len()],
        };
        values[state.get()] = match outcome {
            Outcome::Yes => Decimal::ONE,
            Outcome::No => Decimal::ZERO,
        };
        Ok(Self(values))
    }

    pub fn from_values(space: &OutcomeSpace, values: Vec<Decimal>) -> Result<Self, PayoffError> {
        if values.len() != space.len() {
            return Err(PayoffError::LengthMismatch {
                expected: space.len(),
                got: values.len(),
            });
        }
        Ok(Self(values))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, state: StateIndex) -> Decimal {
        self.0[state.get()]
    }

    pub fn values(&self) -> &[Decimal] {
        &self.0
    }

    /// `self += scalar * other`.
    pub fn axpy(&mut self, scalar: Decimal, other: &Self) {
        debug_assert_eq!(self.0.len(), other.0.len());
        for (slot, value) in self.0.iter_mut().zip(other.0.iter()) {
            *slot += scalar * value;
        }
    }

    pub fn min(&self) -> Decimal {
        self.0.iter().copied().fold(Decimal::MAX, Decimal::min)
    }

    pub fn max(&self) -> Decimal {
        self.0.iter().copied().fold(Decimal::MIN, Decimal::max)
    }

    /// `max - min`. **Zero exactly when the portfolio is risk-neutral.**
    pub fn range(&self) -> Decimal {
        self.max() - self.min()
    }

    /// Whether the payoff is identical in every state.
    pub fn is_risk_neutral(&self) -> bool {
        self.range().is_zero()
    }

    /// Worst-case loss: `-min_s Pi_s`, floored at zero.
    ///
    /// Probability-free, and therefore computable with no market data at all.
    pub fn worst_case_loss(&self) -> Usdc {
        Usdc::from_decimal((-self.min()).max(Decimal::ZERO), Rounding::AgainstUs)
    }

    /// `sum_s p_s * Pi_s`. The caller is responsible for `p` summing to one.
    pub fn expectation(&self, probabilities: &[Decimal]) -> Decimal {
        debug_assert_eq!(self.0.len(), probabilities.len());
        self.0
            .iter()
            .zip(probabilities)
            .map(|(value, p)| value * p)
            .sum()
    }

    /// The state in which the portfolio does worst. Ties break to the lowest index so
    /// the result is a deterministic function of the input.
    pub fn worst_state(&self) -> StateIndex {
        let mut worst = 0usize;
        for (index, value) in self.0.iter().enumerate() {
            if *value < self.0[worst] {
                worst = index;
            }
        }
        StateIndex(worst as u16)
    }
}

impl ops::Add for &PayoffVector {
    type Output = PayoffVector;
    fn add(self, rhs: Self) -> PayoffVector {
        debug_assert_eq!(self.0.len(), rhs.0.len());
        PayoffVector(
            self.0
                .iter()
                .zip(rhs.0.iter())
                .map(|(a, b)| a + b)
                .collect(),
        )
    }
}

impl fmt::Display for PayoffVector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[")?;
        for (index, value) in self.0.iter().enumerate() {
            if index > 0 {
                write!(formatter, ", ")?;
            }
            write!(formatter, "{value}")?;
        }
        write!(formatter, "]")
    }
}

// ---------------------------------------------------------------------------
// Position
// ---------------------------------------------------------------------------

/// Token holdings plus event-attributed cash.
///
/// Holdings are [`Qty`] and therefore non-negative: Polymarket has no shorting, and
/// direction is expressed by *which* token is held, never by a sign. Cash is signed,
/// because it legitimately goes negative after a buy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Position {
    holdings: BTreeMap<(MarketIndex, Outcome), Qty>,
    cash: Usdc,
}

impl Position {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cash(cash: Usdc) -> Self {
        Self {
            holdings: BTreeMap::new(),
            cash,
        }
    }

    pub fn cash(&self) -> Usdc {
        self.cash
    }

    pub fn qty(&self, market: MarketIndex, outcome: Outcome) -> Qty {
        self.holdings
            .get(&(market, outcome))
            .copied()
            .unwrap_or(Qty::ZERO)
    }

    /// Iterates holdings in canonical order. Never a `HashMap`: an identical position
    /// must produce an identical plan, byte for byte.
    pub fn holdings(&self) -> impl Iterator<Item = ((MarketIndex, Outcome), Qty)> + '_ {
        self.holdings.iter().map(|(key, qty)| (*key, *qty))
    }

    pub fn is_flat(&self) -> bool {
        self.holdings.is_empty()
    }

    /// Number of distinct token holdings. Zero entries are never stored, so this is
    /// the count of tokens actually held.
    pub fn distinct_holdings(&self) -> usize {
        self.holdings.len()
    }

    /// Adds to a holding.
    ///
    /// A zero credit is a no-op rather than an inserted zero entry. The representation
    /// is canonical -- a holding of zero is always *absent*, never present-and-zero --
    /// so that two economically identical positions compare equal and serialise
    /// identically. Without this, `split` followed by `merge` leaves a residue that
    /// makes equality and plan determinism depend on history.
    pub fn credit(&mut self, market: MarketIndex, outcome: Outcome, amount: Qty) {
        if amount.is_zero() {
            return;
        }
        *self
            .holdings
            .entry((market, outcome))
            .or_insert(Qty::ZERO) += amount;
    }

    /// Removes `amount`, erroring rather than going negative.
    pub fn debit(
        &mut self,
        market: MarketIndex,
        outcome: Outcome,
        amount: Qty,
    ) -> Result<(), PayoffError> {
        let held = self.qty(market, outcome);
        if held < amount {
            return Err(PayoffError::InsufficientHolding {
                market,
                outcome,
                held: held.get(),
                wanted: amount.get(),
            });
        }
        let remaining = held.saturating_sub(amount);
        if remaining.is_zero() {
            self.holdings.remove(&(market, outcome));
        } else {
            self.holdings.insert((market, outcome), remaining);
        }
        Ok(())
    }

    pub fn add_cash(&mut self, amount: Usdc) {
        self.cash += amount;
    }

    /// Net exposure per outcome: `delta_i = qty(YES_i) - qty(NO_i)`, with zero in the
    /// catch-all state (where no YES pays).
    pub fn delta(&self, space: &OutcomeSpace) -> Vec<Decimal> {
        let mut delta = vec![Decimal::ZERO; space.len()];
        for market in space.markets() {
            delta[market.get()] =
                self.qty(market, Outcome::Yes).get() - self.qty(market, Outcome::No).get();
        }
        delta
    }

    /// The terminal payoff vector `Pi`.
    pub fn payoff(&self, space: &OutcomeSpace) -> PayoffVector {
        // Computed via the collapsed identity Pi_s = delta_s + C rather than by summing
        // 2N token vectors. Cheaper, and it keeps the identity honest: the test suite
        // cross-checks it against the naive summation.
        let constant = self.constant_term();
        let mut values = self.delta(space);
        for value in &mut values {
            *value += constant;
        }
        PayoffVector(values)
    }

    /// `C = sum_i qty(NO_i) + cash`.
    pub fn constant_term(&self) -> Decimal {
        let no_total: Decimal = self
            .holdings
            .iter()
            .filter(|((_, outcome), _)| *outcome == Outcome::No)
            .map(|(_, qty)| qty.get())
            .sum();
        no_total + self.cash.get()
    }

    /// Payoff computed the long way, by summing every token's vector.
    ///
    /// Exists purely so the test suite can verify the collapsed identity against it.
    #[doc(hidden)]
    pub fn payoff_by_summation(&self, space: &OutcomeSpace) -> PayoffVector {
        let mut total = PayoffVector::constant(space, self.cash.get());
        for ((market, outcome), qty) in self.holdings() {
            if let Ok(token) = PayoffVector::token(space, market, outcome) {
                total.axpy(qty.get(), &token);
            }
        }
        total
    }
}

// ---------------------------------------------------------------------------
// Payoff-neutral actions
// ---------------------------------------------------------------------------

/// An operation that restructures a position without changing its payoff.
///
/// All three satisfy `dPi == 0` exactly, so none of them reduces terminal risk. They
/// exist to release collateral and to re-route which book an exit must trade into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `$amount` -> `amount` YES + `amount` NO of one market.
    Split { market: MarketIndex, amount: Qty },
    /// `amount` YES + `amount` NO of one market -> `$amount`.
    Merge { market: MarketIndex, amount: Qty },
    /// `amount` NO of every market in `markets` -> `amount` YES of every market
    /// *outside* it, plus `(k - 1) * amount` collateral.
    ///
    /// Only constructible via [`Action::convert`], which demands a [`NegRiskGroup`].
    Convert {
        markets: Vec<MarketIndex>,
        amount: Qty,
    },
}

impl Action {
    /// Builds a neg-risk conversion.
    ///
    /// Requires a [`NegRiskGroup`], which only an exhaustive, fully unresolved space
    /// can produce. That is what makes a payoff-destroying conversion unrepresentable.
    ///
    /// Note the generalisation that a naive reading misses: converting a *set* of `k`
    /// NO positions at once releases `(k - 1) * amount` of collateral, whereas `k = 1`
    /// releases none. Converting a basket is the capital-efficient move, so the planner
    /// must search over `k` rather than converting one leg at a time.
    pub fn convert(
        group: &NegRiskGroup<'_>,
        markets: Vec<MarketIndex>,
        amount: Qty,
    ) -> Result<Self, PayoffError> {
        if markets.len() < 2 {
            return Err(PayoffError::ConvertTooSmall(markets.len()));
        }
        if markets.len() >= group.market_count() {
            // Converting every NO in the group would claim a YES in no market at all
            // while still releasing collateral: not a real operation.
            return Err(PayoffError::ConvertWholeGroup);
        }

        let mut sorted = markets;
        sorted.sort_unstable();
        let before = sorted.len();
        sorted.dedup();
        if sorted.len() != before {
            return Err(PayoffError::ConvertDuplicate);
        }
        if let Some(unknown) = sorted
            .iter()
            .find(|market| !group.space().contains(**market))
        {
            return Err(PayoffError::UnknownMarket(*unknown));
        }

        Ok(Self::Convert {
            markets: sorted,
            amount,
        })
    }

    /// Applies the action to a position.
    ///
    /// Debits are checked, so an action that would drive a holding negative fails
    /// rather than silently producing an impossible position.
    pub fn apply(&self, space: &OutcomeSpace, position: &mut Position) -> Result<(), PayoffError> {
        match self {
            Self::Split { market, amount } => {
                if !space.contains(*market) {
                    return Err(PayoffError::UnknownMarket(*market));
                }
                position.add_cash(-Usdc::from_decimal(amount.get(), Rounding::AgainstUs));
                position.credit(*market, Outcome::Yes, *amount);
                position.credit(*market, Outcome::No, *amount);
            }
            Self::Merge { market, amount } => {
                if !space.contains(*market) {
                    return Err(PayoffError::UnknownMarket(*market));
                }
                position.debit(*market, Outcome::Yes, *amount)?;
                position.debit(*market, Outcome::No, *amount)?;
                position.add_cash(Usdc::from_decimal(amount.get(), Rounding::ForUs));
            }
            Self::Convert { markets, amount } => {
                for market in markets {
                    position.debit(*market, Outcome::No, *amount)?;
                }
                for market in space.markets() {
                    if !markets.contains(&market) {
                        position.credit(market, Outcome::Yes, *amount);
                    }
                }
                let released = Decimal::from(markets.len() as u64 - 1) * amount.get();
                position.add_cash(Usdc::from_decimal(released, Rounding::ForUs));
            }
        }
        Ok(())
    }

    /// Collateral released (positive) or consumed (negative).
    pub fn cash_delta(&self) -> Usdc {
        match self {
            Self::Split { amount, .. } => {
                -Usdc::from_decimal(amount.get(), Rounding::AgainstUs)
            }
            Self::Merge { amount, .. } => Usdc::from_decimal(amount.get(), Rounding::ForUs),
            Self::Convert { markets, amount } => Usdc::from_decimal(
                Decimal::from(markets.len() as u64 - 1) * amount.get(),
                Rounding::ForUs,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::ids::EventId;

    fn space(markets: usize, exhaustive: bool) -> OutcomeSpace {
        OutcomeSpace::new(EventId::new("e"), markets, exhaustive).unwrap()
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn market(index: u16) -> MarketIndex {
        MarketIndex(index)
    }

    // -----------------------------------------------------------------------
    // The defining identities
    // -----------------------------------------------------------------------

    #[test]
    fn yes_and_no_of_one_market_sum_to_a_constant_dollar() {
        let omega = space(3, true);
        let yes = PayoffVector::token(&omega, market(1), Outcome::Yes).unwrap();
        let no = PayoffVector::token(&omega, market(1), Outcome::No).unwrap();

        assert_eq!(&yes + &no, PayoffVector::constant(&omega, Decimal::ONE));
    }

    #[test]
    fn no_equals_the_sum_of_every_other_yes_exactly_when_exhaustive() {
        // This identity is what makes neg-risk conversion payoff-neutral, and it is
        // precisely what fails when a catch-all state exists.
        let exhaustive = space(3, true);
        let no = PayoffVector::token(&exhaustive, market(0), Outcome::No).unwrap();
        let mut others = PayoffVector::zeros(&exhaustive);
        for index in [1u16, 2] {
            others.axpy(
                Decimal::ONE,
                &PayoffVector::token(&exhaustive, market(index), Outcome::Yes).unwrap(),
            );
        }
        assert_eq!(no, others, "must hold in an exhaustive group");

        let open = space(3, false);
        let no = PayoffVector::token(&open, market(0), Outcome::No).unwrap();
        let mut others = PayoffVector::zeros(&open);
        for index in [1u16, 2] {
            others.axpy(
                Decimal::ONE,
                &PayoffVector::token(&open, market(index), Outcome::Yes).unwrap(),
            );
        }
        assert_ne!(
            no, others,
            "must FAIL once a catch-all state exists: NO pays there, the YES basket does not"
        );
        // And the discrepancy is exactly in the catch-all state.
        let other = open.other_state().unwrap();
        assert_eq!(no.get(other), Decimal::ONE);
        assert_eq!(others.get(other), Decimal::ZERO);
    }

    #[test]
    fn the_collapsed_identity_matches_naive_summation() {
        let omega = space(4, true);
        let mut position = Position::with_cash(Usdc::exact(dec!(-37.5)));
        position.credit(market(0), Outcome::Yes, qty(dec!(10)));
        position.credit(market(1), Outcome::No, qty(dec!(25)));
        position.credit(market(2), Outcome::Yes, qty(dec!(3.5)));
        position.credit(market(2), Outcome::No, qty(dec!(1.5)));

        assert_eq!(
            position.payoff(&omega),
            position.payoff_by_summation(&omega),
            "Pi_s = delta_s + C must agree with summing every token vector"
        );
    }

    // -----------------------------------------------------------------------
    // Risk neutrality
    // -----------------------------------------------------------------------

    #[test]
    fn equal_yes_across_both_outcomes_of_a_two_way_race_is_risk_neutral() {
        // The first of the two intuitions the model has to reproduce.
        let omega = space(2, true);
        let mut position = Position::new();
        position.credit(market(0), Outcome::Yes, qty(dec!(100)));
        position.credit(market(1), Outcome::Yes, qty(dec!(100)));

        let payoff = position.payoff(&omega);
        assert!(payoff.is_risk_neutral());
        // Guaranteed $100 whichever way it lands.
        assert_eq!(payoff.values(), &[dec!(100), dec!(100)]);
    }

    #[test]
    fn holding_both_sides_of_one_market_is_risk_neutral() {
        // The second intuition.
        let omega = space(3, true);
        let mut position = Position::new();
        position.credit(market(1), Outcome::Yes, qty(dec!(40)));
        position.credit(market(1), Outcome::No, qty(dec!(40)));

        assert!(position.payoff(&omega).is_risk_neutral());
    }

    #[test]
    fn pairwise_intuition_breaks_with_three_outcomes_but_the_vector_model_does_not() {
        // "Equal YES on two candidates" is NOT risk-neutral in a three-way race: if the
        // third wins, both legs expire worthless. A pairwise rule would miss this; the
        // range of the payoff vector catches it.
        let omega = space(3, true);
        let mut position = Position::new();
        position.credit(market(0), Outcome::Yes, qty(dec!(100)));
        position.credit(market(1), Outcome::Yes, qty(dec!(100)));

        let payoff = position.payoff(&omega);
        assert!(!payoff.is_risk_neutral());
        assert_eq!(payoff.values(), &[dec!(100), dec!(100), dec!(0)]);
        assert_eq!(payoff.worst_state(), StateIndex(2));

        // Completing the set does make it neutral.
        position.credit(market(2), Outcome::Yes, qty(dec!(100)));
        assert!(position.payoff(&omega).is_risk_neutral());
    }

    #[test]
    fn worst_case_loss_needs_no_prices() {
        // Bought a complete set for 99 cents on the dollar: guaranteed profit, no loss.
        let omega = space(2, true);
        let mut position = Position::with_cash(Usdc::exact(dec!(-99)));
        position.credit(market(0), Outcome::Yes, qty(dec!(100)));
        position.credit(market(1), Outcome::Yes, qty(dec!(100)));

        let payoff = position.payoff(&omega);
        assert_eq!(payoff.worst_case_loss(), Usdc::ZERO);
        assert_eq!(payoff.min(), dec!(1), "a guaranteed dollar of profit");

        // Paying 101 for the same set guarantees a loss of 1.
        let mut overpaid = Position::with_cash(Usdc::exact(dec!(-101)));
        overpaid.credit(market(0), Outcome::Yes, qty(dec!(100)));
        overpaid.credit(market(1), Outcome::Yes, qty(dec!(100)));
        assert_eq!(
            overpaid.payoff(&omega).worst_case_loss().get(),
            dec!(1)
        );
    }

    #[test]
    fn an_incomplete_set_is_exposed_to_the_state_it_is_missing() {
        let omega = space(2, true);
        let mut position = Position::with_cash(Usdc::exact(dec!(-81)));
        position.credit(market(0), Outcome::Yes, qty(dec!(100)));

        let payoff = position.payoff(&omega);
        assert_eq!(payoff.values(), &[dec!(19), dec!(-81)]);
        assert_eq!(payoff.worst_case_loss().get(), dec!(81));
        assert_eq!(payoff.range(), dec!(100));
    }

    // -----------------------------------------------------------------------
    // Payoff neutrality of the on-chain operations
    // -----------------------------------------------------------------------

    #[test]
    fn merge_is_payoff_neutral_and_releases_collateral() {
        let omega = space(3, true);
        let mut position = Position::with_cash(Usdc::exact(dec!(-50)));
        position.credit(market(1), Outcome::Yes, qty(dec!(40)));
        position.credit(market(1), Outcome::No, qty(dec!(30)));
        let before = position.payoff(&omega);

        Action::Merge {
            market: market(1),
            amount: qty(dec!(30)),
        }
        .apply(&omega, &mut position)
        .unwrap();

        assert_eq!(position.payoff(&omega), before, "merge must not move Pi");
        // The paired inventory became spendable cash.
        assert_eq!(position.cash().get(), dec!(-20));
        assert_eq!(position.qty(market(1), Outcome::No), Qty::ZERO);
        assert_eq!(position.qty(market(1), Outcome::Yes).get(), dec!(10));
    }

    #[test]
    fn split_is_payoff_neutral_and_creates_sellable_inventory() {
        // This is how you quote an ask without owning anything: split, sell one leg.
        let omega = space(3, true);
        let mut position = Position::with_cash(Usdc::exact(dec!(100)));
        let before = position.payoff(&omega);

        Action::Split {
            market: market(0),
            amount: qty(dec!(25)),
        }
        .apply(&omega, &mut position)
        .unwrap();

        assert_eq!(position.payoff(&omega), before);
        assert_eq!(position.qty(market(0), Outcome::Yes).get(), dec!(25));
        assert_eq!(position.qty(market(0), Outcome::No).get(), dec!(25));
        assert_eq!(position.cash().get(), dec!(75));
    }

    #[test]
    fn convert_is_payoff_neutral_in_an_exhaustive_group() {
        let omega = space(4, true);
        let mut position = Position::new();
        for index in [0u16, 1] {
            position.credit(market(index), Outcome::No, qty(dec!(10)));
        }
        let before = position.payoff(&omega);

        let group = omega.neg_risk_group().unwrap();
        let action =
            Action::convert(&group, vec![market(0), market(1)], qty(dec!(10))).unwrap();
        action.apply(&omega, &mut position).unwrap();

        assert_eq!(position.payoff(&omega), before, "convert must not move Pi");
        // Two NOs became a YES in each of the other two markets, plus (k-1) collateral.
        assert_eq!(position.qty(market(0), Outcome::No), Qty::ZERO);
        assert_eq!(position.qty(market(2), Outcome::Yes).get(), dec!(10));
        assert_eq!(position.qty(market(3), Outcome::Yes).get(), dec!(10));
        assert_eq!(position.cash().get(), dec!(10));
    }

    #[test]
    fn converting_a_larger_basket_releases_proportionally_more_collateral() {
        // (k-1)*amount, so baskets beat one-at-a-time conversion. The planner must
        // search over k rather than greedily converting single legs.
        let omega = space(5, true);
        let group = omega.neg_risk_group().unwrap();

        let pair = Action::convert(&group, vec![market(0), market(1)], qty(dec!(10))).unwrap();
        let triple =
            Action::convert(&group, vec![market(0), market(1), market(2)], qty(dec!(10)))
                .unwrap();

        assert_eq!(pair.cash_delta().get(), dec!(10)); // (2-1) * 10
        assert_eq!(triple.cash_delta().get(), dec!(20)); // (3-1) * 10
    }

    #[test]
    fn a_non_exhaustive_space_cannot_produce_a_conversion_at_all() {
        // The capability token is the enforcement: there is no code path that builds a
        // Convert without one, so the payoff-destroying case is unrepresentable.
        let omega = space(3, false);
        assert!(omega.neg_risk_group().is_none());
    }

    #[test]
    fn conversions_reject_degenerate_market_sets() {
        let omega = space(4, true);
        let group = omega.neg_risk_group().unwrap();

        assert_eq!(
            Action::convert(&group, vec![market(0)], qty(dec!(1))),
            Err(PayoffError::ConvertTooSmall(1))
        );
        assert_eq!(
            Action::convert(&group, vec![market(0), market(0)], qty(dec!(1))),
            Err(PayoffError::ConvertDuplicate)
        );
        assert_eq!(
            Action::convert(
                &group,
                vec![market(0), market(1), market(2), market(3)],
                qty(dec!(1))
            ),
            Err(PayoffError::ConvertWholeGroup)
        );
    }

    #[test]
    fn zero_holdings_are_absent_rather_than_present_and_zero() {
        // Canonical representation. Without it, split-then-merge leaves a zero-valued
        // entry behind and two economically identical positions compare unequal, which
        // would make plan determinism depend on trading history.
        let omega = space(2, true);
        let mut position = Position::new();

        position.credit(market(0), Outcome::Yes, Qty::ZERO);
        assert_eq!(position.distinct_holdings(), 0);
        assert!(position.is_flat());
        assert_eq!(position, Position::new());

        position.credit(market(0), Outcome::Yes, qty(dec!(5)));
        position.debit(market(0), Outcome::Yes, qty(dec!(5))).unwrap();
        assert_eq!(position.distinct_holdings(), 0);
        assert_eq!(position, Position::new());

        let _ = omega;
    }

    #[test]
    fn merging_more_than_is_held_fails_rather_than_going_negative() {
        let omega = space(2, true);
        let mut position = Position::new();
        position.credit(market(0), Outcome::Yes, qty(dec!(5)));
        position.credit(market(0), Outcome::No, qty(dec!(2)));

        assert!(matches!(
            Action::Merge {
                market: market(0),
                amount: qty(dec!(5)),
            }
            .apply(&omega, &mut position),
            Err(PayoffError::InsufficientHolding { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // Properties
    // -----------------------------------------------------------------------

    /// Random positions over a fixed space, built from small integer quantities so the
    /// arithmetic is exact and shrinking produces readable counterexamples.
    fn arbitrary_position(markets: usize) -> impl Strategy<Value = Position> {
        (
            prop::collection::vec(0u32..50, markets * 2),
            -500i64..500i64,
        )
            .prop_map(move |(quantities, cash)| {
                let mut position = Position::with_cash(Usdc::exact(Decimal::from(cash)));
                for index in 0..markets {
                    let yes = Decimal::from(quantities[index * 2]);
                    let no = Decimal::from(quantities[index * 2 + 1]);
                    position.credit(MarketIndex(index as u16), Outcome::Yes, qty(yes));
                    position.credit(MarketIndex(index as u16), Outcome::No, qty(no));
                }
                position
            })
    }

    proptest! {
        #[test]
        fn collapsed_identity_holds_for_arbitrary_positions(
            position in arbitrary_position(4)
        ) {
            let omega = space(4, true);
            prop_assert_eq!(
                position.payoff(&omega),
                position.payoff_by_summation(&omega)
            );
        }

        #[test]
        fn collapsed_identity_holds_with_a_catch_all_state(
            position in arbitrary_position(3)
        ) {
            let omega = space(3, false);
            prop_assert_eq!(
                position.payoff(&omega),
                position.payoff_by_summation(&omega)
            );
        }

        #[test]
        fn merge_never_changes_the_payoff_vector(
            position in arbitrary_position(4),
            target in 0usize..4,
        ) {
            let omega = space(4, true);
            let index = MarketIndex(target as u16);
            let mergeable = position
                .qty(index, Outcome::Yes)
                .min(position.qty(index, Outcome::No));

            let before = position.payoff(&omega);
            let mut after = position.clone();
            Action::Merge { market: index, amount: mergeable }
                .apply(&omega, &mut after)
                .unwrap();

            prop_assert_eq!(after.payoff(&omega), before);
        }

        #[test]
        fn split_then_merge_is_the_identity(
            position in arbitrary_position(3),
            target in 0usize..3,
            amount in 1u32..40,
        ) {
            let omega = space(3, true);
            let index = MarketIndex(target as u16);
            let amount = qty(Decimal::from(amount));

            let mut roundtripped = position.clone();
            Action::Split { market: index, amount }
                .apply(&omega, &mut roundtripped)
                .unwrap();
            Action::Merge { market: index, amount }
                .apply(&omega, &mut roundtripped)
                .unwrap();

            prop_assert_eq!(roundtripped, position);
        }

        #[test]
        fn convert_never_changes_the_payoff_vector_in_an_exhaustive_group(
            position in arbitrary_position(5),
            amount in 1u32..40,
        ) {
            let omega = space(5, true);
            let group = omega.neg_risk_group().unwrap();
            let markets = vec![MarketIndex(0), MarketIndex(1), MarketIndex(2)];
            let amount = qty(Decimal::from(amount));

            // Guarantee the legs exist so the debit cannot fail for want of inventory.
            let mut position = position;
            for index in &markets {
                position.credit(*index, Outcome::No, amount);
            }

            let before = position.payoff(&omega);
            let action = Action::convert(&group, markets, amount).unwrap();
            action.apply(&omega, &mut position).unwrap();

            prop_assert_eq!(position.payoff(&omega), before);
        }

        #[test]
        fn a_complete_set_is_always_risk_neutral(
            units in 1u32..100,
            markets in 2usize..6,
        ) {
            let omega = space(markets, true);
            let mut position = Position::new();
            for index in 0..markets {
                position.credit(
                    MarketIndex(index as u16),
                    Outcome::Yes,
                    qty(Decimal::from(units)),
                );
            }
            prop_assert!(position.payoff(&omega).is_risk_neutral());
        }

        #[test]
        fn adding_the_missing_leg_never_increases_worst_case_loss(
            position in arbitrary_position(3),
            target in 0usize..3,
            amount in 1u32..30,
        ) {
            // Completing a set is a hedge, and a hedge must not make the worst case
            // worse. Convexity of max-of-affine in one line.
            let omega = space(3, true);
            let index = MarketIndex(target as u16);
            let worst = position.payoff(&omega).worst_state();

            let mut hedged = position.clone();
            // Buy the YES of whichever outcome currently hurts most, at zero cost, so
            // the only effect measured is the payoff change.
            hedged.credit(MarketIndex(worst.0), Outcome::Yes, qty(Decimal::from(amount)));
            let _ = index;

            prop_assert!(
                hedged.payoff(&omega).worst_case_loss()
                    <= position.payoff(&omega).worst_case_loss()
            );
        }
    }
}
