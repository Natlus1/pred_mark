//! Venue request and response types.
//!
//! These are *our* types, not the SDK's. `pm-venue-live` translates between the two at
//! a single boundary, which is what keeps an SDK upgrade from rippling through the risk
//! engine and the order manager, and what makes the paper and replay venues cheap.

use std::fmt;

use pm_core::{
    ClientOrderId, ConditionId, Determinacy, Outcome, Price, Qty, Side, TokenId, Usdc,
    VenueTime,
};
use thiserror::Error;

/// How long an order stays working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeInForce {
    /// Rests until filled or cancelled.
    Gtc,
    /// Rests until an expiry expressed in **venue** time.
    ///
    /// Must already be skew-adjusted and shortened by a safety margin: an expiry
    /// computed in uncorrected local time can outlive our belief about it, leaving an
    /// order resting that we think is gone.
    Gtd { expires_at: VenueTime },
    /// Fills entirely and immediately, or not at all.
    Fok,
    /// Fills what it can immediately and cancels the rest.
    Fak,
}

impl TimeInForce {
    /// Whether this order can come to rest on the book.
    pub fn can_rest(self) -> bool {
        matches!(self, Self::Gtc | Self::Gtd { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceRequest {
    pub client_order_id: ClientOrderId,
    pub condition: ConditionId,
    pub token: TokenId,
    pub outcome: Outcome,
    pub side: Side,
    pub price: Price,
    pub size: Qty,
    pub tif: TimeInForce,
    /// Post-only intent.
    ///
    /// Polymarket has no native post-only, so this is enforced client-side: the gate
    /// refuses a marketable price and the venue re-checks. Recorded here so the
    /// intention survives into the journal.
    pub post_only: bool,
}

/// The venue's identifier for an order.
///
/// We compute this locally at signing time, **before** submitting. That is the single
/// most important decision in the order plumbing: it means a fill arriving on the user
/// channel ahead of the REST place-acknowledgement can still be correlated to a local
/// order, rather than becoming an orphan.
pub type VenueOrderId = pm_core::OrderHash;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceAck {
    pub client_order_id: ClientOrderId,
    pub order_id: VenueOrderId,
    /// What happened *synchronously*. Marketable limits, FOK and FAK can be wholly
    /// resolved inside the acknowledgement.
    pub immediate: ImmediateOutcome,
    pub venue_time: Option<VenueTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmediateOutcome {
    /// Resting on the book, nothing filled.
    Resting,
    /// Partly filled; the remainder rests.
    PartiallyFilledResting { filled: Qty, avg_price: Price },
    FilledCompletely { filled: Qty, avg_price: Price },
    /// A FOK that could not fill, or a FAK with no fill at all.
    Unfilled,
}

impl ImmediateOutcome {
    pub fn filled(self) -> Qty {
        match self {
            Self::PartiallyFilledResting { filled, .. }
            | Self::FilledCompletely { filled, .. } => filled,
            _ => Qty::ZERO,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelAck {
    pub results: Vec<(VenueOrderId, CancelOutcome)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Removed from the book. `removed` is what came off, which is **not** necessarily
    /// the unfilled remainder.
    Cancelled { removed: Qty },
    /// Already gone -- filled, expired, or previously cancelled, and the venue does not
    /// say which.
    ///
    /// Not an error, and emphatically not a synonym for "cancelled": treating it as one
    /// releases collateral for an order that may have filled.
    NotFound,
    /// The venue refused. The order may still be live.
    Refused { reason: String },
}

/// An order as the venue sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenueOrder {
    pub order_id: VenueOrderId,
    /// Present when the venue echoes our tag back.
    pub client_order_id: Option<ClientOrderId>,
    pub token: TokenId,
    pub side: Side,
    pub price: Price,
    pub original_size: Qty,
    /// Still working. The only number that matters for risk.
    pub remaining: Qty,
}

/// Where a trade sits in the venue's settlement lifecycle.
///
/// `Matched` is **not** terminal, and `Failed` reverses a fill. Treating a match as
/// final is the classic route to an oversell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeStatus {
    Matched,
    Mined,
    Confirmed,
    Retrying,
    Failed,
}

impl TradeStatus {
    /// Whether the shares may be counted toward sellable inventory.
    pub fn is_settled_enough_to_sell(self) -> bool {
        matches!(self, Self::Mined | Self::Confirmed)
    }

    pub fn is_reversal(self) -> bool {
        matches!(self, Self::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenueTrade {
    pub trade_id: pm_core::TradeId,
    pub order_id: VenueOrderId,
    pub token: TokenId,
    pub side: Side,
    pub price: Price,
    pub size: Qty,
    pub fee: Usdc,
    pub status: TradeStatus,
    /// Cumulative filled size for the owning order, when the venue supplies it.
    /// Applied with `max`, which makes re-delivery after a reconnect harmless.
    pub cumulative_filled: Option<Qty>,
    pub venue_time: Option<VenueTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenuePosition {
    pub token: TokenId,
    /// On-chain settled balance.
    pub size: Qty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollateralSnapshot {
    pub balance: Usdc,
    /// ERC-20 allowance granted to the exchange. A balance we have not approved is a
    /// balance we cannot trade.
    pub allowance: Usdc,
}

impl CollateralSnapshot {
    /// Usable collateral: the lesser of what we hold and what we have approved.
    pub fn usable(&self) -> Usdc {
        self.balance.min(self.allowance)
    }
}

/// What a venue implementation can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenueCapabilities {
    /// Polymarket: false. Every reprice is a cancel-replace, which destroys queue
    /// position, which is why the quote differ works so hard to avoid it.
    pub supports_amend: bool,
    pub supports_batch_cancel: bool,
    /// Polymarket: false. Post-only is enforced client-side.
    pub supports_post_only: bool,
    /// A dead-man switch that cancels our orders if we stop pinging.
    pub supports_dead_man_switch: bool,
    pub self_cross: SelfCrossBehaviour,
}

/// What the matching engine does when two of our own orders meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfCrossBehaviour {
    /// Polymarket. The engine matches us against ourselves, **including** via minting
    /// (`BUY YES` x `BUY NO`) and merging (`SELL` x `SELL`). There is no venue-side
    /// prevention whatsoever, so avoiding it is entirely our responsibility.
    MatchesSelfIncludingMintMerge,
    /// The incoming aggressor is rejected.
    RejectsTaker,
    /// The resting order is cancelled to make way.
    CancelsResting,
    /// Self-trades cannot occur.
    Prevented,
}

impl VenueCapabilities {
    /// Polymarket's capabilities, as observed.
    pub fn polymarket() -> Self {
        Self {
            supports_amend: false,
            supports_batch_cancel: true,
            supports_post_only: false,
            supports_dead_man_switch: true,
            self_cross: SelfCrossBehaviour::MatchesSelfIncludingMintMerge,
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A venue failure, classified by whether it took effect.
///
/// The [`Determinacy`] is the contract, not the HTTP status. Mapping a transport error
/// into the right classification is the most safety-critical code in the live venue,
/// because it alone decides whether a request may be retried and whether its
/// reservation may be released.
#[derive(Debug, Clone, Error)]
#[error("{kind:?} ({determinacy}): {message}")]
pub struct VenueError {
    pub kind: VenueErrorKind,
    pub determinacy: Determinacy,
    pub message: String,
    pub retry_after: Option<std::time::Duration>,
}

impl VenueError {
    /// A failure that provably never reached the matching engine.
    ///
    /// Reserve this for client-side validation, DNS failure, a refused connection, or
    /// an HTTP 4xx whose body parsed as an explicit venue rejection. An unparseable
    /// 4xx is **not** sufficient -- when in doubt, use [`Self::indeterminate`].
    pub fn definitely_not_applied(kind: VenueErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            determinacy: Determinacy::DefinitelyNotApplied,
            message: message.into(),
            retry_after: None,
        }
    }

    /// A failure whose effect is unknown. Timeouts, 5xx, a reset mid-flight.
    pub fn indeterminate(kind: VenueErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            determinacy: Determinacy::Indeterminate,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn with_retry_after(mut self, after: std::time::Duration) -> Self {
        self.retry_after = Some(after);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VenueErrorKind {
    Validation,
    InsufficientBalance,
    InsufficientAllowance,
    RateLimited,
    Geoblocked,
    Auth,
    MarketClosed,
    TickSizeChanged,
    Network,
    Timeout,
    Server,
    Serialization,
    Unknown,
}

impl fmt::Display for VenueErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

/// Filters for the read endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenOrdersFilter {
    pub condition: Option<ConditionId>,
    pub token: Option<TokenId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TradesFilter {
    pub condition: Option<ConditionId>,
    /// Only trades at or after this venue time.
    pub since: Option<VenueTime>,
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    #[test]
    fn a_matched_trade_is_not_settled_enough_to_sell() {
        assert!(!TradeStatus::Matched.is_settled_enough_to_sell());
        assert!(TradeStatus::Mined.is_settled_enough_to_sell());
        assert!(TradeStatus::Confirmed.is_settled_enough_to_sell());
        assert!(!TradeStatus::Retrying.is_settled_enough_to_sell());
        assert!(TradeStatus::Failed.is_reversal());
    }

    #[test]
    fn usable_collateral_is_bounded_by_the_allowance() {
        // A balance we have not approved is a balance we cannot trade.
        let snapshot = CollateralSnapshot {
            balance: Usdc::exact(dec!(1000)),
            allowance: Usdc::exact(dec!(250)),
        };
        assert_eq!(snapshot.usable().get(), dec!(250));
    }

    #[test]
    fn polymarket_matches_self_including_mint_and_merge() {
        let capabilities = VenueCapabilities::polymarket();
        assert_eq!(
            capabilities.self_cross,
            SelfCrossBehaviour::MatchesSelfIncludingMintMerge
        );
        // No amend means every reprice costs queue position.
        assert!(!capabilities.supports_amend);
        assert!(!capabilities.supports_post_only);
    }

    #[test]
    fn only_resting_order_types_can_come_to_rest() {
        assert!(TimeInForce::Gtc.can_rest());
        assert!(TimeInForce::Gtd { expires_at: VenueTime::from_millis(1) }.can_rest());
        assert!(!TimeInForce::Fok.can_rest());
        assert!(!TimeInForce::Fak.can_rest());
    }

    #[test]
    fn error_constructors_set_the_classification_that_governs_retries() {
        let definite =
            VenueError::definitely_not_applied(VenueErrorKind::Validation, "bad tick");
        assert!(definite.determinacy.safe_to_retry_non_idempotent());
        assert!(definite.determinacy.safe_to_release());

        let unknown = VenueError::indeterminate(VenueErrorKind::Timeout, "no response");
        assert!(!unknown.determinacy.safe_to_retry_non_idempotent());
        assert!(!unknown.determinacy.safe_to_release());
        // A cancel is idempotent, so retrying an uncertain one is both safe and wanted.
        assert!(unknown.determinacy.safe_to_retry_idempotent());
    }
}
