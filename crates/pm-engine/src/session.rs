//! The order-lifecycle driver.
//!
//! [`crate::decide`] says *what* should be resting. This says how to get there without
//! losing track of money, and it is where the subtle bugs live.
//!
//! # Why this is synchronous
//!
//! Every method here takes `&mut self` and returns [`Dispatch`]es for the caller to
//! perform. Nothing in this module awaits anything. That is not a stylistic preference:
//!
//! * **The gate's approval is only meaningful under the same borrow as the
//!   reservation.** `gate::check` reads the ledger and returns the exact resource and
//!   amount `acquire` will be asked for; an `.await` between the two would let another
//!   task spend the collateral in the gap, and `LedgerError::Insufficient` afterwards
//!   would be a race nobody could reproduce. Keeping both inside one `&mut self` makes
//!   the success of `acquire` a type-level consequence rather than a hope — so when it
//!   does fail, that is a fatal bug and is reported as one.
//! * **`BindHash` must land before `Submit` leaves.** `fsm::apply` emits them in that
//!   order so a fill arriving ahead of the place-acknowledgement can still be
//!   correlated. Executing effects to completion *before* returning any dispatch is
//!   what guarantees the index is populated when the order hits the wire. An async
//!   executor that sent as it walked would reintroduce the orphan window the ordering
//!   exists to close.
//!
//! # No silent drops
//!
//! [`Session::execute`] matches every [`Effect`] exhaustively. An effect the driver
//! does not act on is listed with the reason it needs no action, never omitted — an
//! unhandled effect is money or state going missing quietly, which is the one failure
//! this crate cannot detect after the fact.

use std::collections::BTreeMap;

use pm_core::{
    AlarmCode, ClientOrderId, ConditionId, Determinacy, OrderHash, Outcome, Price, Qty, Side,
    TokenId, Usdc,
};
use pm_strategy::DesiredQuote;
use pm_oms::fsm::{Effect, Event, OrderRecord, apply};
use pm_oms::gate::{self, Approved, GateContext, GateReject, PlaceIntent};
use pm_oms::ledger::{FillSettlement, FillStage, LedgerError, ReservationLedger};
use pm_oms::selfcross::SelfCrossBook;
use pm_venue::{ImmediateOutcome, PlaceAck, VenueTrade};
use rust_decimal::Decimal;

/// Something the caller must do at the venue, after all state has been updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// Sign the order locally, producing the hash we will submit under.
    Sign(ClientOrderId),
    /// Send the order.
    Submit(ClientOrderId),
    /// Send a cancel on the fast lane.
    Cancel(ClientOrderId),
    /// Resolve this order out of band; the FSM cannot say what happened to it.
    Reconcile(ClientOrderId),
}

/// Why an order was not admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitError {
    /// The pre-trade gate refused it. Ordinary and expected.
    Rejected(GateReject),
    /// The gate approved and the ledger then refused the very resource it approved.
    ///
    /// Not a race — there is no `.await` between them — so this is a correctness fault
    /// in the ledger or the gate, and the session latches rather than retrying.
    LedgerContradictedGate(LedgerError),
}

/// Everything the gate needs that the session does not already own.
#[derive(Debug, Clone)]
pub struct AdmitContext {
    pub grid: pm_core::Grid,
    pub limits: gate::Limits,
    pub market: gate::MarketStatus,
    pub feeds: gate::FeedHealth,
    pub market_notional: Usdc,
    pub global_notional: Usdc,
    pub open_orders_in_market: usize,
    pub clock_skew_ms: i64,
    pub clock_skew_established: bool,
    pub kill_switch: bool,
}

/// The order book we keep about ourselves.
#[derive(Debug)]
pub struct Session {
    orders: BTreeMap<ClientOrderId, OrderRecord>,
    /// Venue hash to our id. Populated by `BindHash`, *before* the order is sent.
    by_hash: BTreeMap<OrderHash, ClientOrderId>,
    /// What each order was for, so a fill can be settled without asking the venue.
    terms: BTreeMap<ClientOrderId, OrderTerms>,
    ledger: ReservationLedger,
    selfcross: SelfCrossBook,
    process_nonce: u64,
    next_counter: u64,
    alarms: Vec<AlarmCode>,
    /// Orders whose dispatch watchdog is armed.
    watchdogs: std::collections::BTreeSet<ClientOrderId>,
    latched: bool,
}

/// The static facts about one order, kept so fills can be settled locally.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OrderTerms {
    condition: ConditionId,
    market: pm_core::MarketIndex,
    token: TokenId,
    outcome: Outcome,
    side: Side,
    price: Price,
    /// When the order was admitted. Queue seniority for the differ, which decides
    /// which of several orders at one price is given up first.
    live_since: pm_core::LogicalInstant,
}

/// What an order is for, as the caller needs it to build a venue request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderDetails {
    pub token: TokenId,
    pub outcome: Outcome,
    pub side: Side,
    pub price: Price,
    pub size: Qty,
}

impl Session {
    pub fn new(process_nonce: u64, balance: Usdc) -> Self {
        let mut ledger = ReservationLedger::new();
        ledger.set_balance(balance);
        Self {
            orders: BTreeMap::new(),
            by_hash: BTreeMap::new(),
            terms: BTreeMap::new(),
            ledger,
            selfcross: SelfCrossBook::new(),
            process_nonce,
            next_counter: 0,
            alarms: Vec::new(),
            watchdogs: std::collections::BTreeSet::new(),
            latched: false,
        }
    }

    pub fn ledger(&self) -> &ReservationLedger {
        &self.ledger
    }

    pub fn selfcross(&self) -> &SelfCrossBook {
        &self.selfcross
    }

    pub fn order(&self, cloid: ClientOrderId) -> Option<&OrderRecord> {
        self.orders.get(&cloid)
    }

    pub fn open_order_count(&self) -> usize {
        self.orders.values().filter(|o| !o.is_terminal()).count()
    }

    /// The venue hash an order was submitted under, once it has been signed.
    pub fn hash_of(&self, cloid: ClientOrderId) -> Option<OrderHash> {
        self.orders.get(&cloid).and_then(|o| o.hash.clone())
    }

    /// What an order was for. Needed to build the venue request, and kept locally so a
    /// submit never has to ask the venue what it is about to send.
    pub fn terms_of(&self, cloid: ClientOrderId) -> Option<OrderDetails> {
        let terms = self.terms.get(&cloid)?;
        let record = self.orders.get(&cloid)?;
        Some(OrderDetails {
            token: terms.token.clone(),
            outcome: terms.outcome,
            side: terms.side,
            price: terms.price,
            size: record.size,
        })
    }

    /// Resting notional in one market, at the prices we quoted.
    ///
    /// What the pre-trade gate's per-market cap is measured against. Derived from the
    /// order records rather than tracked alongside them, so it cannot drift out of step
    /// with what is actually resting — a separately maintained counter that disagrees
    /// with the book is how a position limit stops limiting anything.
    pub fn market_notional(&self, market: pm_core::MarketIndex) -> Usdc {
        self.resting_notional(|terms| terms.market == market)
    }

    /// Resting notional everywhere.
    pub fn global_notional(&self) -> Usdc {
        self.resting_notional(|_| true)
    }

    /// Open orders in one market.
    ///
    /// Per market, not globally: the gate's cap is `max_orders_per_market`, and feeding
    /// it a global count turns a per-market limit into a far tighter book-wide one.
    pub fn open_orders_in_market(&self, market: pm_core::MarketIndex) -> usize {
        self.orders
            .values()
            .filter(|record| !record.is_terminal())
            .filter(|record| {
                self.terms
                    .get(&record.cloid)
                    .is_some_and(|terms| terms.market == market)
            })
            .count()
    }

    fn resting_notional(&self, mut wanted: impl FnMut(&OrderTerms) -> bool) -> Usdc {
        let total: Decimal = self
            .orders
            .values()
            .filter(|record| !record.is_terminal())
            .filter_map(|record| {
                let terms = self.terms.get(&record.cloid)?;
                wanted(terms).then(|| {
                    terms
                        .price
                        .notional(record.remaining(), pm_core::Rounding::AgainstUs)
                        .get()
                })
            })
            .sum();
        Usdc::from_decimal(total, pm_core::Rounding::AgainstUs)
    }

    /// Our live orders in one market, in the differ's terms.
    ///
    /// Only non-terminal orders: a filled or cancelled order is not something the
    /// differ can cancel or size down, and offering it one would produce a plan full
    /// of actions the venue would refuse.
    pub fn live_quotes(&self, market: pm_core::MarketIndex) -> Vec<pm_strategy::LiveQuote> {
        self.orders
            .values()
            .filter(|record| !record.is_terminal() && !record.remaining().is_zero())
            .filter_map(|record| {
                let terms = self.terms.get(&record.cloid)?;
                (terms.market == market).then(|| pm_strategy::LiveQuote {
                    cloid: record.cloid,
                    market,
                    token: terms.token.clone(),
                    outcome: terms.outcome,
                    side: terms.side,
                    price: terms.price,
                    remaining: record.remaining(),
                    live_since: terms.live_since,
                })
            })
            .collect()
    }

    /// Alarms raised since the last call.
    ///
    /// Drained rather than read, so a caller cannot see the same fault twice and
    /// conclude it is recurring.
    pub fn drain_alarms(&mut self) -> Vec<AlarmCode> {
        std::mem::take(&mut self.alarms)
    }

    /// Whether a correctness fault has latched the session.
    ///
    /// Deliberately not auto-clearing. A ledger that contradicted the gate is not a
    /// transient condition, and resuming on the assumption that it was is how a
    /// correctness bug becomes a money bug.
    pub fn is_latched(&self) -> bool {
        self.latched
    }

    fn next_cloid(&mut self) -> ClientOrderId {
        self.next_counter += 1;
        ClientOrderId {
            process_nonce: self.process_nonce,
            counter: self.next_counter,
        }
    }

    /// Gates, reserves and registers one order.
    ///
    /// The whole of it happens under one `&mut self` with no suspension point, which is
    /// what makes `acquire` succeed by construction — see the module docs.
    /// Takes the quote the engine produced rather than its fields spread out: the
    /// caller always has one, and splatting it invites a transposed argument that the
    /// type system would not catch.
    pub fn admit(
        &mut self,
        condition: ConditionId,
        quote: &DesiredQuote,
        now: pm_core::LogicalInstant,
        ctx: &AdmitContext,
    ) -> Result<(ClientOrderId, Vec<Dispatch>), AdmitError> {
        let (token, outcome, side, price, size) = (
            quote.token.clone(),
            quote.outcome,
            quote.side,
            quote.price,
            quote.size,
        );
        let cloid = self.next_cloid();
        let intent = PlaceIntent {
            cloid,
            condition: condition.clone(),
            token: token.clone(),
            outcome,
            side,
            price,
            size,
        };

        // Scoped so the shared borrows of the ledger and the self-cross book end
        // before `acquire` needs the ledger mutably.
        let approved: Approved = {
            let gate_ctx = GateContext {
                ledger: &self.ledger,
                selfcross: &self.selfcross,
                grid: ctx.grid,
                limits: ctx.limits,
                market: ctx.market,
                feeds: ctx.feeds,
                market_notional: ctx.market_notional,
                global_notional: ctx.global_notional,
                open_orders_in_market: ctx.open_orders_in_market,
                clock_skew_ms: ctx.clock_skew_ms,
                clock_skew_established: ctx.clock_skew_established,
                kill_switch: ctx.kill_switch,
            };
            gate::check(&intent, &gate_ctx).map_err(AdmitError::Rejected)?
        };

        let reservation = match self
            .ledger
            .acquire(cloid, approved.resource, approved.amount)
        {
            Ok(id) => id,
            Err(error) => {
                // The gate said this exact resource and amount were available and
                // nothing could have intervened. A fault, not a retry.
                self.latched = true;
                self.alarms.push(AlarmCode::LedgerInvariant);
                return Err(AdmitError::LedgerContradictedGate(error));
            }
        };

        self.orders
            .insert(cloid, OrderRecord::new(cloid, size, reservation));
        self.terms.insert(
            cloid,
            OrderTerms {
                condition: condition.clone(),
                market: quote.market,
                token,
                outcome,
                side,
                price,
                live_since: now,
            },
        );
        // Registered before the order exists at the venue. A cancel can be refused and
        // still match, so this entry is removed only on a terminal transition.
        self.selfcross
            .insert(cloid, condition, outcome, side, price);

        let dispatches = self.step(cloid, Event::GateApproved);
        Ok((cloid, dispatches))
    }

    /// The local signing step produced a hash.
    pub fn on_signed(&mut self, cloid: ClientOrderId, hash: OrderHash) -> Vec<Dispatch> {
        self.step(cloid, Event::SignOk(hash))
    }

    pub fn on_sign_failed(&mut self, cloid: ClientOrderId) -> Vec<Dispatch> {
        self.step(cloid, Event::SignErr)
    }

    /// The venue acknowledged a place.
    pub fn on_place_ack(&mut self, ack: &PlaceAck) -> Vec<Dispatch> {
        let event = match ack.immediate {
            ImmediateOutcome::Resting => Event::PlaceAckResting,
            ImmediateOutcome::PartiallyFilledResting { filled, .. } => Event::PlaceAckFilled {
                filled,
                complete: false,
            },
            ImmediateOutcome::FilledCompletely { filled, .. } => Event::PlaceAckFilled {
                filled,
                complete: true,
            },
            ImmediateOutcome::Unfilled => Event::PlaceAckUnfilled,
        };
        self.step(ack.client_order_id, event)
    }

    pub fn on_place_error(
        &mut self,
        cloid: ClientOrderId,
        determinacy: Determinacy,
        reason: impl Into<String>,
    ) -> Vec<Dispatch> {
        self.step(
            cloid,
            Event::PlaceErr {
                determinacy,
                reason: reason.into(),
            },
        )
    }

    /// A fill from the user channel or a poll of the paper venue.
    ///
    /// Correlated by venue hash, which is why `BindHash` has to happen before the order
    /// is sent: a fill can arrive before the place-acknowledgement does.
    ///
    /// An uncorrelated fill is **not** discarded. Money moved; something owns it, and
    /// not knowing what is a reconciliation problem rather than a reason to forget.
    pub fn on_fill(&mut self, trade: &VenueTrade) -> Vec<Dispatch> {
        let Some(&cloid) = self.by_hash.get(&trade.order_id) else {
            self.alarms.push(AlarmCode::UnexplainedFill);
            return Vec::new();
        };
        self.step(
            cloid,
            Event::Fill {
                trade_id: trade.trade_id.clone(),
                qty: trade.size,
                cumulative: trade.cumulative_filled,
            },
        )
    }

    /// We want this order gone.
    pub fn request_cancel(&mut self, cloid: ClientOrderId) -> Vec<Dispatch> {
        self.step(cloid, Event::CancelIntent)
    }

    pub fn on_cancel_ack(&mut self, cloid: ClientOrderId, remaining: Qty) -> Vec<Dispatch> {
        self.step(cloid, Event::CancelAckCancelled { remaining })
    }

    pub fn on_cancel_not_found(&mut self, cloid: ClientOrderId) -> Vec<Dispatch> {
        self.step(cloid, Event::CancelAckNotFound)
    }

    /// Drives one event and executes every effect it produces.
    fn step(&mut self, cloid: ClientOrderId, event: Event) -> Vec<Dispatch> {
        let Some(mut record) = self.orders.remove(&cloid) else {
            // An event for an order we never had. Reported, never ignored.
            self.alarms.push(AlarmCode::UnknownOrder);
            return Vec::new();
        };
        let effects = apply(&mut record, event);
        let reservation = record.reservation;
        let is_terminal = record.is_terminal();
        self.orders.insert(cloid, record);

        let dispatches = self.execute(cloid, reservation, &effects);

        // A terminal order keeps its record (the fill history is the audit trail) but
        // gives up its hash binding, so a stale hash cannot be reused.
        if is_terminal {
            self.by_hash.retain(|_, owner| *owner != cloid);
        }
        dispatches
    }

    /// Performs every state mutation an effect list calls for, in order.
    ///
    /// Returns the venue work for the caller. Nothing is sent from in here, so by the
    /// time a `Submit` reaches the caller the `BindHash` that preceded it has already
    /// been applied.
    fn execute(
        &mut self,
        cloid: ClientOrderId,
        reservation: Option<pm_oms::ledger::ReservationId>,
        effects: &[Effect],
    ) -> Vec<Dispatch> {
        let mut dispatches = Vec::new();
        for effect in effects {
            match effect {
                Effect::ReleaseReservation => {
                    if let Some(id) = reservation {
                        self.ledger.release_all(id);
                    }
                }
                Effect::ReleaseRemainder(qty) => {
                    if let Some(id) = reservation {
                        self.ledger.release(id, self.release_value(cloid, *qty));
                    }
                }
                Effect::MarkReservationOpen => {
                    if let Some(id) = reservation {
                        self.ledger.mark_open(id);
                    }
                }
                Effect::BindHash(hash) => {
                    if let Some(order) = self.orders.get_mut(&cloid) {
                        order.hash = Some(hash.clone());
                    }
                    self.by_hash.insert(hash.clone(), cloid);
                }
                Effect::RemoveFromSelfCross => self.selfcross.remove(cloid),
                Effect::Sign => dispatches.push(Dispatch::Sign(cloid)),
                Effect::Submit => dispatches.push(Dispatch::Submit(cloid)),
                Effect::DispatchCancel => dispatches.push(Dispatch::Cancel(cloid)),
                // No action: the record already carries `cancel_pending_on_ack`, and
                // sending now would cancel a hash the venue has not seen.
                Effect::QueueCancelUntilAck => {}
                Effect::ApplyFill { qty, .. } => self.settle(cloid, reservation, *qty, false),
                Effect::ReverseFill { qty, .. } => self.settle(cloid, reservation, *qty, true),
                Effect::RequestReconcile => dispatches.push(Dispatch::Reconcile(cloid)),
                Effect::Alarm(code) => {
                    // A fatal alarm latches; a warning does not. `may_auto_recover` is
                    // the existing predicate for exactly this, and reusing it means the
                    // engine and the circuit breaker cannot disagree about what is
                    // recoverable.
                    if !code.may_auto_recover() {
                        self.latched = true;
                    }
                    self.alarms.push(*code);
                }
                Effect::ArmWatchdog => {
                    self.watchdogs.insert(cloid);
                }
                Effect::ClearWatchdog => {
                    self.watchdogs.remove(&cloid);
                }
            }
        }
        dispatches
    }

    /// Collateral to release for `qty` of an order, at the price it was reserved at.
    fn release_value(&self, cloid: ClientOrderId, qty: Qty) -> Decimal {
        match self.terms.get(&cloid) {
            // A BUY reserved cash at its limit price; a SELL reserved shares.
            Some(terms) if terms.side == Side::Buy => {
                terms.price.notional(qty, pm_core::Rounding::AgainstUs).get()
            }
            Some(_) => qty.get(),
            None => Decimal::ZERO,
        }
    }

    /// Applies a fill to the ledger.
    fn settle(
        &mut self,
        cloid: ClientOrderId,
        reservation: Option<pm_oms::ledger::ReservationId>,
        qty: Qty,
        reversing: bool,
    ) {
        let (Some(reservation), Some(terms)) = (reservation, self.terms.get(&cloid).cloned())
        else {
            self.alarms.push(AlarmCode::UnexplainedFill);
            return;
        };
        let cash = terms.price.notional(qty, pm_core::Rounding::AgainstUs);
        let settlement = FillSettlement {
            reservation,
            token: terms.token.clone(),
            side: terms.side,
            qty,
            cash,
            reserved_release: cash,
            // `Matched`, not `Mined`: the venue can still mark a matched trade FAILED,
            // and treating it as final is what lets a reversal find the shares already
            // sold. Promotion to `Mined` is a separate, later event.
            stage: FillStage::Matched,
        };
        // Reversal is its own ledger operation rather than a negative fill: it can
        // fail, with `ReversalUnfunded`, when the shares have already been sold on.
        let settled = if reversing {
            self.ledger.reverse_fill(&settlement)
        } else {
            self.ledger.settle_fill(&settlement)
        };
        if let Err(error) = settled {
            // Money moved and the ledger could not record it. There is no safe way to
            // continue from here.
            self.latched = true;
            self.alarms.push(match error {
                LedgerError::ReversalUnfunded { .. } => AlarmCode::PositionShortfall,
                _ => AlarmCode::LedgerInvariant,
            });
        }
    }
}
