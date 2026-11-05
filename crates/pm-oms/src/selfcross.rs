//! Self-cross prevention.
//!
//! Polymarket has **no self-trade prevention**. Worse, it crosses more pairs than a
//! naive reading suggests: `BUY YES @ p` matches `BUY NO @ q` when `p + q >= 1`, by
//! minting a complete set out of both buyers' collateral. The risk-neutral opening
//! posture this strategy uses -- bids on both YES and NO -- is therefore exactly the
//! shape that can trade with itself, and pay `p + q - 1` per share for the privilege.
//!
//! Prevention is entirely our responsibility, and it works by mapping every one of our
//! orders onto the YES price axis (see [`pm_core::synthetic`]). There, all three cross
//! kinds collapse into a single `bid >= ask` comparison.
//!
//! # Two non-obvious requirements
//!
//! **Orders we have merely *asked* to cancel still count.** A cancel can be refused,
//! lost, or simply slower than the replacement. The sequence
//! `cancel BUY YES @ 0.60` then `place BUY NO @ 0.41` looks safe if the cancelled order
//! is dropped from the book, but `0.60 + 0.41 = 1.01` and the engine will mint if the
//! cancel has not landed. Only a *terminal* transition removes an order from here.
//!
//! **Equality crosses, so quotes need a guard.** `p + q == 1` matches. A tick-size
//! change, or a rounding difference between our `Decimal` and the venue's integer
//! representation, can turn a merely-touching pair into a match -- so the gate requires
//! at least one tick of clearance rather than strict inequality.

use std::collections::BTreeMap;

use pm_core::{
    ClientOrderId, ConditionId, CrossKind, Outcome, Price, Side, Synthetic, SyntheticSide,
    to_synthetic,
};
use rust_decimal::Decimal;

/// A would-be self-trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The resting order that would be matched.
    pub against: ClientOrderId,
    pub kind: CrossKind,
    /// Both prices on the YES axis.
    pub our_bid: Price,
    pub our_ask: Price,
}

impl Conflict {
    /// Per-share loss if the cross executed.
    ///
    /// For a mint this is real money: we would buy a complete set worth exactly $1 for
    /// `bid + ask_complement`, i.e. pay `bid - ask` per share more than it is worth.
    pub fn loss_per_share(&self) -> Decimal {
        (self.our_bid.get() - self.our_ask.get()).max(Decimal::ZERO)
    }
}

/// Our own live orders in one market, normalised onto the YES price axis.
#[derive(Debug, Clone, Default)]
struct Levels {
    /// Keyed by `(price, cloid)` so the extremes are O(1) and iteration is
    /// deterministic -- never a `HashMap`.
    bids: BTreeMap<(Price, ClientOrderId), Entry>,
    asks: BTreeMap<(Price, ClientOrderId), Entry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    outcome: Outcome,
    side: Side,
}

/// Every non-terminal order we have, indexed per market on the YES axis.
#[derive(Debug, Default)]
pub struct SelfCrossBook {
    per_condition: BTreeMap<ConditionId, Levels>,
    /// Reverse index so removal does not need the caller to remember the price.
    located: BTreeMap<ClientOrderId, (ConditionId, Synthetic)>,
}

impl SelfCrossBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.located.len()
    }

    pub fn is_empty(&self) -> bool {
        self.located.is_empty()
    }

    pub fn contains(&self, cloid: ClientOrderId) -> bool {
        self.located.contains_key(&cloid)
    }

    /// Whether adding this order would cross one of ours.
    ///
    /// `guard` is the minimum clearance required on the YES axis, in price units. Pass
    /// at least one tick: equality crosses, and rounding can close a zero gap.
    pub fn would_cross(
        &self,
        condition: &ConditionId,
        outcome: Outcome,
        side: Side,
        price: Price,
        guard: Decimal,
    ) -> Option<Conflict> {
        let synthetic = to_synthetic(outcome, side, price);
        let levels = self.per_condition.get(condition)?;

        match synthetic.side {
            // We would be bidding: conflict with our best (lowest) ask.
            SyntheticSide::Bid => {
                let ((ask_price, cloid), entry) = levels.asks.first_key_value()?;
                (synthetic.yes_price.get() + guard >= ask_price.get()).then(|| Conflict {
                    against: *cloid,
                    kind: pm_core::synthetic::classify_cross(
                        (outcome, side),
                        (entry.outcome, entry.side),
                    ),
                    our_bid: synthetic.yes_price,
                    our_ask: *ask_price,
                })
            }
            // We would be offering: conflict with our best (highest) bid.
            SyntheticSide::Ask => {
                let ((bid_price, cloid), entry) = levels.bids.last_key_value()?;
                (bid_price.get() + guard >= synthetic.yes_price.get()).then(|| Conflict {
                    against: *cloid,
                    kind: pm_core::synthetic::classify_cross(
                        (outcome, side),
                        (entry.outcome, entry.side),
                    ),
                    our_bid: *bid_price,
                    our_ask: synthetic.yes_price,
                })
            }
        }
    }

    /// Records an order. Called the moment it is intended, before it is even signed, so
    /// that two legs of one quote refresh cannot both pass the gate.
    pub fn insert(
        &mut self,
        cloid: ClientOrderId,
        condition: ConditionId,
        outcome: Outcome,
        side: Side,
        price: Price,
    ) {
        let synthetic = to_synthetic(outcome, side, price);
        let levels = self.per_condition.entry(condition.clone()).or_default();
        let entry = Entry { outcome, side };

        match synthetic.side {
            SyntheticSide::Bid => levels.bids.insert((synthetic.yes_price, cloid), entry),
            SyntheticSide::Ask => levels.asks.insert((synthetic.yes_price, cloid), entry),
        };
        self.located.insert(cloid, (condition, synthetic));
    }

    /// Removes an order.
    ///
    /// Must be called **only on a terminal transition**. Removing on a cancel *request*
    /// would open the window this type exists to close.
    pub fn remove(&mut self, cloid: ClientOrderId) {
        let Some((condition, synthetic)) = self.located.remove(&cloid) else {
            return;
        };
        let Some(levels) = self.per_condition.get_mut(&condition) else {
            return;
        };
        match synthetic.side {
            SyntheticSide::Bid => levels.bids.remove(&(synthetic.yes_price, cloid)),
            SyntheticSide::Ask => levels.asks.remove(&(synthetic.yes_price, cloid)),
        };
        if levels.bids.is_empty() && levels.asks.is_empty() {
            self.per_condition.remove(&condition);
        }
    }

    /// Our best bid and ask in a market, on the YES axis.
    pub fn touch(&self, condition: &ConditionId) -> (Option<Price>, Option<Price>) {
        let Some(levels) = self.per_condition.get(condition) else {
            return (None, None);
        };
        (
            levels.bids.last_key_value().map(|((price, _), _)| *price),
            levels.asks.first_key_value().map(|((price, _), _)| *price),
        )
    }

    /// Checks the whole book for an existing cross.
    ///
    /// Used as a post-condition after applying a planned set of changes: a quote plan
    /// can be safe order-by-order yet unsafe as a set, because under place-before-cancel
    /// the old and new quotes exist simultaneously.
    pub fn find_existing_cross(&self, guard: Decimal) -> Option<(ConditionId, Conflict)> {
        for (condition, levels) in &self.per_condition {
            let (Some(((bid, bid_cloid), bid_entry)), Some(((ask, _), ask_entry))) =
                (levels.bids.last_key_value(), levels.asks.first_key_value())
            else {
                continue;
            };
            if bid.get() + guard >= ask.get() {
                return Some((
                    condition.clone(),
                    Conflict {
                        against: *bid_cloid,
                        kind: pm_core::synthetic::classify_cross(
                            (bid_entry.outcome, bid_entry.side),
                            (ask_entry.outcome, ask_entry.side),
                        ),
                        our_bid: *bid,
                        our_ask: *ask,
                    },
                ));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use pm_core::Tick;
    use rust_decimal_macros::dec;

    use super::*;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn price(raw: Decimal) -> Price {
        Price::new(raw, tick()).unwrap()
    }

    fn cloid(counter: u64) -> ClientOrderId {
        ClientOrderId {
            process_nonce: 1,
            counter,
        }
    }

    fn condition() -> ConditionId {
        ConditionId::new("0xabc")
    }

    /// No clearance required: isolates the crossing logic from the guard.
    const NO_GUARD: Decimal = Decimal::ZERO;

    #[test]
    fn the_risk_neutral_opening_posture_is_allowed_when_bids_sum_below_one() {
        // Bids on both YES and NO is the strategy's fresh-start quote. It must be
        // permitted whenever the two bids leave a real spread.
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.79)),
        );

        // 0.79 + 0.17 = 0.96: a 4-tick spread in YES space.
        assert!(
            book.would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.17)),
                NO_GUARD
            )
            .is_none()
        );
    }

    #[test]
    fn the_mint_cross_is_caught_before_it_can_execute() {
        // The failure this type exists to prevent: two of our own bids summing above 1
        // cause the engine to mint a complete set against us.
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.62)),
        );

        let conflict = book
            .would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.39)),
                NO_GUARD,
            )
            .expect("0.62 + 0.39 = 1.01 must be refused");

        assert_eq!(conflict.kind, CrossKind::Mint);
        assert_eq!(conflict.against, cloid(1));
        // We would pay a cent per share to buy a dollar.
        assert_eq!(conflict.loss_per_share(), dec!(0.01));
    }

    #[test]
    fn exact_equality_crosses_which_is_why_a_guard_is_required() {
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.61)),
        );

        // 0.61 + 0.39 == 1.00 exactly: the engine matches.
        let conflict = book.would_cross(
            &condition(),
            Outcome::No,
            Side::Buy,
            price(dec!(0.39)),
            NO_GUARD,
        );
        assert!(conflict.is_some(), "equality must count as a cross");
        assert_eq!(conflict.unwrap().loss_per_share(), Decimal::ZERO);

        // One tick below is safe without a guard, but refused with one -- which is the
        // point: rounding or a tick change could otherwise close that gap.
        assert!(
            book.would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.38)),
                NO_GUARD
            )
            .is_none()
        );
        assert!(
            book.would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.38)),
                dec!(0.01)
            )
            .is_some(),
            "a one-tick guard must reject a merely-touching pair"
        );
    }

    #[test]
    fn the_merge_cross_between_two_sells_is_caught() {
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Sell,
            price(dec!(0.58)),
        );

        // SELL YES @ 0.58 + SELL NO @ 0.39 = 0.97 <= 1: the engine merges.
        let conflict = book
            .would_cross(
                &condition(),
                Outcome::No,
                Side::Sell,
                price(dec!(0.39)),
                NO_GUARD,
            )
            .expect("0.58 + 0.39 = 0.97 must be refused");
        assert_eq!(conflict.kind, CrossKind::Merge);
    }

    #[test]
    fn the_plain_cross_within_one_token_is_caught() {
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Sell,
            price(dec!(0.81)),
        );

        let conflict = book
            .would_cross(
                &condition(),
                Outcome::Yes,
                Side::Buy,
                price(dec!(0.82)),
                NO_GUARD,
            )
            .expect("buying above our own offer must be refused");
        assert_eq!(conflict.kind, CrossKind::Direct);
    }

    #[test]
    fn an_order_pending_cancellation_still_blocks_its_counterpart() {
        // The subtle one. A cancel can be refused or lost, so an order we have merely
        // *asked* to cancel can still match. Only a terminal transition removes it.
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.60)),
        );

        // We have requested a cancel -- but have NOT called remove, because the venue
        // has not confirmed it.
        assert!(
            book.would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.41)),
                NO_GUARD
            )
            .is_some(),
            "0.60 + 0.41 = 1.01 must still be refused while the cancel is in flight"
        );

        // Only once the venue confirms the order is gone does the counterpart become
        // placeable.
        book.remove(cloid(1));
        assert!(
            book.would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.41)),
                NO_GUARD
            )
            .is_none()
        );
    }

    #[test]
    fn markets_are_isolated_from_one_another() {
        // Crossing is per-condition: a bid in one candidate's market says nothing about
        // a bid in another's.
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.62)),
        );

        let other = ConditionId::new("0xdef");
        assert!(
            book.would_cross(&other, Outcome::No, Side::Buy, price(dec!(0.39)), NO_GUARD)
                .is_none()
        );
    }

    #[test]
    fn the_worst_of_several_orders_is_the_one_that_binds() {
        let mut book = SelfCrossBook::new();
        for (counter, raw) in [(1u64, dec!(0.50)), (2, dec!(0.62)), (3, dec!(0.55))] {
            book.insert(
                cloid(counter),
                condition(),
                Outcome::Yes,
                Side::Buy,
                price(raw),
            );
        }

        let conflict = book
            .would_cross(
                &condition(),
                Outcome::No,
                Side::Buy,
                price(dec!(0.39)),
                NO_GUARD,
            )
            .unwrap();
        assert_eq!(
            conflict.against,
            cloid(2),
            "the highest bid is what crosses first"
        );

        let (bid, ask) = book.touch(&condition());
        assert_eq!(bid, Some(price(dec!(0.62))));
        assert_eq!(ask, None);
    }

    #[test]
    fn removing_the_last_order_cleans_up_the_market_entry() {
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.62)),
        );
        assert_eq!(book.len(), 1);
        assert!(book.contains(cloid(1)));

        book.remove(cloid(1));

        assert!(book.is_empty());
        assert_eq!(book.touch(&condition()), (None, None));
        // Removing again is harmless.
        book.remove(cloid(1));
    }

    #[test]
    fn a_planned_end_state_can_be_checked_as_a_whole() {
        // A quote plan can be safe order-by-order yet unsafe as a set: under
        // place-before-cancel the old and new quotes are live simultaneously.
        let mut book = SelfCrossBook::new();
        book.insert(
            cloid(1),
            condition(),
            Outcome::No,
            Side::Buy,
            price(dec!(0.39)),
        );
        // Moving the YES bid from 0.58 to 0.62 is fine before (0.97) and a mint
        // after (1.01).
        book.insert(
            cloid(2),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.58)),
        );
        assert!(book.find_existing_cross(NO_GUARD).is_none());

        book.insert(
            cloid(3),
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.62)),
        );
        let (market, conflict) = book
            .find_existing_cross(NO_GUARD)
            .expect("the planned end state crosses even though each order looked safe");
        assert_eq!(market, condition());
        assert_eq!(conflict.kind, CrossKind::Mint);
    }
}
