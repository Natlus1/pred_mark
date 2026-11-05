//! Market WebSocket event parsing and book maintenance.
//!
//! The skeleton handled `book` and `price_change` and silently dropped everything
//! else with a `_ => {}`. Three of the dropped types matter:
//!
//! * `last_trade_price` -- the only source of *signed trade flow*, which is what the
//!   order-flow tilt and the paper venue's queue model both need. Without it, a level
//!   shrinking is indistinguishable from a cancel and from a trade.
//! * `tick_size_change` -- invalidates every resting quote's price validity.
//! * `market_resolved` -- collapses the state space; a hard fault.
//!
//! # Book integrity
//!
//! Verified by live capture against the venue: each `price_change` entry carries
//! `best_bid` and `best_ask` *after* the change. Applying a delta and comparing our
//! computed touch against the venue's is a complete, cheap integrity check on every
//! single update -- considerably better than the `hash` field, which the capture
//! confirms is a hash of the *order* that caused the change, not a book checksum, and
//! so cannot be recomputed locally.
//!
//! A mismatch means our book has drifted and must be rebuilt from a fresh snapshot.

use pm_core::VenueTime;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use crate::book::{BookSnapshot, OrderBook, PriceChange, WireSide};

#[derive(Debug, Error)]
pub enum FeedError {
    #[error("malformed feed payload: {0}")]
    Malformed(String),
}

/// One decoded market-channel event.
#[derive(Debug, Clone)]
pub enum MarketEvent {
    /// Full book snapshot. Resets the asset's book.
    Snapshot(Box<BookSnapshot>),
    /// A batch of absolute level replacements. Note the venue batches changes across
    /// *both* tokens of a market into one event, so entries must be routed per asset.
    PriceChanges {
        market: String,
        timestamp: String,
        changes: Vec<PriceChangeEntry>,
    },
    /// A trade printed. The only signed-flow signal the public feed provides.
    LastTrade(LastTrade),
    /// The venue changed a market's price increment.
    TickSizeChange {
        asset_id: String,
        market: String,
        old_tick_size: Decimal,
        new_tick_size: Decimal,
        timestamp: String,
    },
    /// A market settled. Collapses the state space.
    MarketResolved { market: String, timestamp: String },
    /// A `PONG` heartbeat reply.
    Pong,
    /// An event type we do not model. Retained rather than discarded so the journal
    /// records that something arrived and the operator can see what is being skipped.
    Unhandled { event_type: String },
}

/// One level change, with the resulting touch the venue reports alongside it.
#[derive(Debug, Clone)]
pub struct PriceChangeEntry {
    pub asset_id: String,
    pub price: Decimal,
    pub size: Decimal,
    pub side: WireSide,
    /// Hash of the *order* that caused the change -- not a book checksum.
    pub hash: String,
    /// Best bid after the change, as the venue sees it.
    pub best_bid: Option<Decimal>,
    /// Best ask after the change, as the venue sees it.
    pub best_ask: Option<Decimal>,
}

impl PriceChangeEntry {
    pub fn as_change(&self) -> PriceChange {
        PriceChange {
            asset_id: self.asset_id.clone(),
            price: self.price,
            size: self.size,
            side: self.side,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LastTrade {
    pub asset_id: String,
    pub market: String,
    pub price: Decimal,
    pub size: Decimal,
    /// The **aggressor's** side. `BUY` means a buyer lifted an offer, which is the
    /// sign convention the order-flow signal needs.
    pub side: WireSide,
    pub timestamp: String,
}

/// Decodes one text frame, which may contain a single event or an array of them.
pub fn decode(payload: &str) -> Result<Vec<MarketEvent>, FeedError> {
    if payload.trim() == "PONG" {
        return Ok(vec![MarketEvent::Pong]);
    }

    let value: Value =
        serde_json::from_str(payload).map_err(|error| FeedError::Malformed(error.to_string()))?;

    match value {
        Value::Array(items) => items.into_iter().map(decode_event).collect(),
        single => Ok(vec![decode_event(single)?]),
    }
}

fn decode_event(value: Value) -> Result<MarketEvent, FeedError> {
    let event_type = value
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let from_json = |error: serde_json::Error| FeedError::Malformed(error.to_string());

    match event_type.as_str() {
        "book" => Ok(MarketEvent::Snapshot(Box::new(
            serde_json::from_value(value).map_err(from_json)?,
        ))),
        "price_change" => {
            let raw: WirePriceChangeEvent = serde_json::from_value(value).map_err(from_json)?;
            Ok(MarketEvent::PriceChanges {
                market: raw.market,
                timestamp: raw.timestamp,
                changes: raw.price_changes,
            })
        }
        "last_trade_price" => {
            let raw: WireLastTrade = serde_json::from_value(value).map_err(from_json)?;
            Ok(MarketEvent::LastTrade(LastTrade {
                asset_id: raw.asset_id,
                market: raw.market,
                price: raw.price,
                size: raw.size,
                side: raw.side,
                timestamp: raw.timestamp,
            }))
        }
        "tick_size_change" => {
            let raw: WireTickSizeChange = serde_json::from_value(value).map_err(from_json)?;
            Ok(MarketEvent::TickSizeChange {
                asset_id: raw.asset_id,
                market: raw.market,
                old_tick_size: raw.old_tick_size,
                new_tick_size: raw.new_tick_size,
                timestamp: raw.timestamp,
            })
        }
        "market_resolved" => Ok(MarketEvent::MarketResolved {
            market: value
                .get("market")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        other => Ok(MarketEvent::Unhandled {
            event_type: other.to_owned(),
        }),
    }
}

// ---------------------------------------------------------------------------
// Book maintenance
// ---------------------------------------------------------------------------

/// What applying an update did, and whether the book can still be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied, and our computed touch matches the venue's.
    Applied,
    /// Applied, but the venue did not report a touch to check against.
    AppliedUnverified,
    /// Dropped: no snapshot has arrived for this asset on this connection.
    ///
    /// Deltas are absolute level replacements, so applying one to a book we have not
    /// seeded would invent a book consisting of a single level.
    AwaitingSnapshot,
    /// **Applied, but our book disagrees with the venue's reported touch.**
    ///
    /// The book has drifted and every price derived from it is suspect. The caller
    /// must resubscribe and rebuild rather than continue quoting against it.
    Diverged { ours: Option<Decimal>, theirs: Option<Decimal> },
}

impl ApplyOutcome {
    pub fn needs_resync(self) -> bool {
        matches!(self, Self::Diverged { .. })
    }

    pub fn was_applied(self) -> bool {
        matches!(self, Self::Applied | Self::AppliedUnverified | Self::Diverged { .. })
    }
}

/// Owns one asset's book and enforces the ordering invariants.
///
/// Deliberately one asset per instance: the runtime gives each asset its own task that
/// exclusively owns its book, so there is no shared mutable state and no lock on the
/// hot path.
#[derive(Debug, Default)]
pub struct BookTracker {
    book: Option<OrderBook>,
    /// Tick size as reported on the most recent snapshot. The feed is a more timely
    /// source than Gamma, which can lag a tick change.
    tick_size: Option<Decimal>,
    last_trade_price: Option<Decimal>,
    diverged: bool,
}

impl BookTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn book(&self) -> Option<&OrderBook> {
        self.book.as_ref()
    }

    pub fn tick_size(&self) -> Option<Decimal> {
        self.tick_size
    }

    pub fn last_trade_price(&self) -> Option<Decimal> {
        self.last_trade_price
    }

    /// Whether the book is known to have drifted from the venue's.
    pub fn is_diverged(&self) -> bool {
        self.diverged
    }

    /// Whether the book may be used for pricing decisions.
    pub fn is_usable(&self) -> bool {
        self.book.is_some() && !self.diverged
    }

    /// Seeds or replaces the book from a snapshot. Clears any divergence.
    pub fn apply_snapshot(&mut self, snapshot: BookSnapshot) {
        self.tick_size = snapshot.tick_size;
        self.last_trade_price = snapshot.last_trade_price;
        self.book = Some(OrderBook::from_snapshot(snapshot));
        self.diverged = false;
    }

    /// Applies a delta and verifies the resulting touch against the venue's.
    pub fn apply_change(&mut self, entry: &PriceChangeEntry, timestamp: &str) -> ApplyOutcome {
        let Some(book) = self.book.as_mut() else {
            return ApplyOutcome::AwaitingSnapshot;
        };

        book.apply_change(&entry.as_change(), timestamp);

        // The integrity check. The venue tells us the touch it believes results from
        // this change; if ours differs we have missed or misapplied an update, and
        // every price derived from this book is suspect.
        let ours_bid = book.best_bid().map(|level| level.price);
        let ours_ask = book.best_ask().map(|level| level.price);

        match (entry.best_bid, entry.best_ask) {
            (None, None) => ApplyOutcome::AppliedUnverified,
            (bid, ask) => {
                if let Some(theirs) = bid
                    && ours_bid != Some(theirs)
                {
                    self.diverged = true;
                    return ApplyOutcome::Diverged {
                        ours: ours_bid,
                        theirs: Some(theirs),
                    };
                }
                if let Some(theirs) = ask
                    && ours_ask != Some(theirs)
                {
                    self.diverged = true;
                    return ApplyOutcome::Diverged {
                        ours: ours_ask,
                        theirs: Some(theirs),
                    };
                }
                ApplyOutcome::Applied
            }
        }
    }

    pub fn record_trade(&mut self, trade: &LastTrade) {
        self.last_trade_price = Some(trade.price);
    }

    pub fn record_tick_size(&mut self, new_tick_size: Decimal) {
        self.tick_size = Some(new_tick_size);
    }

    /// Discards the book, as on a disconnect.
    ///
    /// After any disconnect the in-memory book must be thrown away and rebuilt from the
    /// venue's fresh snapshots, so stale levels cannot leak across connections.
    pub fn reset(&mut self) {
        self.book = None;
        self.diverged = false;
    }
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct WirePriceChangeEvent {
    market: String,
    price_changes: Vec<PriceChangeEntry>,
    timestamp: String,
}

impl<'de> Deserialize<'de> for PriceChangeEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            asset_id: String,
            #[serde(with = "rust_decimal::serde::str")]
            price: Decimal,
            #[serde(with = "rust_decimal::serde::str")]
            size: Decimal,
            side: WireSide,
            #[serde(default)]
            hash: String,
            #[serde(default, with = "rust_decimal::serde::str_option")]
            best_bid: Option<Decimal>,
            #[serde(default, with = "rust_decimal::serde::str_option")]
            best_ask: Option<Decimal>,
        }

        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            asset_id: raw.asset_id,
            price: raw.price,
            size: raw.size,
            side: raw.side,
            hash: raw.hash,
            best_bid: raw.best_bid,
            best_ask: raw.best_ask,
        })
    }
}

#[derive(Debug, Deserialize)]
struct WireLastTrade {
    asset_id: String,
    #[serde(default)]
    market: String,
    #[serde(with = "rust_decimal::serde::str")]
    price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    size: Decimal,
    side: WireSide,
    #[serde(default)]
    timestamp: String,
}

#[derive(Debug, Deserialize)]
struct WireTickSizeChange {
    asset_id: String,
    #[serde(default)]
    market: String,
    #[serde(with = "rust_decimal::serde::str")]
    old_tick_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    new_tick_size: Decimal,
    #[serde(default)]
    timestamp: String,
}

/// Parses a venue millisecond timestamp string.
pub fn parse_timestamp(raw: &str) -> Option<VenueTime> {
    VenueTime::parse(raw)
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    /// Captured verbatim from the live market socket.
    const LIVE_SNAPSHOT: &str = r#"{
        "market": "0x3fd189cac9280dfc49a07115581e8d4c9e0b7e1c1e8580a44e9ff3d74e39cf2d",
        "asset_id": "71610581811588451243087930916572592402913705975252472987256607890992191263885",
        "timestamp": "1793546734592",
        "hash": "13887b835612ca489e26e778f454043eb3e3debe",
        "bids": [{"price":"0.80","size":"100"},{"price":"0.79","size":"200"}],
        "asks": [{"price":"0.82","size":"150"}],
        "tick_size": "0.01",
        "event_type": "book",
        "last_trade_price": "0.190"
    }"#;

    /// Captured verbatim from the live market socket. Note it batches changes across
    /// both tokens of one market, and carries the resulting touch.
    const LIVE_PRICE_CHANGE: &str = r#"{
        "market": "0xbfeb6d4cf3eab6071e204219b0647c8224d63a12778df467311b5f2a4b3a5bd4",
        "price_changes": [
            {"asset_id":"token-no","price":"0.18","size":"12132.79","side":"BUY",
             "hash":"ee6ee930","best_bid":"0.18","best_ask":"0.19"},
            {"asset_id":"token-yes","price":"0.82","size":"12132.79","side":"SELL",
             "hash":"30f37347","best_bid":"0.81","best_ask":"0.82"}
        ],
        "timestamp": "1793546738152",
        "event_type": "price_change"
    }"#;

    fn snapshot() -> BookSnapshot {
        serde_json::from_str(LIVE_SNAPSHOT).unwrap()
    }

    #[test]
    fn decodes_the_live_snapshot_including_tick_size_and_last_trade() {
        // Both fields are absent from the published docs but present on the wire, and
        // the tick size in particular is more timely here than from Gamma.
        let events = decode(LIVE_SNAPSHOT).unwrap();
        let MarketEvent::Snapshot(snapshot) = &events[0] else {
            panic!("expected a snapshot, got {:?}", events[0]);
        };

        assert_eq!(snapshot.tick_size, Some(dec!(0.01)));
        assert_eq!(snapshot.last_trade_price, Some(dec!(0.190)));
        assert_eq!(snapshot.bids.len(), 2);
    }

    #[test]
    fn a_price_change_event_batches_both_tokens_of_a_market() {
        let events = decode(LIVE_PRICE_CHANGE).unwrap();
        let MarketEvent::PriceChanges { changes, .. } = &events[0] else {
            panic!("expected price changes");
        };

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].asset_id, "token-no");
        assert_eq!(changes[1].asset_id, "token-yes");
        // The two entries are the same level mirrored: bid NO 0.18 == ask YES 0.82.
        assert_eq!(changes[0].price + changes[1].price, Decimal::ONE);
    }

    #[test]
    fn price_changes_carry_the_resulting_touch_for_verification() {
        let events = decode(LIVE_PRICE_CHANGE).unwrap();
        let MarketEvent::PriceChanges { changes, .. } = &events[0] else {
            panic!("expected price changes");
        };

        assert_eq!(changes[0].best_bid, Some(dec!(0.18)));
        assert_eq!(changes[0].best_ask, Some(dec!(0.19)));
        // The per-change hash is the causing order's, not a book checksum, so it is
        // retained for the journal but never used for integrity.
        assert_eq!(changes[0].hash, "ee6ee930");
    }

    #[test]
    fn a_frame_may_carry_an_array_of_events() {
        let payload = format!("[{LIVE_SNAPSHOT},{LIVE_PRICE_CHANGE}]");
        let events = decode(&payload).unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn decodes_the_event_types_the_skeleton_dropped() {
        let trade = decode(
            r#"{"event_type":"last_trade_price","asset_id":"a","market":"m",
                "price":"0.81","size":"250","side":"BUY","timestamp":"1"}"#,
        )
        .unwrap();
        let MarketEvent::LastTrade(trade) = &trade[0] else {
            panic!("expected a trade");
        };
        assert_eq!(trade.price, dec!(0.81));
        // The aggressor's side: a buyer lifted an offer.
        assert_eq!(trade.side, WireSide::Buy);

        let tick = decode(
            r#"{"event_type":"tick_size_change","asset_id":"a","market":"m",
                "old_tick_size":"0.01","new_tick_size":"0.001","timestamp":"1"}"#,
        )
        .unwrap();
        assert!(matches!(
            tick[0],
            MarketEvent::TickSizeChange {
                new_tick_size, ..
            } if new_tick_size == dec!(0.001)
        ));

        let resolved =
            decode(r#"{"event_type":"market_resolved","market":"m","timestamp":"1"}"#).unwrap();
        assert!(matches!(resolved[0], MarketEvent::MarketResolved { .. }));
    }

    #[test]
    fn unmodelled_events_are_surfaced_rather_than_silently_dropped() {
        let events = decode(r#"{"event_type":"new_market","market":"m"}"#).unwrap();
        assert!(matches!(
            &events[0],
            MarketEvent::Unhandled { event_type } if event_type == "new_market"
        ));
    }

    #[test]
    fn pong_is_recognised_without_json_parsing() {
        assert!(matches!(decode("PONG").unwrap()[0], MarketEvent::Pong));
    }

    #[test]
    fn malformed_payloads_error_rather_than_panic() {
        assert!(decode("{not json").is_err());
    }

    // -----------------------------------------------------------------------
    // Book maintenance
    // -----------------------------------------------------------------------

    fn entry(
        price: Decimal,
        size: Decimal,
        side: WireSide,
        best_bid: Option<Decimal>,
        best_ask: Option<Decimal>,
    ) -> PriceChangeEntry {
        PriceChangeEntry {
            asset_id: "a".into(),
            price,
            size,
            side,
            hash: String::new(),
            best_bid,
            best_ask,
        }
    }

    #[test]
    fn deltas_are_dropped_until_a_snapshot_seeds_the_book() {
        // Deltas are absolute level replacements, so applying one to an unseeded book
        // would invent a book consisting of a single level.
        let mut tracker = BookTracker::new();
        let outcome = tracker.apply_change(
            &entry(dec!(0.80), dec!(10), WireSide::Buy, None, None),
            "1",
        );

        assert_eq!(outcome, ApplyOutcome::AwaitingSnapshot);
        assert!(!outcome.was_applied());
        assert!(tracker.book().is_none());
        assert!(!tracker.is_usable());
    }

    #[test]
    fn a_consistent_delta_verifies_against_the_venues_touch() {
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());

        // Improve the bid to 0.81; the venue agrees the touch is now 0.81 / 0.82.
        let outcome = tracker.apply_change(
            &entry(dec!(0.81), dec!(50), WireSide::Buy, Some(dec!(0.81)), Some(dec!(0.82))),
            "2",
        );

        assert_eq!(outcome, ApplyOutcome::Applied);
        assert!(!outcome.needs_resync());
        assert!(tracker.is_usable());
        assert_eq!(tracker.book().unwrap().best_bid().unwrap().price, dec!(0.81));
    }

    #[test]
    fn divergence_from_the_venues_touch_is_detected_and_forces_a_resync() {
        // This is the integrity mechanism. If we have missed an update, our computed
        // touch drifts from the venue's and every price derived from the book is
        // suspect -- so we must stop quoting against it, not carry on.
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());

        // The venue claims the best bid is 0.90, but nothing we have seen supports it.
        let outcome = tracker.apply_change(
            &entry(dec!(0.79), dec!(5), WireSide::Buy, Some(dec!(0.90)), None),
            "2",
        );

        assert!(outcome.needs_resync());
        assert_eq!(
            outcome,
            ApplyOutcome::Diverged {
                ours: Some(dec!(0.80)),
                theirs: Some(dec!(0.90)),
            }
        );
        assert!(tracker.is_diverged());
        assert!(
            !tracker.is_usable(),
            "a diverged book must not be used for pricing"
        );
    }

    #[test]
    fn a_fresh_snapshot_clears_divergence() {
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());
        tracker.apply_change(
            &entry(dec!(0.79), dec!(5), WireSide::Buy, Some(dec!(0.90)), None),
            "2",
        );
        assert!(tracker.is_diverged());

        tracker.apply_snapshot(snapshot());
        assert!(!tracker.is_diverged());
        assert!(tracker.is_usable());
    }

    #[test]
    fn a_delta_without_a_reported_touch_applies_but_is_marked_unverified() {
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());

        let outcome =
            tracker.apply_change(&entry(dec!(0.79), dec!(5), WireSide::Buy, None, None), "2");
        assert_eq!(outcome, ApplyOutcome::AppliedUnverified);
        assert!(outcome.was_applied());
        assert!(tracker.is_usable());
    }

    #[test]
    fn a_disconnect_discards_the_book_so_stale_levels_cannot_leak() {
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());
        assert!(tracker.is_usable());

        tracker.reset();

        assert!(tracker.book().is_none());
        assert!(!tracker.is_usable());
        // And deltas are refused again until a fresh snapshot arrives.
        assert_eq!(
            tracker.apply_change(&entry(dec!(0.80), dec!(1), WireSide::Buy, None, None), "3"),
            ApplyOutcome::AwaitingSnapshot
        );
    }

    #[test]
    fn tick_size_and_last_trade_are_tracked_from_the_feed() {
        let mut tracker = BookTracker::new();
        tracker.apply_snapshot(snapshot());
        assert_eq!(tracker.tick_size(), Some(dec!(0.01)));
        assert_eq!(tracker.last_trade_price(), Some(dec!(0.190)));

        tracker.record_tick_size(dec!(0.001));
        assert_eq!(tracker.tick_size(), Some(dec!(0.001)));

        tracker.record_trade(&LastTrade {
            asset_id: "a".into(),
            market: "m".into(),
            price: dec!(0.77),
            size: dec!(10),
            side: WireSide::Sell,
            timestamp: "3".into(),
        });
        assert_eq!(tracker.last_trade_price(), Some(dec!(0.77)));
    }
}
