//! The paper venue.
//!
//! Consumes the **real live market feed** and simulates matching our orders against it.
//! Three stances make the results worth trusting:
//!
//! 1. **The account is independent of the order manager's ledger.** If the OMS approved
//!    something this venue refuses, that is a ledger bug surfaced loudly rather than
//!    papered over. See [`crate::account`].
//! 2. **Self-crossing is simulated, not prevented.** Polymarket has no self-trade
//!    prevention and will mint a complete set out of two of our own bids. Reproducing
//!    that means a hole in the pre-trade gate shows up here as a self-trade and an
//!    alarm, instead of being discovered with real money.
//! 3. **Fills require observed volume.** We never fill on a quiet market. Every fill
//!    traces to a trade print or to a level being consumed by one.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

use async_trait::async_trait;
use pm_core::{
    ClientOrderId, ConditionId, CrossKind, FeeSchedule, Grid, Liquidity, Outcome, Qty, Side,
    TokenId, TradeId, Usdc, to_synthetic,
};
use pm_md::{OrderBook, WireSide};
use pm_venue::{
    ExecutionVenue,
    types::{
        CancelAck, CancelOutcome, CollateralSnapshot, ImmediateOutcome, OpenOrdersFilter,
        PlaceAck, PlaceRequest, TimeInForce, TradeStatus, TradesFilter, VenueCapabilities,
        VenueError, VenueErrorKind, VenueOrder, VenueOrderId, VenuePosition, VenueTrade,
    },
};
use rust_decimal::Decimal;

use pm_signal::{CancelAttribution, QueueSlot};

use crate::account::SimAccount;

/// One market the paper venue knows how to trade.
#[derive(Debug, Clone)]
pub struct PaperMarket {
    pub condition: ConditionId,
    pub yes: TokenId,
    pub no: TokenId,
    pub grid: Grid,
    pub fees: FeeSchedule,
}

impl PaperMarket {
    fn outcome_of(&self, token: &TokenId) -> Option<Outcome> {
        if token == &self.yes {
            Some(Outcome::Yes)
        } else if token == &self.no {
            Some(Outcome::No)
        } else {
            None
        }
    }

}

#[derive(Debug, Clone)]
pub struct PaperConfig {
    pub cancel_attribution: CancelAttribution,
    /// When our quote improves the real touch, real takers never saw it, so observed
    /// volume understates what we would have received -- while our mere presence would
    /// have changed others' behaviour. Rather than guess, require this multiple of our
    /// size in observed volume before filling, and tag such fills counterfactual.
    pub touch_improvement_factor: Decimal,
}

impl Default for PaperConfig {
    fn default() -> Self {
        Self {
            cancel_attribution: CancelAttribution::ProRata,
            touch_improvement_factor: Decimal::from(2),
        }
    }
}

/// Something the simulation wants the operator to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimAlarm {
    /// We traded with ourselves. In dry run this should **fail the run**: it means the
    /// pre-trade gate has a hole.
    SelfCrossExecuted {
        kind: CrossKind,
        size: Qty,
        /// Cash lost, which for a mint is `(bid + bid_complement - 1) * size`.
        loss: Usdc,
    },
    /// The OMS sent an order this account cannot fund, i.e. a reservation-ledger bug.
    LedgerDisagreement { reason: String },
}

#[derive(Debug, Clone)]
struct SimOrder {
    request: PlaceRequest,
    queue: QueueSlot,
    filled: Qty,
    /// Whether our price was better than the real touch when we joined.
    improves_touch: bool,
    observed_volume: Decimal,
}

#[derive(Debug, Default)]
struct SimState {
    account: SimAccount,
    orders: BTreeMap<VenueOrderId, SimOrder>,
    books: BTreeMap<TokenId, OrderBook>,
    trades: Vec<VenueTrade>,
    pending: VecDeque<VenueTrade>,
    alarms: Vec<SimAlarm>,
    next_trade: u64,
}

/// A venue that simulates execution against the live book.
pub struct PaperVenue {
    capabilities: VenueCapabilities,
    config: PaperConfig,
    markets: Vec<PaperMarket>,
    by_token: BTreeMap<TokenId, usize>,
    state: Mutex<SimState>,
}

impl PaperVenue {
    pub fn new(markets: Vec<PaperMarket>, starting_usdc: Usdc, config: PaperConfig) -> Self {
        let mut by_token = BTreeMap::new();
        for (index, market) in markets.iter().enumerate() {
            by_token.insert(market.yes.clone(), index);
            by_token.insert(market.no.clone(), index);
        }
        Self {
            // Reproduce the real venue's behaviour, including the parts we would
            // rather it did not have.
            capabilities: VenueCapabilities::polymarket(),
            config,
            markets,
            by_token,
            state: Mutex::new(SimState {
                account: SimAccount::with_usdc(starting_usdc),
                ..Default::default()
            }),
        }
    }

    fn market_of(&self, token: &TokenId) -> Option<&PaperMarket> {
        self.by_token.get(token).and_then(|i| self.markets.get(*i))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SimState> {
        // Poisoning only means some other test panicked; the state is still coherent
        // for our purposes and recovering beats cascading the panic.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Feeds a book snapshot or update in. Called by the market-data loop.
    pub fn set_book(&self, token: TokenId, book: OrderBook) {
        self.lock().books.insert(token, book);
    }

    /// Reports a trade print, driving the matching engine.
    ///
    /// `aggressor` is the taker's side, which is what decides whether a print consumed
    /// bids or offers.
    pub fn on_trade(&self, token: &TokenId, price: Decimal, size: Decimal, aggressor: Side) {
        let Some(market) = self.market_of(token).cloned() else {
            return;
        };
        let mut state = self.lock();

        let ids: Vec<_> = state
            .orders
            .iter()
            .filter(|(_, order)| order.request.token == *token)
            .map(|(id, _)| id.clone())
            .collect();

        for id in ids {
            let Some(order) = state.orders.get_mut(&id) else {
                continue;
            };
            // A print only interacts with the side it could have hit: a buyer lifting
            // offers cannot fill our bid.
            if order.request.side == aggressor {
                continue;
            }
            order.observed_volume += size;

            // The gate is checked BEFORE touching the queue. Consuming first and then
            // declining to report the fill would silently destroy the order: its size
            // would be gone from the queue with nothing to show for it.
            if !Self::counterfactual_volume_met(order, &self.config) {
                continue;
            }

            let filled = if order.queue.traded_through(price) {
                // The market printed through our level, so ours was consumed first.
                // This is the adverse-selection path: we fill when we least want to.
                order.queue.fill_remaining()
            } else if price == order.queue.price {
                order.queue.consume_by_trading(size)
            } else {
                Decimal::ZERO
            };

            if filled > Decimal::ZERO {
                Self::record_fill(&mut state, &market, &id, filled, Liquidity::Maker);
            }
        }
    }

    /// Applies a level change, splitting it into traded and cancelled volume.
    pub fn on_level_change(
        &self,
        token: &TokenId,
        side: WireSide,
        price: Decimal,
        new_size: Decimal,
        traded_volume: Decimal,
    ) {
        let Some(market) = self.market_of(token).cloned() else {
            return;
        };
        let mut state = self.lock();
        let policy = self.config.cancel_attribution;

        let ids: Vec<_> = state
            .orders
            .iter()
            .filter(|(_, order)| {
                order.request.token == *token
                    && order.queue.price == price
                    && matches!(
                        (order.request.side, side),
                        (Side::Buy, WireSide::Buy) | (Side::Sell, WireSide::Sell)
                    )
            })
            .map(|(id, _)| id.clone())
            .collect();

        for id in ids {
            let Some(order) = state.orders.get_mut(&id) else {
                continue;
            };
            let filled = order
                .queue
                .apply_level_change(new_size, traded_volume, policy);
            if filled > Decimal::ZERO {
                Self::record_fill(&mut state, &market, &id, filled, Liquidity::Maker);
            }
        }
    }

    /// Whether a quote that improved the real touch has seen enough volume to be
    /// credited with a fill.
    ///
    /// Such a quote is a counterfactual: real takers never saw it, so observed volume
    /// understates what it would have received, while its mere presence would have
    /// changed others' behaviour. Rather than guess in either direction, demand a
    /// multiple of our own size in observed volume before believing the fill.
    fn counterfactual_volume_met(order: &SimOrder, config: &PaperConfig) -> bool {
        if !order.improves_touch {
            return true;
        }
        order.observed_volume >= config.touch_improvement_factor * order.queue.ours
    }

    fn record_fill(
        state: &mut SimState,
        market: &PaperMarket,
        id: &VenueOrderId,
        size: Decimal,
        liquidity: Liquidity,
    ) {
        let Some(order) = state.orders.get_mut(id) else {
            return;
        };
        let Ok(qty) = Qty::new(size) else { return };
        let price = order.request.price;
        let side = order.request.side;
        let token = order.request.token.clone();
        order.filled += qty;
        let cumulative = order.filled;
        let finished = order.queue.is_filled();

        let fee = market.fees.charge(liquidity, price, qty);
        state.account.unlock(
            side,
            &token,
            price.notional(qty, pm_core::Rounding::AgainstUs),
            qty,
        );
        state
            .account
            .settle(side, &token, price.get(), qty, fee);

        state.next_trade += 1;
        let trade = VenueTrade {
            trade_id: TradeId::new(format!("sim-{}", state.next_trade)),
            order_id: id.clone(),
            token,
            side,
            price,
            size: qty,
            fee,
            // Simulated settlement is instant, but the status is still modelled so the
            // OMS exercises its three-tier position logic rather than skipping it.
            status: TradeStatus::Mined,
            cumulative_filled: Some(cumulative),
            venue_time: None,
        };
        state.trades.push(trade.clone());
        state.pending.push_back(trade);

        if finished {
            state.orders.remove(id);
        }
    }

    /// Simulates the engine matching a new order against one of our own.
    ///
    /// Returns the size consumed by the self-trade, having already applied its cost.
    fn simulate_self_cross(
        &self,
        state: &mut SimState,
        market: &PaperMarket,
        request: &PlaceRequest,
    ) -> Qty {
        let Some(outcome) = market.outcome_of(&request.token) else {
            return Qty::ZERO;
        };
        let incoming = to_synthetic(outcome, request.side, request.price);

        let conflicting: Vec<_> = state
            .orders
            .iter()
            .filter_map(|(id, resting)| {
                let resting_outcome = market.outcome_of(&resting.request.token)?;
                if resting.request.condition != request.condition {
                    return None;
                }
                let theirs =
                    to_synthetic(resting_outcome, resting.request.side, resting.request.price);
                let crosses = match (incoming.side, theirs.side) {
                    (pm_core::SyntheticSide::Bid, pm_core::SyntheticSide::Ask) => {
                        incoming.yes_price >= theirs.yes_price
                    }
                    (pm_core::SyntheticSide::Ask, pm_core::SyntheticSide::Bid) => {
                        theirs.yes_price >= incoming.yes_price
                    }
                    _ => false,
                };
                crosses.then(|| {
                    (
                        id.clone(),
                        resting_outcome,
                        resting.request.side,
                        // The order's own price on its own token, NOT the YES-space
                        // projection. Mint and merge economics are a sum of the two
                        // raw prices, and round-tripping through synthetic space to
                        // recover them is an easy place to invert a sign.
                        resting.request.price,
                    )
                })
            })
            .collect();

        let mut consumed = Qty::ZERO;
        for (id, resting_outcome, resting_side, resting_price) in conflicting {
            let Some(resting) = state.orders.get(&id) else {
                continue;
            };
            let available = Qty::clamped(resting.queue.ours);
            let size = available.min(request.size.saturating_sub(consumed));
            if size.is_zero() {
                continue;
            }

            let kind = pm_core::synthetic::classify_cross(
                (outcome, request.side),
                (resting_outcome, resting_side),
            );

            // Both legs are ours, so the cost is the plain sum of the two prices we
            // were willing to pay (or accept) on their own tokens.
            let combined = request.price.get() + resting_price.get();
            let loss = match kind {
                CrossKind::Mint => {
                    // The engine funds a complete set out of our own collateral: we buy
                    // something worth exactly $1 for whatever our two bids sum to.
                    state.account.mint(&market.yes, &market.no, size);
                    Usdc::from_decimal(
                        (combined - Decimal::ONE).max(Decimal::ZERO) * size.get(),
                        pm_core::Rounding::AgainstUs,
                    )
                }
                CrossKind::Merge => {
                    // The mirror image: we give up a set worth $1 for the sum of our
                    // two offers, so the loss is whatever that sum falls short by.
                    state.account.merge(&market.yes, &market.no, size);
                    Usdc::from_decimal(
                        (Decimal::ONE - combined).max(Decimal::ZERO) * size.get(),
                        pm_core::Rounding::AgainstUs,
                    )
                }
                CrossKind::Direct => Usdc::ZERO,
            };

            state.alarms.push(SimAlarm::SelfCrossExecuted { kind, size, loss });
            if let Some(resting) = state.orders.get_mut(&id) {
                resting.queue.ours -= size.get();
                if resting.queue.is_filled() {
                    state.orders.remove(&id);
                }
            }
            consumed += size;
        }
        consumed
    }

    /// Fills generated since the last call, for the order manager to consume.
    pub fn drain_fills(&self) -> Vec<VenueTrade> {
        self.lock().pending.drain(..).collect()
    }

    /// Alarms raised since the last call. A non-empty result should fail a dry run.
    pub fn drain_alarms(&self) -> Vec<SimAlarm> {
        std::mem::take(&mut self.lock().alarms)
    }

    pub fn account_usdc(&self) -> Usdc {
        self.lock().account.usdc()
    }

    pub fn free_usdc(&self) -> Decimal {
        self.lock().account.free_usdc()
    }

    pub fn token_balance(&self, token: &TokenId) -> Qty {
        self.lock().account.tokens(token)
    }

    /// Seeds a starting token position, for tests and for resuming a session.
    pub fn credit_tokens(&self, token: &TokenId, qty: Qty) {
        self.lock().account.credit_tokens(token, qty);
    }

    pub fn open_order_count(&self) -> usize {
        self.lock().orders.len()
    }
}

#[async_trait]
impl ExecutionVenue for PaperVenue {
    fn capabilities(&self) -> &VenueCapabilities {
        &self.capabilities
    }

    async fn place(&self, request: PlaceRequest) -> Result<PlaceAck, VenueError> {
        let market = self
            .market_of(&request.token)
            .cloned()
            .ok_or_else(|| {
                VenueError::definitely_not_applied(
                    VenueErrorKind::Validation,
                    format!("unknown token {}", request.token),
                )
            })?;

        // Venue-side validation, reproduced so the gate's work is actually checked.
        if request.size < market.grid.min_size {
            return Err(VenueError::definitely_not_applied(
                VenueErrorKind::Validation,
                format!(
                    "size {} below minimum {}",
                    request.size, market.grid.min_size
                ),
            ));
        }
        if !(request.price.get() % market.grid.tick.get()).is_zero() {
            return Err(VenueError::definitely_not_applied(
                VenueErrorKind::Validation,
                format!("price {} off tick {}", request.price, market.grid.tick.get()),
            ));
        }

        let order_id = VenueOrderId::new(format!("sim-{}", request.client_order_id));
        let mut state = self.lock();

        // 1. Self-cross first: the engine matches us against ourselves before the
        //    order ever reaches the public book.
        let self_crossed = self.simulate_self_cross(&mut state, &market, &request);

        // Everything downstream works on what is *left* after that. Using the original
        // size here would buy the self-crossed quantity a second time.
        let working = request.size.saturating_sub(self_crossed);
        if working.is_zero() {
            return Ok(PlaceAck {
                client_order_id: request.client_order_id,
                order_id,
                immediate: ImmediateOutcome::FilledCompletely {
                    filled: self_crossed,
                    avg_price: request.price,
                },
                venue_time: None,
            });
        }

        let notional = request.price.notional(working, pm_core::Rounding::AgainstUs);
        if let Err(error) = state
            .account
            .lock(request.side, &request.token, notional, working)
        {
            // The OMS should have caught this. Surfacing it as an alarm is the whole
            // point of keeping this account independent of the reservation ledger.
            state.alarms.push(SimAlarm::LedgerDisagreement {
                reason: error.message.clone(),
            });
            return Err(error);
        }

        // 2. Marketable against the real book?
        let book = state.books.get(&request.token);
        let (touch, improves) = match (request.side, book) {
            (Side::Buy, Some(book)) => {
                let best_ask = book.best_ask().map(|l| l.price);
                let best_bid = book.best_bid().map(|l| l.price);
                (
                    best_ask,
                    best_bid.is_none_or(|bid| request.price.get() > bid),
                )
            }
            (Side::Sell, Some(book)) => {
                let best_bid = book.best_bid().map(|l| l.price);
                let best_ask = book.best_ask().map(|l| l.price);
                (
                    best_bid,
                    best_ask.is_none_or(|ask| request.price.get() < ask),
                )
            }
            (_, None) => (None, false),
        };

        let marketable = match (request.side, touch) {
            (Side::Buy, Some(ask)) => request.price.get() >= ask,
            (Side::Sell, Some(bid)) => request.price.get() <= bid,
            _ => false,
        };

        if marketable {
            // Crossing the spread fills immediately against observed depth.
            let available = state
                .books
                .get(&request.token)
                .map(|book| match request.side {
                    Side::Buy => book.ask_depth_to(request.price.get()),
                    Side::Sell => book.bid_depth_from(request.price.get()),
                })
                .unwrap_or(Decimal::ZERO);

            let fillable = Qty::clamped(available.min(working.get()));
            if request.tif == TimeInForce::Fok && fillable < working {
                state
                    .account
                    .unlock(request.side, &request.token, notional, working);
                return Ok(PlaceAck {
                    client_order_id: request.client_order_id,
                    order_id,
                    immediate: ImmediateOutcome::Unfilled,
                    venue_time: None,
                });
            }

            if !fillable.is_zero() {
                let fee = market.fees.charge(Liquidity::Taker, request.price, fillable);
                state.account.unlock(
                    request.side,
                    &request.token,
                    request.price.notional(fillable, pm_core::Rounding::AgainstUs),
                    fillable,
                );
                state.account.settle(
                    request.side,
                    &request.token,
                    request.price.get(),
                    fillable,
                    fee,
                );
                state.next_trade += 1;
                let trade = VenueTrade {
                    trade_id: TradeId::new(format!("sim-{}", state.next_trade)),
                    order_id: order_id.clone(),
                    token: request.token.clone(),
                    side: request.side,
                    price: request.price,
                    size: fillable,
                    fee,
                    status: TradeStatus::Mined,
                    cumulative_filled: Some(fillable),
                    venue_time: None,
                };
                state.trades.push(trade.clone());
                state.pending.push_back(trade);
            }

            let complete = fillable >= working;
            if complete || !request.tif.can_rest() {
                if !complete {
                    state.account.unlock(
                        request.side,
                        &request.token,
                        notional,
                        working.saturating_sub(fillable),
                    );
                }
                return Ok(PlaceAck {
                    client_order_id: request.client_order_id,
                    order_id,
                    immediate: if fillable.is_zero() {
                        ImmediateOutcome::Unfilled
                    } else {
                        ImmediateOutcome::FilledCompletely {
                            filled: fillable,
                            avg_price: request.price,
                        }
                    },
                    venue_time: None,
                });
            }
        }

        if !request.tif.can_rest() {
            state
                .account
                .unlock(request.side, &request.token, notional, working);
            return Ok(PlaceAck {
                client_order_id: request.client_order_id,
                order_id,
                immediate: ImmediateOutcome::Unfilled,
                venue_time: None,
            });
        }

        // 3. Rest, joining the back of the queue at our price as of *now* -- after the
        //    place latency, not when we decided to send.
        let resting = state
            .books
            .get(&request.token)
            .map(|book| {
                book.size_at(
                    match request.side {
                        Side::Buy => WireSide::Buy,
                        Side::Sell => WireSide::Sell,
                    },
                    request.price.get(),
                )
            })
            .unwrap_or(Decimal::ZERO);

        state.orders.insert(
            order_id.clone(),
            SimOrder {
                queue: QueueSlot::joining(request.side, request.price.get(), resting, working),
                request: request.clone(),
                filled: self_crossed,
                improves_touch: improves,
                observed_volume: Decimal::ZERO,
            },
        );

        Ok(PlaceAck {
            client_order_id: request.client_order_id,
            order_id,
            immediate: if self_crossed.is_zero() {
                ImmediateOutcome::Resting
            } else {
                ImmediateOutcome::PartiallyFilledResting {
                    filled: self_crossed,
                    avg_price: request.price,
                }
            },
            venue_time: None,
        })
    }

    async fn cancel(&self, order_id: VenueOrderId) -> Result<CancelAck, VenueError> {
        let mut state = self.lock();
        let outcome = match state.orders.remove(&order_id) {
            Some(order) => {
                let removed = Qty::clamped(order.queue.ours);
                state.account.unlock(
                    order.request.side,
                    &order.request.token,
                    order
                        .request
                        .price
                        .notional(removed, pm_core::Rounding::AgainstUs),
                    removed,
                );
                CancelOutcome::Cancelled { removed }
            }
            // Already gone -- filled, or never existed. The venue does not distinguish,
            // and neither do we.
            None => CancelOutcome::NotFound,
        };
        Ok(CancelAck {
            results: vec![(order_id, outcome)],
        })
    }

    async fn cancel_batch(
        &self,
        order_ids: Vec<VenueOrderId>,
    ) -> Result<CancelAck, VenueError> {
        let mut results = Vec::with_capacity(order_ids.len());
        for id in order_ids {
            let ack = self.cancel(id).await?;
            results.extend(ack.results);
        }
        Ok(CancelAck { results })
    }

    async fn cancel_market(&self, condition: &ConditionId) -> Result<CancelAck, VenueError> {
        let ids: Vec<_> = self
            .lock()
            .orders
            .iter()
            .filter(|(_, order)| &order.request.condition == condition)
            .map(|(id, _)| id.clone())
            .collect();
        self.cancel_batch(ids).await
    }

    async fn cancel_all(&self) -> Result<CancelAck, VenueError> {
        let ids: Vec<_> = self.lock().orders.keys().cloned().collect();
        self.cancel_batch(ids).await
    }

    async fn open_orders(
        &self,
        filter: OpenOrdersFilter,
    ) -> Result<Vec<VenueOrder>, VenueError> {
        Ok(self
            .lock()
            .orders
            .iter()
            .filter(|(_, order)| {
                filter
                    .condition
                    .as_ref()
                    .is_none_or(|c| &order.request.condition == c)
                    && filter
                        .token
                        .as_ref()
                        .is_none_or(|t| &order.request.token == t)
            })
            .map(|(id, order)| VenueOrder {
                order_id: id.clone(),
                client_order_id: Some(order.request.client_order_id),
                token: order.request.token.clone(),
                side: order.request.side,
                price: order.request.price,
                original_size: order.request.size,
                remaining: Qty::clamped(order.queue.ours),
            })
            .collect())
    }

    async fn trades(&self, _filter: TradesFilter) -> Result<Vec<VenueTrade>, VenueError> {
        Ok(self.lock().trades.clone())
    }

    async fn positions(&self) -> Result<Vec<VenuePosition>, VenueError> {
        Ok(self
            .lock()
            .account
            .positions()
            .map(|(token, size)| VenuePosition {
                token: token.clone(),
                size,
            })
            .collect())
    }

    async fn collateral(&self) -> Result<CollateralSnapshot, VenueError> {
        let balance = self.lock().account.usdc();
        Ok(CollateralSnapshot {
            balance,
            // Simulated allowance is unlimited; approvals are a live-venue concern.
            allowance: Usdc::from_decimal(Decimal::from(i64::MAX), pm_core::Rounding::ForUs),
        })
    }

    async fn heartbeat(&self) -> Result<(), VenueError> {
        Ok(())
    }
}

/// Convenience for tests and wiring: a client order id source is not the venue's job,
/// but a paper run needs one.
pub fn sim_cloid(counter: u64) -> ClientOrderId {
    ClientOrderId {
        process_nonce: 0,
        counter,
    }
}

