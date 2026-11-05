//! The resolution state space.
//!
//! An event's outcomes form a set of states `Omega`, exactly one of which will occur.
//! Every token is a 0/1 payoff over that set, which is what makes the whole risk model
//! exact rather than estimated: `Omega` is small and fully enumerable, so the P&L
//! distribution can be computed outright with no Monte Carlo and no Gaussian
//! approximation.
//!
//! # Exhaustiveness
//!
//! Whether the listed outcomes *cover* every possibility is the hinge of the model:
//!
//! * exhaustive -> `Omega = {market 0 wins, ..., market N-1 wins}`, and the identity
//!   `NO_i == sum_{j != i} YES_j` holds;
//! * not exhaustive -> `Omega` gains a catch-all state in which every YES pays 0 and
//!   every NO pays 1, and that identity **fails**.
//!
//! Neg-risk conversion is payoff-neutral under the first and payoff-*destroying* under
//! the second. Rather than guard that with a runtime `if`, the capability to build a
//! conversion is gated behind [`NegRiskGroup`], which can only be obtained from a space
//! that is exhaustive and fully unresolved. An unsafe conversion is therefore
//! unrepresentable rather than merely checked.
//!
//! Exhaustiveness is read from Gamma's `negRisk` flag. It is never inferred from
//! prices: prices sum to one on an efficient book of a *non*-exhaustive event too, so
//! inference would be a correctness bug waiting for an unusual market.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::ids::{EventId, MarketIndex, StateIndex};

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum SpaceError {
    #[error("an outcome space needs at least one market")]
    Empty,
    #[error("market index {0:?} is outside this space")]
    UnknownMarket(MarketIndex),
    #[error("market index {0:?} has already resolved")]
    AlreadyResolved(MarketIndex),
}

/// How a market finally settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MarketResolution {
    Yes,
    No,
    /// UMA voided the market: positions are refunded rather than paid out.
    ///
    /// A distinct variant because a void does not fit the `e_i` basis at all -- it is
    /// not "YES lost", it is "this coordinate no longer exists". It forces a full
    /// rebuild of the space rather than an update within it.
    Voided,
    /// The market has stopped trading but we do not yet know which way it settled.
    ///
    /// Its own variant rather than a guess, because guessing `No` here would silently
    /// mark a winning position worthless, and guessing `Yes` would invent a payout.
    /// What it establishes immediately -- and what matters for safety -- is that the
    /// group is no longer a clean partition, so the conversion capability is withdrawn
    /// until the real outcome arrives from the CLOB.
    SettledUnknown,
}

impl MarketResolution {
    /// Whether the final payout is known. `false` means downstream code must not treat
    /// this coordinate's payoff as determined.
    pub fn is_known(self) -> bool {
        !matches!(self, Self::SettledUnknown)
    }
}

/// The enumerable resolution state space for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeSpace {
    event: EventId,
    market_count: usize,
    exhaustive: bool,
    resolved: BTreeMap<MarketIndex, MarketResolution>,
}

impl OutcomeSpace {
    /// Builds a space over `market_count` markets.
    ///
    /// `exhaustive` must come from the venue's neg-risk flag.
    pub fn new(
        event: EventId,
        market_count: usize,
        exhaustive: bool,
    ) -> Result<Self, SpaceError> {
        if market_count == 0 {
            return Err(SpaceError::Empty);
        }
        Ok(Self {
            event,
            market_count,
            exhaustive,
            resolved: BTreeMap::new(),
        })
    }

    pub fn event(&self) -> &EventId {
        &self.event
    }

    pub fn market_count(&self) -> usize {
        self.market_count
    }

    /// `|Omega|`: one state per market, plus a catch-all when not exhaustive.
    pub fn len(&self) -> usize {
        self.market_count + usize::from(!self.exhaustive)
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn is_exhaustive(&self) -> bool {
        self.exhaustive
    }

    /// The catch-all state, present only when the listed outcomes are not exhaustive.
    pub fn other_state(&self) -> Option<StateIndex> {
        (!self.exhaustive).then_some(StateIndex(self.market_count as u16))
    }

    pub fn states(&self) -> impl Iterator<Item = StateIndex> {
        (0..self.len()).map(|index| StateIndex(index as u16))
    }

    pub fn markets(&self) -> impl Iterator<Item = MarketIndex> {
        (0..self.market_count).map(|index| MarketIndex(index as u16))
    }

    pub fn contains(&self, market: MarketIndex) -> bool {
        market.get() < self.market_count
    }

    /// The state in which `market` is the winner.
    pub fn state_of(&self, market: MarketIndex) -> Option<StateIndex> {
        self.contains(market).then_some(StateIndex(market.0))
    }

    pub fn resolution(&self, market: MarketIndex) -> Option<MarketResolution> {
        self.resolved.get(&market).copied()
    }

    pub fn is_fully_unresolved(&self) -> bool {
        self.resolved.is_empty()
    }

    pub fn resolved_markets(&self) -> impl Iterator<Item = (MarketIndex, MarketResolution)> + '_ {
        self.resolved.iter().map(|(index, res)| (*index, *res))
    }

    /// Records that a market has settled.
    ///
    /// This is deliberately one-way and irreversible. It also silently removes the
    /// ability to build a [`NegRiskGroup`], because a partially resolved group is no
    /// longer a clean partition: the remaining YES tokens no longer sum to one.
    pub fn record_resolution(
        &mut self,
        market: MarketIndex,
        resolution: MarketResolution,
    ) -> Result<(), SpaceError> {
        if !self.contains(market) {
            return Err(SpaceError::UnknownMarket(market));
        }
        if self.resolved.contains_key(&market) {
            return Err(SpaceError::AlreadyResolved(market));
        }
        self.resolved.insert(market, resolution);
        Ok(())
    }

    /// The capability token required to construct a neg-risk conversion.
    ///
    /// `Some` only when the space is exhaustive **and** nothing has resolved. Those are
    /// exactly the conditions under which `NO_i == sum_{j != i} YES_j`, which is what
    /// makes a conversion payoff-neutral. Since
    /// [`Action::convert`](crate::payoff::Action::convert) cannot be called without
    /// one, there is no path to an unsafe conversion.
    pub fn neg_risk_group(&self) -> Option<NegRiskGroup<'_>> {
        (self.exhaustive && self.resolved.is_empty()).then_some(NegRiskGroup { space: self })
    }
}

/// Proof that an [`OutcomeSpace`] is an exhaustive, fully unresolved partition.
///
/// Carries a borrow of the space so it cannot outlive the conditions it attests to: a
/// resolution requires `&mut OutcomeSpace`, which the borrow checker will refuse while
/// this token is alive.
#[derive(Debug, Clone, Copy)]
pub struct NegRiskGroup<'a> {
    space: &'a OutcomeSpace,
}

impl<'a> NegRiskGroup<'a> {
    pub fn space(&self) -> &'a OutcomeSpace {
        self.space
    }

    pub fn market_count(&self) -> usize {
        self.space.market_count
    }

    pub fn markets(&self) -> impl Iterator<Item = MarketIndex> {
        self.space.markets()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(markets: usize, exhaustive: bool) -> OutcomeSpace {
        OutcomeSpace::new(EventId::new("test-event"), markets, exhaustive).unwrap()
    }

    #[test]
    fn an_exhaustive_space_has_one_state_per_market() {
        let omega = space(3, true);
        assert_eq!(omega.len(), 3);
        assert_eq!(omega.other_state(), None);
        assert_eq!(omega.states().count(), 3);
    }

    #[test]
    fn a_non_exhaustive_space_gains_a_catch_all_state() {
        let omega = space(3, false);
        assert_eq!(omega.len(), 4);
        assert_eq!(omega.other_state(), Some(StateIndex(3)));
    }

    #[test]
    fn a_market_maps_to_the_state_in_which_it_wins() {
        let omega = space(3, true);
        assert_eq!(omega.state_of(MarketIndex(1)), Some(StateIndex(1)));
        assert_eq!(omega.state_of(MarketIndex(9)), None);
    }

    #[test]
    fn the_neg_risk_capability_requires_exhaustiveness() {
        assert!(space(3, true).neg_risk_group().is_some());
        assert!(
            space(3, false).neg_risk_group().is_none(),
            "a non-exhaustive group must never yield the conversion capability"
        );
    }

    #[test]
    fn resolving_any_market_withdraws_the_neg_risk_capability() {
        // A partially resolved group is no longer a clean partition: the remaining YES
        // tokens no longer sum to one, so conversion stops being payoff-neutral.
        let mut omega = space(3, true);
        assert!(omega.neg_risk_group().is_some());

        omega
            .record_resolution(MarketIndex(0), MarketResolution::No)
            .unwrap();

        assert!(omega.neg_risk_group().is_none());
        assert!(!omega.is_fully_unresolved());
    }

    #[test]
    fn a_void_is_distinct_from_a_no_resolution() {
        // A void is not "YES lost"; it is "this coordinate no longer exists", and it
        // forces a rebuild rather than an in-place update.
        let mut omega = space(2, true);
        omega
            .record_resolution(MarketIndex(0), MarketResolution::Voided)
            .unwrap();

        assert_eq!(
            omega.resolution(MarketIndex(0)),
            Some(MarketResolution::Voided)
        );
        assert_ne!(
            omega.resolution(MarketIndex(0)),
            Some(MarketResolution::No)
        );
    }

    #[test]
    fn resolution_is_recorded_once_and_only_for_known_markets() {
        let mut omega = space(2, true);
        assert_eq!(
            omega.record_resolution(MarketIndex(7), MarketResolution::Yes),
            Err(SpaceError::UnknownMarket(MarketIndex(7)))
        );

        omega
            .record_resolution(MarketIndex(0), MarketResolution::Yes)
            .unwrap();
        assert_eq!(
            omega.record_resolution(MarketIndex(0), MarketResolution::No),
            Err(SpaceError::AlreadyResolved(MarketIndex(0)))
        );
    }

    #[test]
    fn an_empty_space_is_rejected() {
        assert_eq!(
            OutcomeSpace::new(EventId::new("e"), 0, true),
            Err(SpaceError::Empty)
        );
    }
}
