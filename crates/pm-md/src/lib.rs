//! Market data: L2 books and event discovery.
//!
//! The ingest side of the system. It knows about the venue's wire formats and nothing
//! about orders, risk, or strategy.

pub mod book;
pub mod discovery;
pub mod feed;
pub mod synthetic_book;

pub use book::{BookSnapshot, OrderBook, PriceChange, PriceChangeEvent, PriceLevel, WireSide};
pub use discovery::{
    DiscoveryError, EventMeta, Lifecycle, MarketMeta, RewardConfig, TokenMeta, resolve_event,
};
pub use feed::{
    ApplyOutcome, BookTracker, FeedError, LastTrade, MarketEvent, PriceChangeEntry, decode,
};
pub use synthetic_book::{Route, SyntheticBook, SyntheticLevel, Walk, WalkSide};
