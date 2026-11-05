//! The order lifecycle state machine.
//!
//! # Why the states are shaped this way
//!
//! `PartiallyFilled` is deliberately **not** a state. It is derived from
//! `Live + filled > 0`. Keeping fill progress orthogonal to the placement protocol
//! stops the transition table doubling in size for no benefit: every event that can
//! happen to a partially filled order can happen to an unfilled one, and vice versa.
//!
//! `Unknown` ranks **above** `Live`. Once we do not know whether an order exists, a
//! late "it is live" message must not reassure us; only hard evidence -- a terminal
//! event, or a reconcile that positively identifies it -- may resolve the uncertainty.
//!
//! # Absorption
//!
//! Out-of-order WebSocket delivery is made harmless by ranking: a transition to a rank
//! at or below the current one is dropped. `Terminal` is absorbing, so a late
//! `OrderLive` cannot resurrect a cancelled order.
//!
//! The one thing that is applied **even to terminal orders** is fill accounting. If
//! money moved, it moved, regardless of what we believed about the order at the time.

use pm_core::{AlarmCode, ClientOrderId, Determinacy, OrderHash, Qty, TradeId};

use crate::ledger::ReservationId;

/// Protocol state. See the module docs for why `PartiallyFilled` is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lifecycle {
    /// Gate approved, resources reserved, not yet signed.
    Intent,
    /// Being signed. CPU-bound and local.
    Signing,
    /// Sent to the venue; no acknowledgement yet.
    Submitted,
    /// Confirmed resting on the book.
    Live,
    /// A cancel has been dispatched. **The reservation is still held**, and the order
    /// still counts for self-cross purposes.
    CancelRequested,
    /// We do not know whether this order exists.
    Unknown(UnknownCause),
    Terminal(TerminalState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownCause {
    /// A place returned an indeterminate error.
    PlaceIndeterminate,
    /// A cancel returned an indeterminate error.
    CancelIndeterminate,
    /// A cancel acknowledged `NotFound`, which means *gone*, cause unspecified.
    CancelNotFound,
    /// No response within the dispatch deadline.
    DispatchTimeout,
    /// A feed gap means we may have missed this order's events.
    FeedGap,
    /// Reconciliation could not classify it.
    ReconcileAmbiguous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalState {
    Filled,
    Canceled,
    Expired,
    Rejected(RejectReason),
    /// Unresolvable for too long. Releases resources but trips a breaker, because an
    /// order we can neither see nor cancel is uncontrolled risk.
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    Gate(String),
    Signing,
    Venue(String),
    KillSwitch,
    /// Shed because a dispatch queue was full. Always safe: we simply did not quote.
    Backpressure,
}

/// Flattened state for reporting and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OrderState {
    Intent,
    Signing,
    Submitted,
    Live,
    PartiallyFilled,
    CancelRequested,
    Unknown,
    Filled,
    Canceled,
    Expired,
    Rejected,
    Abandoned,
}

/// Absorption rank. A transition to a rank at or below the current one is dropped.
pub fn rank(lifecycle: &Lifecycle) -> u8 {
    match lifecycle {
        Lifecycle::Intent => 0,
        Lifecycle::Signing => 1,
        Lifecycle::Submitted => 2,
        Lifecycle::Live => 3,
        Lifecycle::CancelRequested => 4,
        // Above Live on purpose: uncertainty must not be undone by a stale reassurance.
        Lifecycle::Unknown(_) => 5,
        Lifecycle::Terminal(_) => 9,
    }
}

/// Everything that can happen to an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    GateApproved,
    GateRejected(String),
    SignOk(OrderHash),
    SignErr,
    /// The venue accepted the order and it is resting.
    PlaceAckResting,
    /// Accepted and immediately (partly) filled.
    PlaceAckFilled { filled: Qty, complete: bool },
    /// A fill-or-kill / fill-and-kill that did not fill.
    PlaceAckUnfilled,
    PlaceErr {
        determinacy: Determinacy,
        reason: String,
    },
    /// The user channel says the order is resting.
    OrderLive { remaining: Qty },
    Fill {
        trade_id: TradeId,
        qty: Qty,
        /// Venue-supplied cumulative figure where available. Applied with `max`, which
        /// is idempotent under re-delivery; otherwise the trade id dedupes.
        cumulative: Option<Qty>,
    },
    /// A matched trade the venue subsequently failed. Reverses a fill.
    FillReversed { trade_id: TradeId, qty: Qty },
    OrderCancelled { remaining: Qty },
    OrderExpired { remaining: Qty },
    CancelIntent,
    CancelAckCancelled { remaining: Qty },
    /// Gone -- but filled, expired or already cancelled, the venue does not say which.
    CancelAckNotFound,
    CancelAckRefused,
    CancelErr { determinacy: Determinacy },
    DispatchTimeout,
    ReconcileSeenOpen { remaining: Qty },
    ReconcileAbsent { traded: Qty },
    MarketResolved,
    FeedGap,
    KillSwitch,
}

/// What the OMS must do as a result of a transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Release the whole outstanding reservation.
    ReleaseReservation,
    /// Release a specific amount (the unfilled remainder).
    ReleaseRemainder(Qty),
    /// Promote the reservation from in-flight to open.
    MarkReservationOpen,
    /// Bind the venue hash to our client order id **before** submitting, so a fill
    /// arriving ahead of the place-ack can still be correlated.
    BindHash(OrderHash),
    /// Drop the order from the self-cross book. Only ever on a terminal transition.
    RemoveFromSelfCross,
    /// Dispatch the signing job.
    Sign,
    /// Dispatch the order.
    Submit,
    /// Dispatch a cancel on the fast lane.
    DispatchCancel,
    /// A cancel was requested while the place was still in flight. Hold it until the
    /// ack lands, or we would cancel a hash the venue has not seen.
    QueueCancelUntilAck,
    /// Apply a fill to position and ledger.
    ApplyFill { trade_id: TradeId, qty: Qty },
    /// Undo a previously applied fill.
    ReverseFill { trade_id: TradeId, qty: Qty },
    /// Ask the reconciler to resolve this order out of band.
    RequestReconcile,
    Alarm(AlarmCode),
    /// Arm the dispatch watchdog.
    ArmWatchdog,
    /// Disarm it.
    ClearWatchdog,
}

/// One order's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRecord {
    pub cloid: ClientOrderId,
    pub hash: Option<OrderHash>,
    pub lifecycle: Lifecycle,
    pub size: Qty,
    /// Monotone non-decreasing.
    pub filled: Qty,
    /// Removed from the book by cancel or expiry.
    pub removed: Qty,
    pub reservation: Option<ReservationId>,
    /// Trade ids already applied, for re-delivery dedupe.
    pub applied_trades: Vec<TradeId>,
    /// Set when a cancel is requested before the place has been acknowledged.
    pub cancel_pending_on_ack: bool,
    pub cancel_attempts: u8,
}

impl OrderRecord {
    pub fn new(cloid: ClientOrderId, size: Qty, reservation: ReservationId) -> Self {
        Self {
            cloid,
            hash: None,
            lifecycle: Lifecycle::Intent,
            size,
            filled: Qty::ZERO,
            removed: Qty::ZERO,
            reservation: Some(reservation),
            applied_trades: Vec::new(),
            cancel_pending_on_ack: false,
            cancel_attempts: 0,
        }
    }

    /// Size still working at the venue.
    pub fn remaining(&self) -> Qty {
        self.size
            .saturating_sub(self.filled)
            .saturating_sub(self.removed)
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::Terminal(_))
    }

    /// The flattened view, deriving `PartiallyFilled` rather than storing it.
    pub fn state(&self) -> OrderState {
        match (&self.lifecycle, self.filled.is_zero()) {
            (Lifecycle::Intent, _) => OrderState::Intent,
            (Lifecycle::Signing, _) => OrderState::Signing,
            (Lifecycle::Submitted, _) => OrderState::Submitted,
            (Lifecycle::Live, true) => OrderState::Live,
            (Lifecycle::Live, false) => OrderState::PartiallyFilled,
            (Lifecycle::CancelRequested, _) => OrderState::CancelRequested,
            (Lifecycle::Unknown(_), _) => OrderState::Unknown,
            (Lifecycle::Terminal(TerminalState::Filled), _) => OrderState::Filled,
            (Lifecycle::Terminal(TerminalState::Canceled), _) => OrderState::Canceled,
            (Lifecycle::Terminal(TerminalState::Expired), _) => OrderState::Expired,
            (Lifecycle::Terminal(TerminalState::Rejected(_)), _) => OrderState::Rejected,
            (Lifecycle::Terminal(TerminalState::Abandoned), _) => OrderState::Abandoned,
        }
    }

    /// The arithmetic invariant: `size == filled + removed + remaining`.
    ///
    /// Violated most easily on the partial-fill-then-cancel path, because a cancel
    /// acknowledgement reports the amount *removed from the book*, not the amount
    /// unfilled.
    pub fn invariant_holds(&self) -> bool {
        self.filled.get() + self.removed.get() <= self.size.get()
    }

    fn record_fill(&mut self, trade_id: &TradeId, qty: Qty, cumulative: Option<Qty>) -> bool {
        if self.applied_trades.contains(trade_id) {
            return false;
        }
        self.applied_trades.push(trade_id.clone());
        self.filled = match cumulative {
            // `max` rather than `+=`: idempotent under re-delivery after a reconnect.
            Some(total) => self.filled.max(total),
            None => self.filled + qty,
        };
        self.reconcile_removed();
        true
    }

    /// Restores `size == filled + removed + remaining` after a fill.
    ///
    /// The case that needs this: a cancel acknowledgement reports the amount *removed
    /// from the book*, and we believe the whole remainder is gone -- then a late fill
    /// arrives showing part of it actually traded. The fill wins, because money moved;
    /// the cancel's accounting was simply optimistic about what it took off the book.
    fn reconcile_removed(&mut self) {
        let headroom = self.size.saturating_sub(self.filled);
        if self.removed > headroom {
            self.removed = headroom;
        }
    }
}

/// Applies an event, returning the effects the OMS must carry out.
///
/// Pure: no I/O, no clock, no allocation beyond the effect list, so the whole table is
/// exhaustively testable.
pub fn apply(record: &mut OrderRecord, event: Event) -> Vec<Effect> {
    use Lifecycle::*;

    // Fill accounting is applied even on terminal orders. If money moved, it moved,
    // whatever we believed about the order's state at the time.
    if let Event::Fill {
        ref trade_id,
        qty,
        cumulative,
    } = event
        && record.is_terminal()
    {
        return if record.record_fill(trade_id, qty, cumulative) {
            vec![
                Effect::ApplyFill {
                    trade_id: trade_id.clone(),
                    qty,
                },
                Effect::Alarm(AlarmCode::UnexplainedFill),
            ]
        } else {
            Vec::new()
        };
    }

    // Everything else bounces off a terminal order.
    if record.is_terminal() {
        return Vec::new();
    }

    match (&record.lifecycle, event) {
        // --- Intent ---
        (Intent, Event::GateApproved) => {
            record.lifecycle = Signing;
            vec![Effect::Sign, Effect::ArmWatchdog]
        }
        (Intent, Event::GateRejected(reason)) => {
            terminate(record, TerminalState::Rejected(RejectReason::Gate(reason)))
        }

        // --- Signing ---
        (Signing, Event::SignOk(hash)) => {
            record.hash = Some(hash.clone());
            record.lifecycle = Submitted;
            // Bind BEFORE submitting: this is what lets a fill that arrives ahead of
            // the place-ack be correlated to a local order at all.
            vec![Effect::BindHash(hash), Effect::Submit, Effect::ArmWatchdog]
        }
        (Signing, Event::SignErr) => {
            terminate(record, TerminalState::Rejected(RejectReason::Signing))
        }
        (Signing, Event::DispatchTimeout) => {
            let mut effects =
                terminate(record, TerminalState::Rejected(RejectReason::Signing));
            // Signing is local and CPU-bound; a timeout means the signer is wedged.
            effects.push(Effect::Alarm(AlarmCode::AbandonedOrder));
            effects
        }

        // --- Submitted ---
        (Submitted, Event::PlaceAckResting) => {
            record.lifecycle = Live;
            let mut effects = vec![Effect::MarkReservationOpen, Effect::ClearWatchdog];
            if record.cancel_pending_on_ack {
                record.cancel_pending_on_ack = false;
                record.lifecycle = CancelRequested;
                effects.push(Effect::DispatchCancel);
            }
            effects
        }
        (Submitted, Event::PlaceAckFilled { filled, complete }) => {
            let trade_id = TradeId::new(format!("ack-{}", record.cloid));
            let applied = record.record_fill(&trade_id, filled, None);
            let mut effects = vec![Effect::ClearWatchdog];
            if applied {
                effects.push(Effect::ApplyFill {
                    trade_id,
                    qty: filled,
                });
            }
            if complete {
                effects.extend(terminate(record, TerminalState::Filled));
            } else {
                record.lifecycle = Live;
                effects.push(Effect::MarkReservationOpen);
            }
            effects
        }
        (Submitted, Event::PlaceAckUnfilled) => terminate(record, TerminalState::Canceled),
        (
            Submitted,
            Event::PlaceErr {
                determinacy: Determinacy::DefinitelyNotApplied,
                reason,
            },
        ) => terminate(record, TerminalState::Rejected(RejectReason::Venue(reason))),
        (Submitted, Event::PlaceErr { .. }) => {
            // Indeterminate: the order may or may not exist. Hold the reservation, keep
            // it in the self-cross book, and let the reconciler decide.
            record.lifecycle = Unknown(UnknownCause::PlaceIndeterminate);
            vec![Effect::RequestReconcile, Effect::Alarm(AlarmCode::AbandonedOrder)]
        }
        (Submitted, Event::OrderLive { remaining }) => {
            record.lifecycle = Live;
            let mut effects = vec![Effect::MarkReservationOpen];
            if let Some(alarm) = reconcile_remaining(record, remaining) {
                effects.push(Effect::Alarm(alarm));
            }
            effects
        }
        (Submitted, Event::CancelIntent) => {
            // Do NOT dispatch yet: the venue has not seen this hash, so a cancel would
            // return NotFound and then the place would land uncancellable.
            record.cancel_pending_on_ack = true;
            vec![Effect::QueueCancelUntilAck]
        }

        // --- Live ---
        (Live, Event::Fill { trade_id, qty, cumulative }) => {
            if !record.record_fill(&trade_id, qty, cumulative) {
                return Vec::new();
            }
            let mut effects = vec![Effect::ApplyFill {
                trade_id,
                qty,
            }];
            if record.filled >= record.size {
                effects.extend(terminate(record, TerminalState::Filled));
            }
            effects
        }
        (Live, Event::CancelIntent) => {
            record.lifecycle = CancelRequested;
            // The reservation stays held: the cancel may be refused.
            vec![Effect::DispatchCancel, Effect::ArmWatchdog]
        }
        (Live, Event::OrderCancelled { remaining }) => {
            record.removed = remaining;
            let mut effects = terminate(record, TerminalState::Canceled);
            // We did not ask for this: a dead-man switch fired, or an operator acted.
            effects.push(Effect::Alarm(AlarmCode::ExternalCancel));
            effects
        }
        (Live, Event::OrderExpired { remaining }) => {
            record.removed = remaining;
            terminate(record, TerminalState::Expired)
        }
        (Live, Event::ReconcileSeenOpen { remaining }) => {
            // Reconciliation corrects a live order too, not only an unknown one: a
            // periodic sweep is how a missed fill is discovered at all.
            reconcile_remaining(record, remaining)
                .map(|alarm| vec![Effect::Alarm(alarm)])
                .unwrap_or_default()
        }
        (Live, Event::ReconcileAbsent { traded }) => {
            if traded >= record.size {
                record.filled = record.size;
                terminate(record, TerminalState::Filled)
            } else {
                record.filled = record.filled.max(traded);
                record.removed = record.remaining();
                let mut effects = terminate(record, TerminalState::Canceled);
                effects.push(Effect::Alarm(AlarmCode::InferredCancel));
                effects
            }
        }
        (Live, Event::MarketResolved) => terminate(record, TerminalState::Canceled),
        (Live, Event::FeedGap) => {
            record.lifecycle = Unknown(UnknownCause::FeedGap);
            vec![Effect::RequestReconcile]
        }
        (Live, Event::PlaceErr { reason, .. }) => {
            // A reject arriving after we believed the order live means our ack parsing
            // is wrong. Release only the unfilled remainder; fills are never undone.
            let remainder = record.remaining();
            record.lifecycle = Terminal(TerminalState::Rejected(RejectReason::Venue(reason)));
            vec![
                Effect::ReleaseRemainder(remainder),
                Effect::RemoveFromSelfCross,
                Effect::Alarm(AlarmCode::RejectAfterLive),
            ]
        }

        // --- CancelRequested ---
        (CancelRequested, Event::CancelAckCancelled { remaining }) => {
            record.removed = remaining;
            terminate(record, TerminalState::Canceled)
        }
        (CancelRequested, Event::CancelAckNotFound) => {
            // NotFound means gone -- filled, expired, or already cancelled -- and the
            // venue does not say which. Releasing here is how you free collateral for
            // an order that actually filled, and then oversell. Hold and reconcile.
            record.lifecycle = Unknown(UnknownCause::CancelNotFound);
            vec![Effect::RequestReconcile]
        }
        (CancelRequested, Event::CancelAckRefused) => {
            // Stay in `CancelRequested`. The venue refused *this attempt*; our intent
            // to cancel is unchanged, so downgrading to `Live` would both misdescribe
            // the order and let a genuinely stale event lower its rank afterwards.
            record.cancel_attempts += 1;
            if record.cancel_attempts >= 3 {
                vec![
                    Effect::Alarm(AlarmCode::AbandonedOrder),
                    Effect::DispatchCancel,
                ]
            } else {
                vec![Effect::DispatchCancel]
            }
        }
        (CancelRequested, Event::Fill { trade_id, qty, cumulative }) => {
            // The fill beat our cancel.
            if !record.record_fill(&trade_id, qty, cumulative) {
                return Vec::new();
            }
            let mut effects = vec![Effect::ApplyFill { trade_id, qty }];
            if record.filled >= record.size {
                effects.extend(terminate(record, TerminalState::Filled));
            }
            effects
        }
        (CancelRequested, Event::OrderCancelled { remaining }) => {
            // The user channel beat the REST ack.
            record.removed = remaining;
            terminate(record, TerminalState::Canceled)
        }
        (
            CancelRequested,
            Event::CancelErr {
                determinacy: Determinacy::Indeterminate,
            },
        ) => {
            record.cancel_attempts += 1;
            if record.cancel_attempts >= 5 {
                record.lifecycle = Unknown(UnknownCause::CancelIndeterminate);
                vec![Effect::RequestReconcile, Effect::Alarm(AlarmCode::AbandonedOrder)]
            } else {
                vec![Effect::DispatchCancel]
            }
        }
        (CancelRequested, Event::DispatchTimeout) => {
            record.lifecycle = Unknown(UnknownCause::CancelIndeterminate);
            vec![Effect::RequestReconcile]
        }

        // --- Unknown ---
        (Unknown(_), Event::ReconcileSeenOpen { remaining }) => {
            record.lifecycle = Live;
            let mut effects = vec![Effect::MarkReservationOpen];
            if let Some(alarm) = reconcile_remaining(record, remaining) {
                effects.push(Effect::Alarm(alarm));
            }
            effects
        }
        (Unknown(_), Event::ReconcileAbsent { traded }) => {
            if traded >= record.size {
                record.filled = record.size;
                terminate(record, TerminalState::Filled)
            } else {
                record.filled = record.filled.max(traded);
                record.removed = record.remaining();
                let mut effects = terminate(record, TerminalState::Canceled);
                effects.push(Effect::Alarm(AlarmCode::InferredCancel));
                effects
            }
        }
        (Unknown(_), Event::KillSwitch) => {
            let mut effects = terminate(record, TerminalState::Abandoned);
            effects.push(Effect::Alarm(AlarmCode::AbandonedOrder));
            effects
        }

        // --- Universal ---
        (_, Event::KillSwitch) => {
            terminate(record, TerminalState::Rejected(RejectReason::KillSwitch))
        }
        (_, Event::MarketResolved) => terminate(record, TerminalState::Canceled),
        (_, Event::FillReversed { trade_id, qty }) => {
            record.applied_trades.retain(|id| id != &trade_id);
            record.filled = record.filled.saturating_sub(qty);
            vec![Effect::ReverseFill { trade_id, qty }]
        }
        (_, Event::Fill { trade_id, qty, cumulative }) => {
            if !record.record_fill(&trade_id, qty, cumulative) {
                return Vec::new();
            }
            vec![Effect::ApplyFill { trade_id, qty }]
        }

        // Anything not named above is a late or out-of-order event for this state, and
        // is dropped by absorption rather than mishandled.
        _ => Vec::new(),
    }
}

fn terminate(record: &mut OrderRecord, terminal: TerminalState) -> Vec<Effect> {
    record.lifecycle = Lifecycle::Terminal(terminal);
    vec![
        Effect::ReleaseReservation,
        Effect::RemoveFromSelfCross,
        Effect::ClearWatchdog,
    ]
}

/// Reconciles a venue-reported remaining size against our own arithmetic.
fn reconcile_remaining(record: &mut OrderRecord, remaining: Qty) -> Option<AlarmCode> {
    let implied_removed = record
        .size
        .saturating_sub(remaining)
        .saturating_sub(record.filled);

    if remaining > record.remaining() {
        // Remaining can only shrink. Growth means corrupt data, and we must never let a
        // data error increase our capacity.
        return Some(AlarmCode::UnexplainedFill);
    }
    record.removed = implied_removed;
    None
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn cloid(counter: u64) -> ClientOrderId {
        ClientOrderId {
            process_nonce: 1,
            counter,
        }
    }

    fn qty(raw: rust_decimal::Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn record() -> OrderRecord {
        OrderRecord::new(cloid(1), qty(dec!(100)), ReservationId(1))
    }

    /// Drives a record to `Live` the normal way.
    fn live_record() -> OrderRecord {
        let mut record = record();
        apply(&mut record, Event::GateApproved);
        apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));
        apply(&mut record, Event::PlaceAckResting);
        assert_eq!(record.lifecycle, Lifecycle::Live);
        record
    }

    #[test]
    fn the_happy_path_reaches_live_and_binds_the_hash_before_submitting() {
        let mut record = record();

        assert_eq!(
            apply(&mut record, Event::GateApproved),
            vec![Effect::Sign, Effect::ArmWatchdog]
        );

        let effects = apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));
        // Binding must precede submission, or a fill arriving before the ack cannot be
        // correlated to any local order.
        assert_eq!(effects[0], Effect::BindHash(OrderHash::new("0xabc")));
        assert_eq!(effects[1], Effect::Submit);
        assert_eq!(record.hash, Some(OrderHash::new("0xabc")));

        apply(&mut record, Event::PlaceAckResting);
        assert_eq!(record.state(), OrderState::Live);
    }

    #[test]
    fn partially_filled_is_derived_rather_than_stored() {
        let mut record = live_record();
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(30)),
                cumulative: Some(qty(dec!(30))),
            },
        );

        assert_eq!(record.lifecycle, Lifecycle::Live);
        assert_eq!(record.state(), OrderState::PartiallyFilled);
        assert_eq!(record.remaining().get(), dec!(70));
        assert!(record.invariant_holds());
    }

    #[test]
    fn a_fill_arriving_before_the_place_ack_is_still_correlated() {
        // The hash is bound at signing time, so this fill has a home even though the
        // REST call has not returned.
        let mut record = record();
        apply(&mut record, Event::GateApproved);
        apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));
        assert_eq!(record.lifecycle, Lifecycle::Submitted);

        let effects = apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(40)),
                cumulative: None,
            },
        );

        assert!(matches!(effects[0], Effect::ApplyFill { .. }));
        assert_eq!(record.filled.get(), dec!(40));
    }

    #[test]
    fn re_delivered_fills_are_deduplicated_by_trade_id() {
        let mut record = live_record();
        let fill = Event::Fill {
            trade_id: TradeId::new("t1"),
            qty: qty(dec!(30)),
            cumulative: None,
        };

        apply(&mut record, fill.clone());
        let second = apply(&mut record, fill);

        assert!(second.is_empty(), "a re-delivered fill must do nothing");
        assert_eq!(record.filled.get(), dec!(30));
    }

    #[test]
    fn a_cumulative_figure_is_applied_with_max_so_reordering_is_harmless() {
        let mut record = live_record();
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t2"),
                qty: qty(dec!(20)),
                cumulative: Some(qty(dec!(50))),
            },
        );
        assert_eq!(record.filled.get(), dec!(50));

        // An older cumulative arriving late must not rewind our accounting.
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(30)),
                cumulative: Some(qty(dec!(30))),
            },
        );
        assert_eq!(record.filled.get(), dec!(50), "filled is monotone");
    }

    #[test]
    fn a_cancel_requested_before_the_ack_is_queued_not_dispatched() {
        // Cancelling a hash the venue has not seen returns NotFound, and then the place
        // lands and we hold an order we cannot cancel.
        let mut record = record();
        apply(&mut record, Event::GateApproved);
        apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));

        let effects = apply(&mut record, Event::CancelIntent);
        assert_eq!(effects, vec![Effect::QueueCancelUntilAck]);
        assert!(record.cancel_pending_on_ack);
        assert_eq!(record.lifecycle, Lifecycle::Submitted);

        // Once the ack lands, the queued cancel goes out immediately.
        let effects = apply(&mut record, Event::PlaceAckResting);
        assert!(effects.contains(&Effect::DispatchCancel));
        assert_eq!(record.lifecycle, Lifecycle::CancelRequested);
    }

    #[test]
    fn cancel_not_found_does_not_release_because_the_order_may_have_filled() {
        // The single most dangerous shortcut in an OMS: treating NotFound as cancelled
        // frees collateral for an order that actually filled, and then oversells.
        let mut record = live_record();
        apply(&mut record, Event::CancelIntent);

        let effects = apply(&mut record, Event::CancelAckNotFound);

        assert_eq!(record.lifecycle, Lifecycle::Unknown(UnknownCause::CancelNotFound));
        assert!(
            !effects.contains(&Effect::ReleaseReservation),
            "the reservation must be held until reconciliation says what happened"
        );
        assert!(effects.contains(&Effect::RequestReconcile));
    }

    #[test]
    fn a_fill_that_beats_the_cancel_wins() {
        let mut record = live_record();
        apply(&mut record, Event::CancelIntent);

        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(100)),
                cumulative: Some(qty(dec!(100))),
            },
        );
        assert_eq!(record.state(), OrderState::Filled);

        // The cancel ack arriving afterwards is absorbed.
        let late = apply(&mut record, Event::CancelAckCancelled { remaining: qty(dec!(100)) });
        assert!(late.is_empty());
        assert_eq!(record.state(), OrderState::Filled);
    }

    #[test]
    fn terminal_is_absorbing_so_a_late_order_live_cannot_resurrect() {
        let mut record = live_record();
        apply(&mut record, Event::OrderCancelled { remaining: qty(dec!(100)) });
        assert_eq!(record.state(), OrderState::Canceled);

        let late = apply(&mut record, Event::OrderLive { remaining: qty(dec!(100)) });
        assert!(late.is_empty());
        assert_eq!(record.state(), OrderState::Canceled);
    }

    #[test]
    fn money_that_moved_is_recorded_even_on_a_terminal_order() {
        // Absorption protects state, not accounting. A fill on an order we believed
        // cancelled still moved real money.
        let mut record = live_record();
        apply(&mut record, Event::OrderCancelled { remaining: qty(dec!(100)) });

        let effects = apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("late"),
                qty: qty(dec!(25)),
                cumulative: None,
            },
        );

        assert!(matches!(effects[0], Effect::ApplyFill { .. }));
        assert!(effects.contains(&Effect::Alarm(AlarmCode::UnexplainedFill)));
        assert_eq!(record.filled.get(), dec!(25));

        // The cancel claimed the whole 100 came off the book, but 25 of it traded.
        // The fill wins and `removed` gives way, keeping the arithmetic consistent.
        assert_eq!(record.removed.get(), dec!(75));
        assert!(record.invariant_holds());
    }

    #[test]
    fn an_indeterminate_place_holds_the_reservation() {
        let mut record = record();
        apply(&mut record, Event::GateApproved);
        apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));

        let effects = apply(
            &mut record,
            Event::PlaceErr {
                determinacy: Determinacy::Indeterminate,
                reason: "timeout".into(),
            },
        );

        assert_eq!(
            record.lifecycle,
            Lifecycle::Unknown(UnknownCause::PlaceIndeterminate)
        );
        assert!(!effects.contains(&Effect::ReleaseReservation));
        assert!(effects.contains(&Effect::RequestReconcile));
    }

    #[test]
    fn a_definite_rejection_releases_immediately() {
        let mut record = record();
        apply(&mut record, Event::GateApproved);
        apply(&mut record, Event::SignOk(OrderHash::new("0xabc")));

        let effects = apply(
            &mut record,
            Event::PlaceErr {
                determinacy: Determinacy::DefinitelyNotApplied,
                reason: "bad tick".into(),
            },
        );

        assert_eq!(record.state(), OrderState::Rejected);
        assert!(effects.contains(&Effect::ReleaseReservation));
        assert!(effects.contains(&Effect::RemoveFromSelfCross));
    }

    #[test]
    fn unknown_outranks_live_so_a_stale_reassurance_is_ignored() {
        assert!(rank(&Lifecycle::Unknown(UnknownCause::FeedGap)) > rank(&Lifecycle::Live));
        assert!(rank(&Lifecycle::Terminal(TerminalState::Filled)) > rank(&Lifecycle::Unknown(UnknownCause::FeedGap)));
    }

    #[test]
    fn reconciliation_resolves_an_unknown_order_both_ways() {
        // Seen open: back to Live.
        let mut record = live_record();
        apply(&mut record, Event::FeedGap);
        assert_eq!(record.state(), OrderState::Unknown);
        apply(&mut record, Event::ReconcileSeenOpen { remaining: qty(dec!(100)) });
        assert_eq!(record.state(), OrderState::Live);

        // Absent with full trades: it filled.
        let mut record = live_record();
        apply(&mut record, Event::FeedGap);
        apply(&mut record, Event::ReconcileAbsent { traded: qty(dec!(100)) });
        assert_eq!(record.state(), OrderState::Filled);

        // Absent with partial trades: the remainder left the book.
        let mut record = live_record();
        apply(&mut record, Event::FeedGap);
        let effects = apply(&mut record, Event::ReconcileAbsent { traded: qty(dec!(30)) });
        assert_eq!(record.state(), OrderState::Canceled);
        assert_eq!(record.filled.get(), dec!(30));
        assert!(effects.contains(&Effect::Alarm(AlarmCode::InferredCancel)));
        assert!(record.invariant_holds());
    }

    #[test]
    fn a_reject_after_live_releases_only_the_unfilled_remainder() {
        let mut record = live_record();
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(40)),
                cumulative: Some(qty(dec!(40))),
            },
        );

        let effects = apply(
            &mut record,
            Event::PlaceErr {
                determinacy: Determinacy::DefinitelyNotApplied,
                reason: "late reject".into(),
            },
        );

        assert!(effects.contains(&Effect::ReleaseRemainder(qty(dec!(60)))));
        assert!(effects.contains(&Effect::Alarm(AlarmCode::RejectAfterLive)));
        assert_eq!(record.filled.get(), dec!(40), "fills are never undone");
    }

    #[test]
    fn a_reversed_fill_rewinds_the_accounting_and_allows_reapplication() {
        let mut record = live_record();
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(40)),
                cumulative: None,
            },
        );
        assert_eq!(record.filled.get(), dec!(40));

        apply(
            &mut record,
            Event::FillReversed {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(40)),
            },
        );

        assert_eq!(record.filled, Qty::ZERO);
        assert!(
            !record.applied_trades.contains(&TradeId::new("t1")),
            "the trade id must be forgotten so a re-send can be applied"
        );
    }

    #[test]
    fn remaining_can_only_shrink_and_growth_raises_an_alarm() {
        // Never let a data error increase our capacity.
        let mut record = live_record();
        apply(
            &mut record,
            Event::Fill {
                trade_id: TradeId::new("t1"),
                qty: qty(dec!(60)),
                cumulative: Some(qty(dec!(60))),
            },
        );

        let effects = apply(&mut record, Event::ReconcileSeenOpen { remaining: qty(dec!(90)) });
        assert!(effects.contains(&Effect::Alarm(AlarmCode::UnexplainedFill)));
        assert_eq!(record.remaining().get(), dec!(40), "unchanged");
    }

    #[test]
    fn a_refused_cancel_keeps_the_order_in_cancel_requested() {
        // The venue refused this attempt, but our intent to cancel is unchanged.
        // Downgrading to Live would misdescribe the order and would let a genuinely
        // stale event lower its rank afterwards.
        let mut record = live_record();
        apply(&mut record, Event::CancelIntent);

        let effects = apply(&mut record, Event::CancelAckRefused);

        assert_eq!(record.lifecycle, Lifecycle::CancelRequested);
        assert_eq!(record.cancel_attempts, 1);
        assert!(effects.contains(&Effect::DispatchCancel));

        // Repeated refusals escalate rather than silently spinning.
        apply(&mut record, Event::CancelAckRefused);
        let effects = apply(&mut record, Event::CancelAckRefused);
        assert!(effects.contains(&Effect::Alarm(AlarmCode::AbandonedOrder)));
    }

    #[test]
    fn a_resolved_market_terminates_an_order_from_any_state() {
        for mut record in [record(), live_record()] {
            apply(&mut record, Event::MarketResolved);
            assert!(record.is_terminal());
        }
    }

    /// Every `(state, event)` pair must be handled -- either with a transition or by a
    /// deliberate absorption -- and must never leave the arithmetic invariant broken.
    #[test]
    fn every_state_event_pair_is_handled_without_breaking_the_invariant() {
        let states: Vec<fn() -> OrderRecord> = vec![
            record,
            || {
                let mut r = record();
                apply(&mut r, Event::GateApproved);
                r
            },
            || {
                let mut r = record();
                apply(&mut r, Event::GateApproved);
                apply(&mut r, Event::SignOk(OrderHash::new("0xabc")));
                r
            },
            live_record,
            || {
                let mut r = live_record();
                apply(&mut r, Event::CancelIntent);
                r
            },
            || {
                let mut r = live_record();
                apply(&mut r, Event::FeedGap);
                r
            },
            || {
                let mut r = live_record();
                apply(&mut r, Event::OrderCancelled { remaining: qty(dec!(100)) });
                r
            },
        ];

        let events = || {
            vec![
                Event::GateApproved,
                Event::GateRejected("x".into()),
                Event::SignOk(OrderHash::new("0xdef")),
                Event::SignErr,
                Event::PlaceAckResting,
                Event::PlaceAckFilled { filled: qty(dec!(50)), complete: false },
                Event::PlaceAckUnfilled,
                Event::PlaceErr {
                    determinacy: Determinacy::Indeterminate,
                    reason: "x".into(),
                },
                Event::PlaceErr {
                    determinacy: Determinacy::DefinitelyNotApplied,
                    reason: "x".into(),
                },
                Event::OrderLive { remaining: qty(dec!(100)) },
                Event::Fill {
                    trade_id: TradeId::new("t"),
                    qty: qty(dec!(10)),
                    cumulative: None,
                },
                Event::FillReversed { trade_id: TradeId::new("t"), qty: qty(dec!(10)) },
                Event::OrderCancelled { remaining: qty(dec!(100)) },
                Event::OrderExpired { remaining: qty(dec!(100)) },
                Event::CancelIntent,
                Event::CancelAckCancelled { remaining: qty(dec!(100)) },
                Event::CancelAckNotFound,
                Event::CancelAckRefused,
                Event::CancelErr { determinacy: Determinacy::Indeterminate },
                Event::DispatchTimeout,
                Event::ReconcileSeenOpen { remaining: qty(dec!(100)) },
                Event::ReconcileAbsent { traded: qty(dec!(10)) },
                Event::MarketResolved,
                Event::FeedGap,
                Event::KillSwitch,
            ]
        };

        // Rank is monotone for ordinary events, so a stale or re-ordered message can
        // never resurrect an order or undo uncertainty. The exception is deliberate:
        // reconciliation carries *positive evidence* about what the venue actually
        // holds, and resolving `Unknown` back to `Live` is precisely its job. That
        // asymmetry is the reason `Unknown` outranks `Live` at all -- only evidence
        // may clear it, never a reassurance that merely arrived late.
        let resolves_uncertainty = |event: &Event| {
            matches!(
                event,
                Event::ReconcileSeenOpen { .. } | Event::ReconcileAbsent { .. }
            )
        };

        for build in &states {
            for event in events() {
                let mut record = build();
                let before = record.lifecycle.clone();
                let before_rank = rank(&before);

                apply(&mut record, event.clone());

                assert!(
                    record.invariant_holds(),
                    "invariant broken by {event:?} in {before:?}: {record:?}"
                );
                if !resolves_uncertainty(&event) {
                    assert!(
                        rank(&record.lifecycle) >= before_rank,
                        "rank went backwards on {event:?} from {before:?} to {:?}",
                        record.lifecycle
                    );
                }
            }
        }
    }

    #[test]
    fn only_reconciliation_may_lower_an_orders_rank() {
        // A stale user-channel message must not undo uncertainty...
        let mut record = live_record();
        apply(&mut record, Event::FeedGap);
        assert_eq!(record.state(), OrderState::Unknown);

        apply(&mut record, Event::OrderLive { remaining: qty(dec!(100)) });
        assert_eq!(
            record.state(),
            OrderState::Unknown,
            "a late OrderLive is not evidence and must not clear Unknown"
        );

        // ...but reconciliation, which actually asked the venue, may.
        apply(&mut record, Event::ReconcileSeenOpen { remaining: qty(dec!(100)) });
        assert_eq!(record.state(), OrderState::Live);
    }
}
