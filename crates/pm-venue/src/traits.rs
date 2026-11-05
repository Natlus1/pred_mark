//! The venue trait.
//!
//! # Why object-safe
//!
//! The production venue is a stack of decorators --
//! `Journaling<RateLimited<CircuitBroken<Live>>>` -- composed at runtime from config,
//! and the mode (`live` / `paper` / `replay`) is a string in a config file. With
//! generics, each decorator would multiply the monomorphised type and leak a four-deep
//! nest into every signature in the order manager and the strategy; runtime selection
//! would force either three copies of the whole bot or a hand-written enum dispatcher,
//! which is a worse `dyn`.
//!
//! The cost is one `Box::pin` per call, in front of a network round trip measured in
//! tens of milliseconds. The hot path -- book update, signal, quote decision -- touches
//! no venue method at all.

use async_trait::async_trait;
use pm_core::ConditionId;

use crate::types::*;

/// Everything the order manager can ask a venue to do.
///
/// # Contract
///
/// Implementations must honour all of these, because the OMS's correctness rests on
/// them:
///
/// * `place` returning `Ok` means **the venue accepted the request**, not that the
///   order is resting. The authoritative "it is on the book" signal is the user
///   channel. A `PlaceAck` with [`ImmediateOutcome::Resting`] is strong evidence, but
///   the user channel is the arbiter.
/// * `place` returning an error whose determinacy is `Indeterminate` means the order
///   may or may not exist. The OMS will not release its reservation and will not
///   retry, so the implementation must not retry internally either.
/// * Cancelling an already-terminal order is `Ok(CancelOutcome::NotFound)`, never an
///   error.
/// * Every method must be cancel-safe at its await points: dropping the future must
///   not leave venue-side state the OMS cannot later discover via `open_orders`.
#[async_trait]
pub trait ExecutionVenue: Send + Sync + 'static {
    fn capabilities(&self) -> &VenueCapabilities;

    /// Signs if necessary and submits.
    ///
    /// `client_order_id` is the idempotency tag. Implementations must never retry this
    /// internally on an indeterminate failure -- a blind retry is how one order becomes
    /// two and a single fill becomes a double.
    async fn place(&self, request: PlaceRequest) -> Result<PlaceAck, VenueError>;

    async fn cancel(&self, order_id: VenueOrderId) -> Result<CancelAck, VenueError>;

    /// Cancels several orders in one request. Preferred under stress: one rate-limit
    /// token and one round trip instead of `n`.
    async fn cancel_batch(&self, order_ids: Vec<VenueOrderId>)
    -> Result<CancelAck, VenueError>;

    /// Cancels everything in one market.
    async fn cancel_market(&self, condition: &ConditionId) -> Result<CancelAck, VenueError>;

    /// The panic button.
    async fn cancel_all(&self) -> Result<CancelAck, VenueError>;

    async fn open_orders(
        &self,
        filter: OpenOrdersFilter,
    ) -> Result<Vec<VenueOrder>, VenueError>;

    async fn trades(&self, filter: TradesFilter) -> Result<Vec<VenueTrade>, VenueError>;

    /// On-chain settled positions. Lags fills, and is authoritative downward.
    async fn positions(&self) -> Result<Vec<VenuePosition>, VenueError>;

    async fn collateral(&self) -> Result<CollateralSnapshot, VenueError>;

    /// Dead-man-switch ping.
    ///
    /// Deliberately driven by the OMS's own health: if the order manager stalls we
    /// *stop* pinging and let the venue cancel for us. That converts our own liveness
    /// failure into a venue-enforced flat position without needing to successfully
    /// send anything -- which is exactly the situation where sending is likely to fail.
    async fn heartbeat(&self) -> Result<(), VenueError>;
}

/// Compile-time proof that the trait stays usable as `Arc<dyn ExecutionVenue>`.
///
/// A method that is not object-safe would otherwise break the decorator stack only at
/// the point of use, far from the change that caused it.
const _: () = {
    #[allow(dead_code)]
    fn assert_object_safe(venue: &dyn ExecutionVenue) -> &dyn ExecutionVenue {
        venue
    }
};
