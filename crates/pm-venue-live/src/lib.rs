//! Live Polymarket venue.
//!
//! The only crate in the workspace that depends on `polymarket_client_sdk_v2`. It is
//! an anti-corruption layer: SDK types are translated into `pm-venue` domain types at
//! this boundary and nowhere else, so an SDK upgrade cannot ripple through the risk
//! engine, the order manager, or the strategy.
//!
//! By the same token this crate should contain no *logic* beyond mapping and error
//! classification. It is the one crate that cannot be unit-tested without a network,
//! which is exactly why nothing worth testing belongs in it.
//!
//! Currently holds only the credential flow; the execution venue and the market/user
//! feeds arrive in a later stage.

pub mod auth;

pub use auth::print_clob_credentials;
