//! The YES-price-axis normalisation.
//!
//! Polymarket's matching engine has **no self-trade prevention**, and it crosses more
//! pairs than a naive reading suggests:
//!
//! * `BUY YES @ p` against `BUY NO @ q` when `p + q >= 1` -- it *mints* a complete set
//!   from the two buyers' collateral.
//! * `SELL YES @ p` against `SELL NO @ r` when `p + r <= 1` -- it *merges*.
//!
//! So a bot quoting bids on both YES and NO of one market -- which is exactly the
//! risk-neutral opening posture this strategy wants -- can trade with itself and pay
//! for the privilege. Preventing that is entirely our responsibility.
//!
//! The trick is to map every order onto a single price axis. Buying NO at `q` *is*
//! selling YES at `1 - q`, so:
//!
//! ```text
//! BUY  YES @ p  ->  (Bid, p)
//! SELL YES @ p  ->  (Ask, p)
//! BUY  NO  @ q  ->  (Ask, 1 - q)
//! SELL NO  @ q  ->  (Bid, 1 - q)
//! ```
//!
//! On that axis "would these two of our orders cross?" is one comparison,
//! `bid >= ask`, and it covers the direct, mint and merge cases at once. The unit tests
//! below verify all four against the engine's stated rules.

use crate::{
    ids::{Outcome, Side},
    money::Price,
};

/// Which side of the YES price axis an order sits on, once normalised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SyntheticSide {
    Bid,
    Ask,
}

/// An order expressed on the YES price axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Synthetic {
    pub side: SyntheticSide,
    pub yes_price: Price,
}

/// Normalises `(outcome, side, price)` onto the YES axis.
pub fn to_synthetic(outcome: Outcome, side: Side, price: Price) -> Synthetic {
    match (outcome, side) {
        (Outcome::Yes, Side::Buy) => Synthetic {
            side: SyntheticSide::Bid,
            yes_price: price,
        },
        (Outcome::Yes, Side::Sell) => Synthetic {
            side: SyntheticSide::Ask,
            yes_price: price,
        },
        // Buying NO at q is selling YES at 1 - q.
        (Outcome::No, Side::Buy) => Synthetic {
            side: SyntheticSide::Ask,
            yes_price: price.complement(),
        },
        // Selling NO at q is buying YES at 1 - q.
        (Outcome::No, Side::Sell) => Synthetic {
            side: SyntheticSide::Bid,
            yes_price: price.complement(),
        },
    }
}

/// Inverts [`to_synthetic`] for a chosen outcome, recovering the order as it must be
/// expressed on the wire.
///
/// Used by the quote engine, which reasons entirely in YES space and only picks a
/// concrete token at the point of placing. Routing a YES-space ask through the NO token
/// as a *bid* is often preferable: a buy locks USDC, whereas a sell requires inventory
/// we may not hold.
pub fn from_synthetic(synthetic: Synthetic, express_as: Outcome) -> (Outcome, Side, Price) {
    match (express_as, synthetic.side) {
        (Outcome::Yes, SyntheticSide::Bid) => (Outcome::Yes, Side::Buy, synthetic.yes_price),
        (Outcome::Yes, SyntheticSide::Ask) => (Outcome::Yes, Side::Sell, synthetic.yes_price),
        (Outcome::No, SyntheticSide::Bid) => {
            (Outcome::No, Side::Sell, synthetic.yes_price.complement())
        }
        (Outcome::No, SyntheticSide::Ask) => {
            (Outcome::No, Side::Buy, synthetic.yes_price.complement())
        }
    }
}

/// How two of our own orders would cross, if they would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossKind {
    /// A plain buy against a plain sell of the same token.
    Direct,
    /// `BUY YES` against `BUY NO`: the engine mints a complete set and we pay
    /// `bid_yes + bid_no - 1` per share for the privilege.
    Mint,
    /// `SELL YES` against `SELL NO`: the engine merges.
    Merge,
}

/// Classifies the cross between two of our orders, given their original (outcome, side)
/// pairs. Only meaningful once the YES-axis comparison has already shown they cross.
pub fn classify_cross(a: (Outcome, Side), b: (Outcome, Side)) -> CrossKind {
    match (a.1, b.1) {
        (Side::Buy, Side::Buy) => CrossKind::Mint,
        (Side::Sell, Side::Sell) => CrossKind::Merge,
        _ => CrossKind::Direct,
    }
}

/// Whether a resting bid and a resting ask cross on the YES axis.
///
/// Equality counts as crossing. Quote construction must leave a guard of at least one
/// tick on top of this, because a tick-size change or a rounding difference between our
/// `Decimal` and the venue's integer representation can turn a merely-touching pair into
/// a match.
pub fn crosses(bid: Price, ask: Price) -> bool {
    bid >= ask
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;
    use crate::money::Tick;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn price(raw: rust_decimal::Decimal) -> Price {
        Price::new(raw, tick()).unwrap()
    }

    #[test]
    fn buying_no_is_selling_yes_at_the_complement() {
        let buy_no = to_synthetic(Outcome::No, Side::Buy, price(dec!(0.19)));
        let sell_yes = to_synthetic(Outcome::Yes, Side::Sell, price(dec!(0.81)));
        assert_eq!(buy_no, sell_yes);
    }

    #[test]
    fn selling_no_is_buying_yes_at_the_complement() {
        let sell_no = to_synthetic(Outcome::No, Side::Sell, price(dec!(0.19)));
        let buy_yes = to_synthetic(Outcome::Yes, Side::Buy, price(dec!(0.81)));
        assert_eq!(sell_no, buy_yes);
    }

    #[test]
    fn mint_cross_matches_the_engine_rule_p_plus_q_at_least_one() {
        // The engine mints when bid_yes + bid_no >= 1.
        for (p, q, expected) in [
            (dec!(0.62), dec!(0.39), true),  // 1.01 -> mints
            (dec!(0.61), dec!(0.39), true),  // 1.00 -> exactly at the boundary, mints
            (dec!(0.58), dec!(0.39), false), // 0.97 -> safe
        ] {
            let buy_yes = to_synthetic(Outcome::Yes, Side::Buy, price(p));
            let buy_no = to_synthetic(Outcome::No, Side::Buy, price(q));

            assert_eq!(buy_yes.side, SyntheticSide::Bid);
            assert_eq!(buy_no.side, SyntheticSide::Ask);

            let crossed = crosses(buy_yes.yes_price, buy_no.yes_price);
            assert_eq!(
                crossed,
                expected,
                "BUY YES @ {p} + BUY NO @ {q} = {}; expected cross={expected}",
                p + q
            );
            // And the YES-axis test agrees with the arithmetic rule exactly.
            assert_eq!(crossed, p + q >= dec!(1));
        }
    }

    #[test]
    fn merge_cross_matches_the_engine_rule_p_plus_r_at_most_one() {
        // The engine merges when ask_yes + ask_no <= 1.
        for (p, r, expected) in [
            (dec!(0.58), dec!(0.39), true),  // 0.97 -> merges
            (dec!(0.61), dec!(0.39), true),  // 1.00 -> boundary, merges
            (dec!(0.62), dec!(0.39), false), // 1.01 -> safe
        ] {
            let sell_yes = to_synthetic(Outcome::Yes, Side::Sell, price(p));
            let sell_no = to_synthetic(Outcome::No, Side::Sell, price(r));

            assert_eq!(sell_yes.side, SyntheticSide::Ask);
            assert_eq!(sell_no.side, SyntheticSide::Bid);

            let crossed = crosses(sell_no.yes_price, sell_yes.yes_price);
            assert_eq!(
                crossed,
                expected,
                "SELL YES @ {p} + SELL NO @ {r} = {}; expected cross={expected}",
                p + r
            );
            assert_eq!(crossed, p + r <= dec!(1));
        }
    }

    #[test]
    fn direct_cross_is_the_ordinary_case() {
        let buy = to_synthetic(Outcome::Yes, Side::Buy, price(dec!(0.82)));
        let sell = to_synthetic(Outcome::Yes, Side::Sell, price(dec!(0.81)));
        assert!(crosses(buy.yes_price, sell.yes_price));
        assert_eq!(
            classify_cross((Outcome::Yes, Side::Buy), (Outcome::Yes, Side::Sell)),
            CrossKind::Direct
        );
    }

    #[test]
    fn cross_kinds_are_classified_from_the_original_sides() {
        assert_eq!(
            classify_cross((Outcome::Yes, Side::Buy), (Outcome::No, Side::Buy)),
            CrossKind::Mint
        );
        assert_eq!(
            classify_cross((Outcome::Yes, Side::Sell), (Outcome::No, Side::Sell)),
            CrossKind::Merge
        );
    }

    #[test]
    fn the_risk_neutral_opening_posture_is_safe_when_bids_sum_below_one() {
        // This is the strategy's fresh-start quote: a bid on YES and a bid on NO,
        // which on the YES axis is a two-sided quote with spread 1 - (p + q).
        let bid_yes = to_synthetic(Outcome::Yes, Side::Buy, price(dec!(0.79)));
        let bid_no = to_synthetic(Outcome::No, Side::Buy, price(dec!(0.17)));

        assert!(!crosses(bid_yes.yes_price, bid_no.yes_price));
        // Effective YES-space spread: 0.81 ask vs 0.79 bid = 2 ticks.
        assert_eq!(bid_no.yes_price.get() - bid_yes.yes_price.get(), dec!(0.04));
    }

    #[test]
    fn round_trips_through_either_token() {
        let original = to_synthetic(Outcome::Yes, Side::Buy, price(dec!(0.81)));

        // Expressed as a YES order it is unchanged.
        let (outcome, side, p) = from_synthetic(original, Outcome::Yes);
        assert_eq!((outcome, side, p), (Outcome::Yes, Side::Buy, price(dec!(0.81))));
        assert_eq!(to_synthetic(outcome, side, p), original);

        // Expressed as a NO order it becomes a sell at the complement, and normalises
        // back to exactly the same point on the axis.
        let (outcome, side, p) = from_synthetic(original, Outcome::No);
        assert_eq!((outcome, side, p), (Outcome::No, Side::Sell, price(dec!(0.19))));
        assert_eq!(to_synthetic(outcome, side, p), original);
    }

    #[test]
    fn every_outcome_side_pair_round_trips() {
        for outcome in [Outcome::Yes, Outcome::No] {
            for side in [Side::Buy, Side::Sell] {
                let p = price(dec!(0.37));
                let synthetic = to_synthetic(outcome, side, p);
                let (back_outcome, back_side, back_price) = from_synthetic(synthetic, outcome);
                assert_eq!(
                    (back_outcome, back_side, back_price),
                    (outcome, side, p),
                    "round trip failed for {outcome:?}/{side:?}"
                );
            }
        }
    }
}
