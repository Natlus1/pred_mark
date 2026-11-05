//! The market scanner.
//!
//! Answers the question everything else assumes: *is this market worth quoting at all?*
//! At a small capital base that is the component which determines whether the rest of
//! the system earns anything.

pub mod crawl;
pub mod record;
pub mod score;

pub use crawl::{
    Book, CatalogueMarket, CrawlConfig, CrawlError, Crawled, catalogue, chrono_lite, crawl,
};

/// Re-exported so the binary need not depend on `pm-signal` directly.
pub use pm_signal::coherence;
pub use record::{BasketRecord, LadderRecord, RewardRecord, SweepRecord, read_jsonl};
pub use score::{Hurdle, MarketObservation, Score, SkipReason, Verdict, score};
