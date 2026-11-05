//! The Polymarket liquidity-reward scoring model.
//!
//! Pure, like `pm-core` and `pm-risk`: no I/O, no async, no clock.
//!
//! # Why this is a crate and not a function in `pm-scan`
//!
//! Two consumers need the same arithmetic and must not keep separate copies of it. The
//! scanner uses it to decide *which* markets are worth quoting; the quote engine uses
//! it to decide *where inside the band* to quote. When those two disagree the scanner
//! promises income the engine cannot collect, and nothing in either crate notices.
//!
//! That is not hypothetical. `pm-scan` once scored a balanced two-sided quote of `x` as
//! `2x` — the legs summed rather than `min`-ed — and was therefore twice as optimistic
//! as the venue for as long as it was the only implementation.
//!
//! # Why not `pm-core`
//!
//! `pm-core` is domain algebra that the live-money path depends on being *true*: a
//! payoff vector, a price grid, a fee schedule. Everything here is venue **policy**,
//! most of it unverified, and some of it may simply be wrong — polymarket.us runs a
//! different scheme entirely. Policy that might be wrong does not belong in the crate
//! whose correctness everything else assumes.
//!
//! # What is verified and what is not
//!
//! The band (`max_spread`), the minimum order size, the quadratic distance weight and
//! the `Q_min` rule are documented by the venue and read from Gamma per market. The
//! one-sided divisor `c`, the in-money bounds and the midpoint size cutoff are **not
//! verified against the venue** — see [`RewardParams::verified_against_venue`] and the
//! Phase 2b probe that settles them.
//!
//! Until they are verified this module takes the **pessimistic** reading wherever a
//! reading is required. An estimate that errs low costs an opportunity; one that errs
//! high costs money.

pub mod params;
pub mod score;

pub use params::{DEFAULT_ONE_SIDED_DIVISOR, RewardParams};
pub use score::{
    RestingLevel, band_depth_weighted, level_weight, market_score, scoring_mid, share, side_score,
};
