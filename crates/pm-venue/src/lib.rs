//! The venue abstraction.
//!
//! The strategy and the order manager code against [`ExecutionVenue`] and the types in
//! [`types`], never against a vendor SDK. That boundary is what makes the paper and
//! replay venues cheap to build, and what contains SDK churn to one crate.

pub mod traits;
pub mod types;

pub use traits::ExecutionVenue;
pub use types::{
    CancelAck, CancelOutcome, CollateralSnapshot, ImmediateOutcome, OpenOrdersFilter,
    PlaceAck, PlaceRequest, SelfCrossBehaviour, TimeInForce, TradeStatus, TradesFilter,
    VenueCapabilities, VenueError, VenueErrorKind, VenueOrder, VenueOrderId, VenuePosition,
    VenueTrade,
};
