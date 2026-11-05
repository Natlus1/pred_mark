//! Aggregated L2 order book for one outcome token.
//!
//! Carried forward from the original skeleton with its semantics intact, because they
//! were already correct: exact decimals rather than floats, `BTreeMap` for ordering
//! without a float comparison, absolute level replacement, and removal on zero size.
//!
//! One deliberate choice worth stating: book prices are raw [`Decimal`], **not**
//! [`pm_core::Price`]. Market data must ingest whatever the venue sends, including a
//! price that does not sit on the tick grid we believe is current. Validation happens
//! at the decision boundary -- when we construct a quote -- not at the ingest boundary,
//! where rejecting a level would blind us to real liquidity.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Deserialize;

/// A price level as encoded by the Polymarket market WebSocket.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PriceLevel {
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BookSnapshot {
    pub asset_id: String,
    /// The condition id. Named `market` on the wire.
    pub market: String,
    pub bids: Vec<PriceLevel>,
    pub asks: Vec<PriceLevel>,
    pub timestamp: String,
    /// Opaque venue digest. Present on snapshots only and **not locally recomputable**
    /// -- live capture shows the matching field on a delta is the hash of the causing
    /// order, not a book checksum. Retained for the journal; integrity is verified
    /// instead against the `best_bid`/`best_ask` the venue reports on every delta.
    #[serde(default)]
    pub hash: String,
    /// Present on the wire though absent from the published schema. A more timely
    /// source of the tick than Gamma, which can lag a change.
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub tick_size: Option<Decimal>,
    /// Also present on the wire but undocumented.
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub last_trade_price: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PriceChangeEvent {
    pub market: String,
    pub price_changes: Vec<PriceChange>,
    pub timestamp: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PriceChange {
    pub asset_id: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
    pub side: WireSide,
}

/// Side as it appears on the market WebSocket. Distinct from [`pm_core::Side`], which
/// describes *our* order direction; this describes which half of someone else's book a
/// level belongs to.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum WireSide {
    Buy,
    Sell,
}

/// An in-memory, aggregated L2 book for one outcome token.
#[derive(Debug, Clone)]
pub struct OrderBook {
    pub asset_id: String,
    pub market: String,
    pub timestamp: String,
    /// The venue's full-book hash, present on snapshots only. Cleared by every delta,
    /// because a delta carries no whole-book digest.
    pub hash: String,
    /// Count of deltas applied since the last snapshot. A long run without a
    /// re-snapshot is a staleness signal in its own right.
    pub deltas_since_snapshot: u64,
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
}

impl OrderBook {
    pub fn from_snapshot(snapshot: BookSnapshot) -> Self {
        let mut book = Self {
            asset_id: snapshot.asset_id,
            market: snapshot.market,
            timestamp: snapshot.timestamp,
            hash: snapshot.hash,
            deltas_since_snapshot: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
        };

        for level in snapshot.bids {
            Self::set_level(&mut book.bids, level.price, level.size);
        }
        for level in snapshot.asks {
            Self::set_level(&mut book.asks, level.price, level.size);
        }
        book
    }

    /// Applies an absolute level replacement. A zero size removes the level.
    pub fn apply_change(&mut self, change: &PriceChange, timestamp: &str) {
        let side = match change.side {
            WireSide::Buy => &mut self.bids,
            WireSide::Sell => &mut self.asks,
        };
        Self::set_level(side, change.price, change.size);
        self.timestamp = timestamp.to_owned();
        self.hash.clear();
        self.deltas_since_snapshot += 1;
    }

    pub fn best_bid(&self) -> Option<PriceLevel> {
        self.bids.last_key_value().map(|(price, size)| PriceLevel {
            price: *price,
            size: *size,
        })
    }

    pub fn best_ask(&self) -> Option<PriceLevel> {
        self.asks.first_key_value().map(|(price, size)| PriceLevel {
            price: *price,
            size: *size,
        })
    }

    pub fn top_bids(&self, depth: usize) -> impl Iterator<Item = PriceLevel> + '_ {
        self.bids
            .iter()
            .rev()
            .take(depth)
            .map(|(price, size)| PriceLevel {
                price: *price,
                size: *size,
            })
    }

    pub fn top_asks(&self, depth: usize) -> impl Iterator<Item = PriceLevel> + '_ {
        self.asks
            .iter()
            .take(depth)
            .map(|(price, size)| PriceLevel {
                price: *price,
                size: *size,
            })
    }

    pub fn spread(&self) -> Option<Decimal> {
        Some(self.best_ask()?.price - self.best_bid()?.price)
    }

    /// Arithmetic midpoint. `None` when either side is empty.
    ///
    /// Callers that need a mark for a one-sided book must fall back explicitly -- see
    /// the fair-value module -- rather than having a silent default invented here.
    pub fn mid(&self) -> Option<Decimal> {
        let bid = self.best_bid()?.price;
        let ask = self.best_ask()?.price;
        Some((bid + ask) / Decimal::TWO)
    }

    /// Size-weighted midpoint: `(bid*ask_size + ask*bid_size) / (bid_size + ask_size)`.
    ///
    /// Weighted by the *opposite* side's size on purpose. Heavy size resting on the bid
    /// signals buying pressure, which pulls the fair value toward the ask, so the bid's
    /// own size must weight the ask price.
    pub fn microprice(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let total = bid.size + ask.size;
        if total.is_zero() {
            return self.mid();
        }
        Some((bid.price * ask.size + ask.price * bid.size) / total)
    }

    /// Top-of-book imbalance in `[-1, 1]`: `+1` is all bid, `-1` is all ask.
    pub fn imbalance(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let total = bid.size + ask.size;
        if total.is_zero() {
            return Some(Decimal::ZERO);
        }
        Some((bid.size - ask.size) / total)
    }

    /// Total bid size at or above `price`, i.e. the size that would absorb a sell.
    pub fn bid_depth_from(&self, price: Decimal) -> Decimal {
        self.bids.range(price..).map(|(_, size)| *size).sum()
    }

    /// Total ask size at or below `price`, i.e. the size that would fill a buy.
    pub fn ask_depth_to(&self, price: Decimal) -> Decimal {
        self.asks.range(..=price).map(|(_, size)| *size).sum()
    }

    /// Size resting at exactly `price` on the given side. The paper venue's queue model
    /// reads this at the moment our order becomes live to learn how much is ahead of us.
    pub fn size_at(&self, side: WireSide, price: Decimal) -> Decimal {
        let book = match side {
            WireSide::Buy => &self.bids,
            WireSide::Sell => &self.asks,
        };
        book.get(&price).copied().unwrap_or(Decimal::ZERO)
    }

    /// Whether the book is crossed or locked. Transiently normal across a fast update,
    /// but a persistent crossed book means our view is corrupt and must be resynced.
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => bid.price >= ask.price,
            _ => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bids.is_empty() && self.asks.is_empty()
    }

    fn set_level(side: &mut BTreeMap<Decimal, Decimal>, price: Decimal, size: Decimal) {
        if size.is_zero() {
            side.remove(&price);
        } else {
            side.insert(price, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn snapshot() -> BookSnapshot {
        serde_json::from_str(
            r#"{
                "asset_id":"token-1",
                "market":"market-1",
                "bids":[{"price":"0.48","size":"30"},{"price":"0.50","size":"15"}],
                "asks":[{"price":"0.54","size":"10"},{"price":"0.52","size":"25"}],
                "timestamp":"1757908892351",
                "hash":"0xabc"
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn snapshot_is_normalized_by_price() {
        let book = OrderBook::from_snapshot(snapshot());

        assert_eq!(book.best_bid().unwrap().price, dec!(0.50));
        assert_eq!(book.best_ask().unwrap().price, dec!(0.52));
        assert_eq!(book.spread(), Some(dec!(0.02)));
        assert_eq!(
            book.top_bids(2).map(|level| level.price).collect::<Vec<_>>(),
            vec![dec!(0.50), dec!(0.48)]
        );
    }

    #[test]
    fn delta_updates_and_deletes_levels() {
        let mut book = OrderBook::from_snapshot(snapshot());
        book.apply_change(
            &PriceChange {
                asset_id: "token-1".into(),
                price: dec!(0.50),
                size: Decimal::ZERO,
                side: WireSide::Buy,
            },
            "2",
        );
        book.apply_change(
            &PriceChange {
                asset_id: "token-1".into(),
                price: dec!(0.51),
                size: dec!(7.5),
                side: WireSide::Buy,
            },
            "3",
        );

        assert_eq!(book.best_bid().unwrap().price, dec!(0.51));
        assert_eq!(book.best_bid().unwrap().size, dec!(7.5));
        assert_eq!(book.timestamp, "3");
        assert!(book.hash.is_empty());
        assert_eq!(book.deltas_since_snapshot, 2);
    }

    #[test]
    fn mid_is_the_arithmetic_midpoint() {
        let book = OrderBook::from_snapshot(snapshot());
        assert_eq!(book.mid(), Some(dec!(0.51)));
    }

    #[test]
    fn microprice_leans_toward_the_side_with_less_resting_size() {
        // bid 0.50 x 15, ask 0.52 x 25. The ask is heavier, so sellers dominate and
        // fair value should sit below the 0.51 midpoint.
        let book = OrderBook::from_snapshot(snapshot());
        let micro = book.microprice().unwrap();

        assert!(
            micro < dec!(0.51),
            "heavier ask should pull fair value down, got {micro}"
        );
        // (0.50*25 + 0.52*15) / 40 = 20.3 / 40
        assert_eq!(micro, dec!(0.5075));
    }

    #[test]
    fn imbalance_is_signed_and_bounded() {
        let book = OrderBook::from_snapshot(snapshot());
        // (15 - 25) / 40
        assert_eq!(book.imbalance(), Some(dec!(-0.25)));
    }

    #[test]
    fn depth_accumulates_across_levels() {
        let book = OrderBook::from_snapshot(snapshot());
        assert_eq!(book.bid_depth_from(dec!(0.48)), dec!(45));
        assert_eq!(book.bid_depth_from(dec!(0.50)), dec!(15));
        assert_eq!(book.ask_depth_to(dec!(0.54)), dec!(35));
        assert_eq!(book.ask_depth_to(dec!(0.52)), dec!(25));
    }

    #[test]
    fn size_at_reports_the_queue_ahead_of_us() {
        let book = OrderBook::from_snapshot(snapshot());
        assert_eq!(book.size_at(WireSide::Buy, dec!(0.50)), dec!(15));
        assert_eq!(book.size_at(WireSide::Buy, dec!(0.99)), Decimal::ZERO);
    }

    #[test]
    fn crossed_books_are_detected() {
        let mut book = OrderBook::from_snapshot(snapshot());
        assert!(!book.is_crossed());

        book.apply_change(
            &PriceChange {
                asset_id: "token-1".into(),
                price: dec!(0.60),
                size: dec!(5),
                side: WireSide::Buy,
            },
            "4",
        );
        assert!(book.is_crossed());
    }

    #[test]
    fn one_sided_books_yield_no_mark_rather_than_an_invented_one() {
        let book = OrderBook::from_snapshot(
            serde_json::from_str(
                r#"{"asset_id":"t","market":"m","bids":[{"price":"0.40","size":"1"}],
                    "asks":[],"timestamp":"1"}"#,
            )
            .unwrap(),
        );

        assert_eq!(book.mid(), None);
        assert_eq!(book.microprice(), None);
        assert_eq!(book.spread(), None);
        assert!(!book.is_crossed());
    }
}
