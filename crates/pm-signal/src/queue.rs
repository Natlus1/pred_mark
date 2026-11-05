//! Queue position modelling.
//!
//! Our simulated orders are not actually in the venue's book, so their position in it
//! must be inferred. The honest framing: when our order becomes live we join *behind*
//! everything currently resting at our price, and we advance only as that size goes
//! away.
//!
//! # The attribution problem
//!
//! A price level shrinking is ambiguous. It could be a trade -- which consumes strictly
//! from the front, advancing us -- or a cancel, which could have come from anywhere in
//! the queue. We cannot see whose order left.
//!
//! This ambiguity is the single largest source of bias in any backtest, so it is made
//! **explicit and configurable** rather than buried in an arbitrary default:
//!
//! * [`CancelAttribution::AllAhead`] -- optimistic. Every cancel advances us for free.
//! * [`CancelAttribution::ProRata`] -- the default. Cancels are split by our current
//!   share of the queue, which is unbiased if cancels are uniformly distributed.
//! * [`CancelAttribution::AllBehind`] -- conservative. We advance only by trading.
//!   Typically costs a large fraction of fills, which is exactly what makes it a useful
//!   stress test.
//!
//! Trade volume is attributed separately and always consumes from the front, because
//! that part is not ambiguous: a trade at our price *must* have matched the orders
//! ahead of us first.

use pm_core::{Qty, Side};
use rust_decimal::Decimal;

/// How to attribute a level's shrinkage that was *not* explained by a trade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelAttribution {
    /// Every cancel came from ahead of us. Optimistic; inflates fill rates.
    AllAhead,
    /// Split by our share of the queue. Unbiased under uniform cancellation.
    #[default]
    ProRata,
    /// Every cancel came from behind us. Conservative; we advance only by trading.
    AllBehind,
}

/// Our inferred position in the queue at one price level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSlot {
    pub side: Side,
    pub price: Decimal,
    /// Size that was resting at our price when our order became live. We are behind
    /// all of it.
    pub ahead: Decimal,
    /// Our own unfilled size.
    pub ours: Decimal,
    /// Size that joined after us.
    pub behind: Decimal,
    /// Last observed total size at this level, to compute deltas.
    pub last_level_size: Decimal,
}

impl QueueSlot {
    /// Joins the back of the queue at `price`.
    ///
    /// `resting` is the level's size at the moment our order became live -- which is
    /// *after* the place latency, not when we decided to send it. The book moves in
    /// between, and that movement is real.
    pub fn joining(side: Side, price: Decimal, resting: Decimal, ours: Qty) -> Self {
        Self {
            side,
            price,
            ahead: resting.max(Decimal::ZERO),
            ours: ours.get(),
            behind: Decimal::ZERO,
            last_level_size: resting.max(Decimal::ZERO) + ours.get(),
        }
    }

    pub fn is_filled(&self) -> bool {
        self.ours <= Decimal::ZERO
    }

    /// Applies a new observed size for this level, given how much of the change is
    /// attributable to trading.
    ///
    /// Returns the quantity of ours that filled.
    pub fn apply_level_change(
        &mut self,
        new_level_size: Decimal,
        traded: Decimal,
        policy: CancelAttribution,
    ) -> Decimal {
        let delta = self.last_level_size - new_level_size;
        self.last_level_size = new_level_size;

        if delta <= Decimal::ZERO {
            // The level grew: new liquidity joins behind us.
            self.behind += -delta;
            return Decimal::ZERO;
        }

        let traded_here = delta.min(traded.max(Decimal::ZERO));
        let cancelled = delta - traded_here;

        let filled = self.consume_by_trading(traded_here);
        self.attribute_cancels(cancelled, policy);
        filled
    }

    /// Trading consumes strictly from the front. Unambiguous, so no policy applies.
    ///
    /// # Why this also decrements `last_level_size`
    ///
    /// Whatever a trade consumes has **left the level**, and the venue will shortly
    /// report the smaller level as a price change. Without this, that change arrives
    /// looking like an unexplained shrinkage, [`Self::apply_level_change`] attributes
    /// it to *cancels*, and we advance a second time for a single trade.
    ///
    /// That double-advance makes a simulator optimistic about queue position in exactly
    /// the way that inflates fill rates — which is the one number a paper soak exists to
    /// measure honestly.
    pub fn consume_by_trading(&mut self, mut volume: Decimal) -> Decimal {
        if volume <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let offered = volume;

        let eaten_ahead = volume.min(self.ahead);
        self.ahead -= eaten_ahead;
        volume -= eaten_ahead;

        let filled = volume.min(self.ours);
        self.ours -= filled;
        volume -= filled;

        let eaten_behind = volume.min(self.behind);
        self.behind -= eaten_behind;

        // Only what the level actually had to give; a print larger than the level
        // cannot remove size that was not there.
        let consumed = offered - (volume - eaten_behind);
        self.last_level_size = (self.last_level_size - consumed).max(Decimal::ZERO);
        filled
    }

    fn attribute_cancels(&mut self, cancelled: Decimal, policy: CancelAttribution) {
        if cancelled <= Decimal::ZERO {
            return;
        }
        match policy {
            CancelAttribution::AllAhead => {
                self.ahead -= cancelled.min(self.ahead);
            }
            CancelAttribution::AllBehind => {
                self.behind -= cancelled.min(self.behind);
            }
            CancelAttribution::ProRata => {
                let total = self.ahead + self.behind;
                if total <= Decimal::ZERO {
                    return;
                }
                let from_ahead = (cancelled * self.ahead / total).min(self.ahead);
                let from_behind = (cancelled * self.behind / total).min(self.behind);
                self.ahead -= from_ahead;
                self.behind -= from_behind;
            }
        }
    }

    /// Whether a trade printing at `price` must have consumed our order.
    ///
    /// If the market traded at a price strictly *better for the taker* than ours, every
    /// order at our price -- including ours -- was ahead of that print in priority and
    /// must have been filled first. This is the honest adverse-selection path: we get
    /// filled exactly when the market is running through our level.
    pub fn traded_through(&self, price: Decimal) -> bool {
        match self.side {
            // Our bid is hit by a seller. A print below our bid means ours went first.
            Side::Buy => price < self.price,
            // Our offer is lifted by a buyer. A print above ours means ours went first.
            Side::Sell => price > self.price,
        }
    }

    /// Fills everything remaining, as when traded through.
    ///
    /// Decrements `last_level_size` for the same reason [`Self::consume_by_trading`]
    /// does: our size has left the level, and the level change reporting that must not
    /// be read a second time as a cancel.
    pub fn fill_remaining(&mut self) -> Decimal {
        let filled = self.ours;
        self.ours = Decimal::ZERO;
        self.last_level_size = (self.last_level_size - filled).max(Decimal::ZERO);
        filled
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn slot(resting: Decimal, ours: Decimal) -> QueueSlot {
        QueueSlot::joining(Side::Buy, dec!(0.81), resting, Qty::new(ours).unwrap())
    }

    #[test]
    fn we_join_behind_everything_already_resting() {
        let slot = slot(dec!(1833), dec!(100));
        assert_eq!(slot.ahead, dec!(1833));
        assert_eq!(slot.ours, dec!(100));
        assert_eq!(slot.behind, Decimal::ZERO);
        assert!(!slot.is_filled());
    }

    #[test]
    fn trading_consumes_strictly_from_the_front() {
        let mut slot = slot(dec!(100), dec!(50));

        // Not enough volume to reach us.
        assert_eq!(slot.consume_by_trading(dec!(60)), Decimal::ZERO);
        assert_eq!(slot.ahead, dec!(40));
        assert_eq!(slot.ours, dec!(50));

        // Now it reaches us and fills 20.
        assert_eq!(slot.consume_by_trading(dec!(60)), dec!(20));
        assert_eq!(slot.ahead, Decimal::ZERO);
        assert_eq!(slot.ours, dec!(30));
    }

    #[test]
    fn a_trade_and_the_level_change_reporting_it_advance_us_only_once() {
        // The interaction neither side's tests covered. The venue reports a trade and
        // then reports the smaller level that trade produced; both arrive, and both
        // used to advance the queue. One trade, one advance.
        let mut slot = slot(dec!(100), dec!(50));
        assert_eq!(slot.last_level_size, dec!(150));

        // A 30-share print at our price, consumed from the front.
        assert_eq!(slot.consume_by_trading(dec!(30)), Decimal::ZERO);
        assert_eq!(slot.ahead, dec!(70));

        // The level change that *reports the same trade*: 150 -> 120. It explains
        // nothing new, so nothing more may be attributed to it.
        assert_eq!(
            slot.apply_level_change(dec!(120), Decimal::ZERO, CancelAttribution::ProRata),
            Decimal::ZERO
        );
        assert_eq!(
            slot.ahead,
            dec!(70),
            "the level change reporting a trade must not advance us a second time"
        );
        assert_eq!(slot.ours, dec!(50));
    }

    #[test]
    fn a_genuine_cancel_after_a_trade_is_still_attributed() {
        // The other half: the fix must not make us blind to real cancels. 150 -> 110
        // after a 30-share trade is 30 traded and 10 genuinely cancelled.
        let mut slot = slot(dec!(100), dec!(50));
        slot.consume_by_trading(dec!(30));
        assert_eq!(slot.ahead, dec!(70));

        slot.apply_level_change(dec!(110), Decimal::ZERO, CancelAttribution::AllAhead);
        assert_eq!(slot.ahead, dec!(60), "the extra 10 was a real cancel");
    }

    #[test]
    fn being_traded_through_does_not_leave_a_phantom_cancel_behind() {
        // `fill_remaining` removes our size from the level too, so the level change
        // that follows a through-print is fully explained.
        let mut slot = slot(dec!(100), dec!(50));
        assert_eq!(slot.fill_remaining(), dec!(50));
        assert_eq!(slot.last_level_size, dec!(100));
        assert!(slot.is_filled());
    }

    #[test]
    fn a_thick_queue_ahead_is_what_makes_a_small_order_unviable() {
        // The Michigan book: 1833 shares at the touch. A 100-share order needs the
        // whole queue ahead to trade before it sees a single fill.
        let mut slot = slot(dec!(1833), dec!(100));
        assert_eq!(slot.consume_by_trading(dec!(1000)), Decimal::ZERO);
        assert_eq!(slot.consume_by_trading(dec!(833)), Decimal::ZERO);
        assert_eq!(slot.consume_by_trading(dec!(40)), dec!(40));
    }

    #[test]
    fn new_liquidity_joins_behind_us() {
        let mut slot = slot(dec!(100), dec!(50));
        let filled = slot.apply_level_change(dec!(200), Decimal::ZERO, CancelAttribution::ProRata);

        assert_eq!(filled, Decimal::ZERO);
        assert_eq!(slot.behind, dec!(50), "the level grew by 50");
        assert_eq!(slot.ahead, dec!(100), "our position is unchanged");
    }

    #[test]
    fn cancel_attribution_changes_how_fast_we_advance() {
        // The same observed shrinkage under three policies. This spread is the honest
        // uncertainty in any backtest's fill rate.
        let shrink = |policy| {
            let mut slot = slot(dec!(100), dec!(50));
            slot.behind = dec!(100);
            slot.last_level_size = dec!(250);
            // The level drops by 50 with no trade: pure cancellation.
            slot.apply_level_change(dec!(200), Decimal::ZERO, policy);
            slot.ahead
        };

        assert_eq!(shrink(CancelAttribution::AllAhead), dec!(50), "we advance fully");
        assert_eq!(shrink(CancelAttribution::ProRata), dec!(75), "we advance by half");
        assert_eq!(
            shrink(CancelAttribution::AllBehind),
            dec!(100),
            "we do not advance at all"
        );
    }

    #[test]
    fn traded_volume_is_separated_from_cancellations() {
        let mut slot = slot(dec!(100), dec!(50));
        slot.behind = dec!(50);
        slot.last_level_size = dec!(200);

        // The level drops by 120, of which 100 was a trade print. Trading eats the
        // whole queue ahead and 0 of ours; the other 20 is cancellation.
        let filled = slot.apply_level_change(dec!(80), dec!(100), CancelAttribution::AllBehind);

        assert_eq!(filled, Decimal::ZERO);
        assert_eq!(slot.ahead, Decimal::ZERO, "trading cleared the front");
        assert_eq!(slot.ours, dec!(50));
        assert_eq!(slot.behind, dec!(30), "20 cancelled from behind");
    }

    #[test]
    fn trading_through_the_whole_level_fills_us() {
        let mut slot = slot(dec!(100), dec!(50));
        let filled = slot.apply_level_change(dec!(0), dec!(150), CancelAttribution::ProRata);

        assert_eq!(filled, dec!(50));
        assert!(slot.is_filled());
    }

    #[test]
    fn a_print_through_our_price_means_we_were_consumed_first() {
        // The honest adverse-selection path: we fill exactly when the market is running
        // through our level, which is when we least want to.
        let bid = slot(dec!(100), dec!(50));
        assert!(bid.traded_through(dec!(0.80)), "a sale below our bid");
        assert!(!bid.traded_through(dec!(0.81)), "a sale at our bid is queue-dependent");
        assert!(!bid.traded_through(dec!(0.82)));

        let offer = QueueSlot::joining(
            Side::Sell,
            dec!(0.82),
            dec!(100),
            Qty::new(dec!(50)).unwrap(),
        );
        assert!(offer.traded_through(dec!(0.83)), "a purchase above our offer");
        assert!(!offer.traded_through(dec!(0.81)));
    }

    #[test]
    fn filling_the_remainder_empties_the_slot() {
        let mut slot = slot(dec!(100), dec!(50));
        assert_eq!(slot.fill_remaining(), dec!(50));
        assert!(slot.is_filled());
        assert_eq!(slot.fill_remaining(), Decimal::ZERO);
    }

    #[test]
    fn pro_rata_never_over_attributes_a_cancellation() {
        let mut slot = slot(dec!(10), dec!(50));
        slot.behind = dec!(10);
        slot.last_level_size = dec!(70);

        // A cancellation larger than the whole queue around us.
        slot.apply_level_change(dec!(0), Decimal::ZERO, CancelAttribution::ProRata);

        assert!(slot.ahead >= Decimal::ZERO);
        assert!(slot.behind >= Decimal::ZERO);
        assert_eq!(slot.ours, dec!(50), "cancellation never fills us");
    }
}
