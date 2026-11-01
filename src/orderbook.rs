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
    pub market: String,
    pub bids: Vec<PriceLevel>,
    pub asks: Vec<PriceLevel>,
    pub timestamp: String,
    #[serde(default)]
    pub hash: String,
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
    pub side: Side,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Buy,
    Sell,
}

/// An in-memory, aggregated L2 book for one outcome token.
///
/// `BTreeMap` keeps prices ordered without converting the API's decimal strings
/// to floating point values. Zero-sized delta levels are removed.
#[derive(Debug, Clone)]
pub struct OrderBook {
    pub asset_id: String,
    pub market: String,
    pub timestamp: String,
    pub hash: String,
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

    pub fn apply_change(&mut self, change: &PriceChange, timestamp: &str) {
        let side = match change.side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        Self::set_level(side, change.price, change.size);
        self.timestamp = timestamp.to_owned();
        // A delta does not carry a full-book hash.
        self.hash.clear();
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
            book.top_bids(2)
                .map(|level| level.price)
                .collect::<Vec<_>>(),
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
                side: Side::Buy,
            },
            "2",
        );
        book.apply_change(
            &PriceChange {
                asset_id: "token-1".into(),
                price: dec!(0.51),
                size: dec!(7.5),
                side: Side::Buy,
            },
            "3",
        );

        assert_eq!(book.best_bid().unwrap().price, dec!(0.51));
        assert_eq!(book.best_bid().unwrap().size, dec!(7.5));
        assert_eq!(book.timestamp, "3");
        assert!(book.hash.is_empty());
    }
}
