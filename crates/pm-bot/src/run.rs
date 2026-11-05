//! The `run` command: the trading loop.
//!
//! # Shape
//!
//! One task, one `select!`. Market data is applied the instant it arrives and only a
//! *dirty set* is carried forward; a 250ms timer drains that set and decides. Nothing
//! queues market data, which is the point:
//!
//! **Deltas are absolute level replacements** (`pm_md::feed`), so a dropped one does
//! not degrade the book, it silently corrupts it. A channel between the reader and the
//! decider could fill, and the only two things to do with a full channel — block the
//! reader or drop a message — are both wrong here. Applying inline removes the choice,
//! and the dirty set coalesces by construction: a market touched forty times in 250ms
//! is decided once.
//!
//! The 250ms cadence is not a latency compromise either. The venue samples reward
//! scores roughly once a *minute* and the differ enforces `min_rest: 2s`, so a faster
//! pipeline would spend effort on the one axis that does not pay.
//!
//! # Per-token resync
//!
//! A book that diverges from the venue's reported touch is reset **on its own token**
//! rather than by rebuilding the whole connection. Dropping every book over one bad
//! token is survivable at two tokens and catastrophic at a hundred, where it would
//! mean near-permanent blindness.
//!
//! # What this is not yet
//!
//! `TradingMode::Live` is refused here. The loop drives [`PaperVenue`], whose matching
//! engine is fed from the same book stream, and whose alarms fail the run.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use pm_core::{Clock, LogicalInstant, MarketIndex, Outcome, SystemClock, TokenId, Usdc};
use pm_engine::{AdmitContext, AdmitError, Decision, Dispatch, EngineParams, Session};
use pm_md::{
    ApplyOutcome, BookTracker, EventMeta, MarketEvent, SyntheticBook,
};
use pm_oms::gate::{FeedHealth, Limits as GateLimits, MarketStatus};
use pm_rewards::{RestingLevel, RewardParams};
use pm_signal::{CancelAttribution, FlowTracker, QueueSlot};
use pm_risk::{Band, BandMachine};
use pm_strategy::LiveQuote;
use pm_venue::{ExecutionVenue, PlaceRequest, TimeInForce};
use pm_venue_paper::{PaperConfig, PaperMarket, PaperVenue};
use rust_decimal::Decimal;
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::config::{Config, TradingMode};

const DECIDE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Levels taken from each raw book when building the combined view.
const BOOK_DEPTH: usize = 20;
/// Ticks between status lines. At 250ms a tick, every 40 seconds.
const HEARTBEAT_TICKS: u64 = 160;

#[derive(serde::Serialize)]
struct Subscription<'a> {
    assets_ids: &'a [String],
    #[serde(rename = "type")]
    channel_type: &'static str,
}

enum ConnectionEnd {
    Reconnect,
    Shutdown,
}

/// The horizon whose decayed volume feeds the queue-exposure estimate: 60 seconds,
/// long enough to smooth a thin market and short enough to still be about *now*.
const VOLUME_HORIZON: usize = 1;

/// Everything the loop carries between ticks.
struct Runtime {
    venue: PaperVenue,
    session: Session,
    /// Order flow per market, from prints and level changes.
    flow: BTreeMap<MarketIndex, FlowTracker>,
    /// Where each of our resting orders sits in the queue at its price.
    queues: BTreeMap<pm_core::ClientOrderId, QueueSlot>,
    /// Volume printed at a price since the last level change there, so the queue model
    /// can tell a trade from a cancel.
    traded_since: BTreeMap<(TokenId, Decimal), Decimal>,
    cancel_attribution: CancelAttribution,
    bands: BandMachine,
    clock: SystemClock,
    params: EngineParams,
    capital: Usdc,
    /// Counts of each idle reason, so a quiet engine is explicable.
    idle_census: BTreeMap<String, u64>,
    ticks: u64,
}

pub async fn run(config: &Config, event: EventMeta) -> Result<()> {
    if config.mode == TradingMode::Live {
        bail!(
            "`run` drives the paper venue only. Live trading needs the reward constants \
             verified first -- see Phase 2b in docs/plan.md."
        );
    }

    let markets: Vec<PaperMarket> = event
        .markets
        .iter()
        .map(|market| PaperMarket {
            condition: market.condition_id.clone(),
            yes: market.yes.id.clone(),
            no: market.no.id.clone(),
            grid: market.grid,
            fees: market.fees,
        })
        .collect();
    if markets.is_empty() {
        bail!("event {} has no deployed markets to quote", event.slug);
    }

    let capital = config.limits.capital;
    let clock = SystemClock::new(pm_core::SkewEstimate::new());
    let mut runtime = Runtime {
        venue: PaperVenue::new(markets, capital, PaperConfig::default()),
        session: Session::new(process_nonce(), capital),
        bands: BandMachine::new(&clock),
        clock,
        params: EngineParams {
            max_quote_size: config.max_quote_size,
            ..EngineParams::default()
        },
        capital,
        flow: BTreeMap::new(),
        queues: BTreeMap::new(),
        traded_since: BTreeMap::new(),
        cancel_attribution: CancelAttribution::default(),
        idle_census: BTreeMap::new(),
        ticks: 0,
    };

    tracing::info!(
        event = %event.title,
        markets = event.markets.len(),
        capital = %capital,
        quote_size = %config.max_quote_size,
        free_capital_floor = %runtime.params.free_capital_floor,
        "starting paper run"
    );

    let asset_ids: Vec<String> = event
        .token_ids()
        .iter()
        .map(|token| token.as_str().to_owned())
        .collect();

    let mut backoff = Duration::from_secs(1);
    loop {
        match connect_async(&config.ws_url).await {
            Ok((socket, _)) => {
                backoff = Duration::from_secs(1);
                match stream(socket, config, &event, &asset_ids, &mut runtime).await {
                    Ok(ConnectionEnd::Shutdown) => {
                        report(&runtime);
                        return Ok(());
                    }
                    Ok(ConnectionEnd::Reconnect) => {
                        tracing::warn!("connection closed; reconnecting")
                    }
                    Err(error) => {
                        report(&runtime);
                        return Err(error);
                    }
                }
            }
            Err(error) => tracing::error!(%error, url = %config.ws_url, "connect failed"),
        }

        tokio::select! {
            _ = sleep(backoff) => {}
            _ = tokio::signal::ctrl_c() => {
                report(&runtime);
                return Ok(());
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn stream<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    _config: &Config,
    event: &EventMeta,
    asset_ids: &[String],
    runtime: &mut Runtime,
) -> Result<ConnectionEnd>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut writer, mut reader) = socket.split();
    writer
        .send(Message::Text(
            serde_json::to_string(&Subscription {
                assets_ids: asset_ids,
                channel_type: "market",
            })?
            .into(),
        ))
        .await
        .context("sending market subscription")?;

    // Owned here and nowhere else. A reconnect drops the whole map, so stale levels
    // cannot leak across connections.
    let mut trackers: BTreeMap<TokenId, BookTracker> = event
        .token_ids()
        .into_iter()
        .map(|token| (token, BookTracker::new()))
        .collect();
    let token_index = event.token_index();

    let mut dirty: BTreeSet<MarketIndex> = BTreeSet::new();
    // Markets needing a cancel *now* rather than on the next coalesced tick.
    let mut urgent: BTreeSet<MarketIndex> = BTreeSet::new();
    let mut ticker = interval(DECIDE_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(error) = tick(runtime, event, &trackers, &mut dirty).await {
                    // A failed tick is fatal: it means the venue or the ledger is in a
                    // state the loop cannot reason about.
                    let _ = writer.send(Message::Close(None)).await;
                    return Err(error);
                }
            }
            incoming = reader.next() => {
                let text = match incoming {
                    Some(Ok(Message::Text(text))) => text.to_string(),
                    Some(Ok(Message::Binary(bytes))) => match std::str::from_utf8(&bytes) {
                        Ok(text) => text.to_owned(),
                        Err(error) => {
                            tracing::warn!(%error, "ignoring non-UTF-8 frame");
                            continue;
                        }
                    },
                    Some(Ok(Message::Ping(payload))) => {
                        writer.send(Message::Pong(payload)).await?;
                        continue;
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(ConnectionEnd::Reconnect),
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => return Err(error.into()),
                };
                if text == "PONG" {
                    continue;
                }

                let events = match pm_md::decode(&text) {
                    Ok(events) => events,
                    Err(error) => {
                        tracing::warn!(%error, "ignoring malformed frame");
                        continue;
                    }
                };
                for decoded in events {
                    ingest(decoded, &mut trackers, &token_index, &mut dirty, &mut urgent, runtime);
                }
                // The fast path runs inline, before the next coalescing tick, because
                // what it does is strictly risk-reducing: it only ever cancels.
                for market in std::mem::take(&mut urgent) {
                    cancel_market(runtime, market).await;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutting down: cancelling every resting order");
                let _ = runtime.venue.cancel_all().await;
                let _ = writer.send(Message::Close(None)).await;
                return Ok(ConnectionEnd::Shutdown);
            }
        }
    }
}

/// Applies one market-data event to the books and to the paper venue's matching engine.
///
/// Infallible by design: there is no market-data condition that should stop the loop,
/// only ones that should mark a book unusable.
fn ingest(
    event: MarketEvent,
    trackers: &mut BTreeMap<TokenId, BookTracker>,
    token_index: &BTreeMap<TokenId, (MarketIndex, Outcome)>,
    dirty: &mut BTreeSet<MarketIndex>,
    urgent: &mut BTreeSet<MarketIndex>,
    runtime: &mut Runtime,
) {
    match event {
        MarketEvent::Snapshot(snapshot) => {
            let token = TokenId::new(&snapshot.asset_id);
            if let Some(tracker) = trackers.get_mut(&token) {
                tracker.apply_snapshot(*snapshot);
                if let Some(book) = tracker.book() {
                    runtime.venue.set_book(token.clone(), book.clone());
                }
                if let Some((market, _)) = token_index.get(&token) {
                    dirty.insert(*market);
                }
            }
        }
        MarketEvent::PriceChanges {
            timestamp, changes, ..
        } => {
            for change in changes {
                let token = TokenId::new(&change.asset_id);
                let Some(tracker) = trackers.get_mut(&token) else {
                    continue;
                };
                // The prior size, read *before* the change is applied. Deltas are
                // absolute level replacements, so this is the only moment the
                // difference is recoverable.
                let prior = tracker
                    .book()
                    .map(|book| book.size_at(change.side, change.price))
                    .unwrap_or(Decimal::ZERO);
                match tracker.apply_change(&change, &timestamp) {
                    ApplyOutcome::Diverged { ours, theirs } => {
                        // Reset this token only. Rebuilding the connection would drop
                        // every book, which at a hundred tokens is near-permanent
                        // blindness over one bad level.
                        tracing::warn!(
                            token = %token,
                            ?ours,
                            ?theirs,
                            "book diverged; resyncing this token only"
                        );
                        tracker.reset();
                    }
                    ApplyOutcome::AwaitingSnapshot => {}
                    _ => {
                        if let Some(book) = tracker.book() {
                            runtime.venue.set_book(token.clone(), book.clone());
                        }
                        let now = runtime.clock.now();
                        let side = aggressor_of(change.side);
                        // What printed at this price since the last change here. Lets
                        // the queue model separate a trade, which advances us, from a
                        // cancel, which is ambiguous.
                        let traded = runtime
                            .traded_since
                            .remove(&(token.clone(), change.price))
                            .unwrap_or(Decimal::ZERO);

                        if let Some((market, _)) = token_index.get(&token) {
                            runtime
                                .flow
                                .entry(*market)
                                .or_insert_with(|| FlowTracker::with_default_horizons(now))
                                .on_level_change(side, change.size - prior, now);
                            dirty.insert(*market);
                        }

                        // Our own queue slots at this level.
                        let policy = runtime.cancel_attribution;
                        for slot in runtime.queues.values_mut().filter(|slot| {
                            slot.price == change.price && slot.side == side
                        }) {
                            slot.apply_level_change(change.size, traded, policy);
                        }

                        // The venue's matching engine needs it too, or a resting order
                        // never sees the queue in front of it move.
                        runtime.venue.on_level_change(
                            &token,
                            change.side,
                            change.price,
                            change.size,
                            traded,
                        );
                    }
                }
            }
        }
        MarketEvent::LastTrade(trade) => {
            let token = TokenId::new(&trade.asset_id);
            if let Some(tracker) = trackers.get_mut(&token) {
                tracker.record_trade(&trade);
            }
            let now = runtime.clock.now();
            let aggressor = aggressor_of(trade.side);

            if let Some((market, _)) = token_index.get(&token) {
                runtime
                    .flow
                    .entry(*market)
                    .or_insert_with(|| FlowTracker::with_default_horizons(now))
                    .on_trade(trade.size, aggressor, now);
                dirty.insert(*market);
            }
            // Held until the level change at this price arrives, which is what needs to
            // know how much of the shrinkage was a trade rather than a cancel.
            *runtime
                .traded_since
                .entry((token.clone(), trade.price))
                .or_default() += trade.size;

            // Drives the paper fills.
            runtime
                .venue
                .on_trade(&token, trade.price, trade.size, aggressor);
        }
        MarketEvent::TickSizeChange {
            asset_id,
            new_tick_size,
            ..
        } => {
            // Every resting quote's price validity is now in question, so this is one
            // of the few things that must not wait for the coalescing timer.
            tracing::warn!(%asset_id, %new_tick_size, "tick size changed");
            let token = TokenId::new(&asset_id);
            if let Some(tracker) = trackers.get_mut(&token) {
                tracker.record_tick_size(new_tick_size);
            }
            if let Some((market, _)) = token_index.get(&token) {
                dirty.insert(*market);
                // Fast path. Every resting price in this market was snapped to a grid
                // that no longer exists, so waiting up to 250ms for the coalescing
                // timer would leave invalid quotes live for no benefit. Risk-reducing
                // only, and `CancelReason::Risk` is already exempt from the churn
                // budget.
                urgent.insert(*market);
            }
        }
        MarketEvent::MarketResolved { market: resolved, .. } => {
            tracing::error!(%resolved, "market resolved mid-session");
            // The state space has collapsed. Nothing resting in it can be correct.
            for (token, (index, _)) in token_index {
                if token.as_str() == resolved {
                    urgent.insert(*index);
                    dirty.insert(*index);
                }
            }
        }
        MarketEvent::Unhandled { event_type } => {
            tracing::debug!(%event_type, "unmodelled event type");
        }
        // Liveness only; it moves no book and dirties nothing.
        MarketEvent::Pong => {}
    }
}

/// One decision cycle over every dirty market.
async fn tick(
    runtime: &mut Runtime,
    event: &EventMeta,
    trackers: &BTreeMap<TokenId, BookTracker>,
    dirty: &mut BTreeSet<MarketIndex>,
) -> Result<()> {
    runtime.ticks += 1;
    // A soak runs for hours and its normal state is quiet, so it has to say so
    // periodically. Silence is indistinguishable from a wedged loop otherwise.
    if runtime.ticks % HEARTBEAT_TICKS == 0 {
        // Per market, because the aggregate hides the one thing worth seeing: a market
        // quoted on one leg only, which scores `x/c` and carries full exposure.
        let per_market: Vec<usize> = (0..event.markets.len())
            .map(|index| {
                runtime
                    .session
                    .live_quotes(MarketIndex(index as u16))
                    .len()
            })
            .collect();
        tracing::info!(
            ticks = runtime.ticks,
            open_orders = runtime.session.open_order_count(),
            legs_per_market = ?per_market,
            free = %runtime.session.ledger().collateral().free(),
            idle = ?runtime.idle_census,
            "heartbeat"
        );
    }

    // Fills first: a decision taken against a stale position is a decision about a
    // portfolio we do not have.
    for trade in runtime.venue.drain_fills() {
        runtime.session.on_fill(&trade);
        tracing::info!(
            token = %trade.token,
            size = %trade.size,
            price = %trade.price,
            "fill"
        );
    }

    // Either alarm means a correctness hole, and the soak's whole purpose is to find
    // them. Failing the run is the point.
    let alarms = runtime.venue.drain_alarms();
    if let Some(alarm) = alarms.first() {
        bail!("paper venue raised {alarm:?} -- the run has found a correctness fault");
    }
    for code in runtime.session.drain_alarms() {
        tracing::error!(?code, "oms alarm");
    }
    if runtime.session.is_latched() {
        bail!("the order session latched on a correctness fault");
    }

    let now = runtime.clock.now();
    let band = step_band(runtime, now);

    // Reap queue slots whose orders are gone. Without this the map grows for the life
    // of the process and `queue_ahead` starts reporting positions we no longer hold.
    runtime
        .queues
        .retain(|cloid, _| runtime.session.order(*cloid).is_some_and(|o| !o.is_terminal()));

    for market_index in std::mem::take(dirty) {
        let Some(meta) = event.markets.get(market_index.get()) else {
            continue;
        };
        let decision = {
            let state = build_state(runtime, meta, market_index, trackers, now);
            let Some(state) = state else {
                continue;
            };
            let portfolio = pm_engine::PortfolioState {
                capital: runtime.capital,
                free_collateral: Usdc::from_decimal(
                    runtime.session.ledger().collateral().free(),
                    pm_core::Rounding::AgainstUs,
                ),
                band,
                utilisation: Decimal::ZERO,
                has_headroom: true,
            };
            pm_engine::decide(&state, &portfolio, &runtime.params, now)
        };

        match decision {
            Decision::Idle(idle) => {
                *runtime
                    .idle_census
                    .entry(format!("{idle:?}"))
                    .or_default() += 1;
            }
            Decision::Act(outcome) => {
                execute(runtime, meta, &outcome.plan, now, trackers).await?;
            }
        }
    }
    Ok(())
}

/// Steps the risk band on the current utilisation.
fn step_band(runtime: &mut Runtime, now: LogicalInstant) -> Band {
    let free = runtime.session.ledger().collateral().free();
    let capital = runtime.capital.get();
    let utilisation = if capital > Decimal::ZERO {
        ((capital - free) / capital).clamp(Decimal::ZERO, Decimal::ONE)
    } else {
        Decimal::ONE
    };
    runtime.bands.step(utilisation, &[], now)
}

/// Assembles one market's view for the decision core.
fn build_state(
    runtime: &Runtime,
    meta: &pm_md::MarketMeta,
    market: MarketIndex,
    trackers: &BTreeMap<TokenId, BookTracker>,
    now: LogicalInstant,
) -> Option<pm_engine::MarketState> {
    let yes = trackers.get(&meta.yes.id)?;
    let no = trackers.get(&meta.no.id);
    if !yes.is_usable() {
        return None;
    }
    let combined = SyntheticBook::build(
        market,
        yes.book(),
        no.and_then(BookTracker::book),
        BOOK_DEPTH,
    );

    let levels = |source: &[pm_md::synthetic_book::SyntheticLevel]| -> Vec<RestingLevel> {
        source
            .iter()
            .map(|level| RestingLevel::new(level.yes_price, level.size))
            .collect()
    };

    // Our own resting orders, in the differ's terms.
    let live: Vec<LiveQuote> = runtime.session.live_quotes(market);
    let delta = live_delta(runtime, meta);

    Some(pm_engine::MarketState {
        market,
        yes_token: meta.yes.id.clone(),
        no_token: meta.no.id.clone(),
        grid: meta.grid,
        fees: meta.fees,
        bids: levels(combined.bids()),
        asks: levels(combined.asks()),
        rewards: meta.rewards.as_ref().map(|config| {
            RewardParams::from_venue(config.max_spread_cents, config.min_size, config.daily_rate)
        }),
        delta,
        // Signed by the aggressor. Only the sign steers the size lean; the magnitude
        // reaches the quote through the fill-rate estimate.
        flow: runtime
            .flow
            .get(&market)
            .and_then(|flow| flow.trade_imbalance(VOLUME_HORIZON, now))
            .unwrap_or(Decimal::ZERO),
        recent_volume: runtime
            .flow
            .get(&market)
            .map(|flow| flow.volume_at(VOLUME_HORIZON, now))
            .unwrap_or(Decimal::ZERO),
        // The *most exposed* leg, not the average: it is the one nearest the front that
        // gets hit, and averaging would hide it behind a sheltered one.
        queue_ahead: live
            .iter()
            .filter_map(|quote| runtime.queues.get(&quote.cloid))
            .map(|slot| slot.ahead)
            .min(),
        live,
        // Single-market marks only for now. The group consensus needs an exhaustive
        // outcome space, which most incentivised markets do not have.
        group_mark: None,
    })
}

/// Net YES exposure from settled inventory.
fn live_delta(runtime: &Runtime, meta: &pm_md::MarketMeta) -> Decimal {
    let ledger = runtime.session.ledger();
    ledger.inventory(&meta.yes.id).economic_position()
        - ledger.inventory(&meta.no.id).economic_position()
}

/// Sends one plan's cancels and places.
///
/// Cancels first whenever the differ asked for it. `PlaceThenCancel` is only chosen
/// when the places fit without the collateral the cancels would release, so obeying the
/// sequencing is what keeps a refresh from minting against itself.
async fn execute(
    runtime: &mut Runtime,
    meta: &pm_md::MarketMeta,
    plan: &pm_strategy::QuotePlan,
    now: pm_core::LogicalInstant,
    trackers: &BTreeMap<TokenId, BookTracker>,
) -> Result<()> {
    use pm_strategy::Sequencing;

    let cancels_first = matches!(plan.sequencing, Sequencing::CancelThenPlace);
    if cancels_first {
        send_cancels(runtime, plan).await;
    }

    // All or nothing, enforced here as well as in `decide`.
    //
    // `decide` refuses a market it cannot quote on both legs, but it does so against
    // the portfolio as a whole; the gate then admits legs one at a time and can refuse
    // the second on a per-market notional limit the first leg just consumed. That
    // leaves one leg resting — which under `Q_min` scores `x/c` rather than `x` while
    // carrying the full adverse-selection exposure of a two-sided quote. The soak found
    // exactly this: seven resting orders across six markets, an odd number because one
    // market was half-quoted.
    //
    // So anything admitted here is rolled back if a later leg is refused.
    let mut admitted_now: Vec<pm_core::ClientOrderId> = Vec::new();
    let mut refused: Option<String> = None;

    for action in &plan.places {
        let ctx = admit_context(runtime, meta);
        let admitted = runtime
            .session
            .admit(meta.condition_id.clone(), &action.quote, now, &ctx);
        match admitted {
            Ok((cloid, dispatches)) => {
                // We join the back of whatever is already resting at our price. Read
                // from the book *now*, before the order goes out: once it is live our
                // own size is in the level and cannot be separated from the queue.
                let resting = trackers
                    .get(&action.quote.token)
                    .and_then(BookTracker::book)
                    .map(|book| book.size_at(wire_side_of(action.quote.side), action.quote.price.get()))
                    .unwrap_or(Decimal::ZERO);
                runtime.queues.insert(
                    cloid,
                    QueueSlot::joining(
                        action.quote.side,
                        action.quote.price.get(),
                        resting,
                        action.quote.size,
                    ),
                );
                admitted_now.push(cloid);
                dispatch(runtime, meta, cloid, dispatches).await?;
            }
            Err(AdmitError::Rejected(reason)) => {
                refused = Some(format!("{reason:?}"));
                break;
            }
            Err(AdmitError::LedgerContradictedGate(error)) => {
                bail!("the ledger refused what the gate approved: {error}");
            }
        }
    }

    if let Some(reason) = refused {
        tracing::debug!(
            %reason,
            rolling_back = admitted_now.len(),
            "a leg was refused; unwinding the rest of the market's quote"
        );
        for cloid in admitted_now {
            let dispatches = runtime.session.request_cancel(cloid);
            cancel_each(runtime, dispatches).await;
        }
    }

    if !cancels_first {
        send_cancels(runtime, plan).await;
    }
    Ok(())
}

async fn send_cancels(runtime: &mut Runtime, plan: &pm_strategy::QuotePlan) {
    for action in &plan.cancels {
        let dispatches = runtime.session.request_cancel(action.cloid);
        cancel_each(runtime, dispatches).await;
    }
}

/// Pulls every resting order in one market, immediately.
///
/// The fast path. Used only where waiting would leave a quote live that is already
/// known to be wrong -- a tick-size change invalidates every snapped price, and a
/// resolution collapses the state space the quote was priced against.
async fn cancel_market(runtime: &mut Runtime, market: MarketIndex) {
    let resting = runtime.session.live_quotes(market);
    if resting.is_empty() {
        return;
    }
    tracing::warn!(?market, orders = resting.len(), "fast-path cancel");
    for quote in resting {
        let dispatches = runtime.session.request_cancel(quote.cloid);
        cancel_each(runtime, dispatches).await;
    }
}

/// Sends whatever cancels a dispatch list asks for, and feeds the venue's answer back.
async fn cancel_each(runtime: &mut Runtime, dispatches: Vec<Dispatch>) {
    {
        for dispatch in dispatches {
            if let Dispatch::Cancel(cloid) = dispatch
                && let Some(hash) = runtime.session.hash_of(cloid)
            {
                match runtime.venue.cancel(hash).await {
                    Ok(ack) => {
                        for (_, outcome) in ack.results {
                            match outcome {
                                pm_venue::CancelOutcome::Cancelled { removed } => {
                                    runtime.session.on_cancel_ack(cloid, removed);
                                }
                                pm_venue::CancelOutcome::NotFound => {
                                    runtime.session.on_cancel_not_found(cloid);
                                }
                                pm_venue::CancelOutcome::Refused { reason } => {
                                    tracing::warn!(%reason, "cancel refused");
                                }
                            }
                        }
                    }
                    Err(error) => tracing::warn!(%error, "cancel failed"),
                }
            }
        }
    }
}

/// Performs the venue work one dispatch list asks for.
async fn dispatch(
    runtime: &mut Runtime,
    meta: &pm_md::MarketMeta,
    cloid: pm_core::ClientOrderId,
    dispatches: Vec<Dispatch>,
) -> Result<()> {
    let mut pending = dispatches;
    while let Some(next) = pending.pop() {
        match next {
            Dispatch::Sign(cloid) => {
                // The paper venue has no signer, so the hash is synthesised locally --
                // but it is still bound *before* the submit, which is the property that
                // matters.
                let hash = pm_core::OrderHash::new(format!(
                    "paper-{}-{}",
                    cloid.process_nonce, cloid.counter
                ));
                pending.extend(runtime.session.on_signed(cloid, hash));
            }
            Dispatch::Submit(cloid) => {
                let Some(request) = build_request(runtime, meta, cloid) else {
                    continue;
                };
                match runtime.venue.place(request).await {
                    Ok(ack) => {
                        pending.extend(runtime.session.on_place_ack(&ack));
                    }
                    Err(error) => {
                        let determinacy = error.determinacy;
                        pending.extend(runtime.session.on_place_error(
                            cloid,
                            determinacy,
                            error.to_string(),
                        ));
                    }
                }
            }
            Dispatch::Cancel(cloid) => {
                if let Some(hash) = runtime.session.hash_of(cloid) {
                    let _ = runtime.venue.cancel(hash).await;
                }
            }
            Dispatch::Reconcile(cloid) => {
                tracing::warn!(?cloid, "order needs reconciliation");
            }
        }
    }
    let _ = cloid;
    Ok(())
}

fn build_request(
    runtime: &Runtime,
    meta: &pm_md::MarketMeta,
    cloid: pm_core::ClientOrderId,
) -> Option<PlaceRequest> {
    let terms = runtime.session.terms_of(cloid)?;
    Some(PlaceRequest {
        client_order_id: cloid,
        condition: meta.condition_id.clone(),
        token: terms.token,
        outcome: terms.outcome,
        side: terms.side,
        price: terms.price,
        size: terms.size,
        tif: TimeInForce::Gtc,
        post_only: true,
    })
}

fn admit_context(runtime: &Runtime, meta: &pm_md::MarketMeta) -> AdmitContext {
    AdmitContext {
        grid: meta.grid,
        limits: GateLimits {
            per_market_notional: runtime.capital,
            global_notional: runtime.capital,
            max_orders_per_market: 12,
            self_cross_guard: Decimal::new(1, 2),
            max_clock_skew_ms: 1000,
        },
        market: MarketStatus {
            accepting_orders: true,
            resolving: false,
        },
        feeds: FeedHealth {
            market_data_usable: true,
            user_channel_usable: true,
        },
        market_notional: Usdc::ZERO,
        global_notional: Usdc::ZERO,
        open_orders_in_market: runtime.session.open_order_count(),
        clock_skew_ms: 0,
        clock_skew_established: true,
        kill_switch: false,
    }
}

/// A per-process identifier, so orders from a previous run are recognisable as foreign.
fn process_nonce() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What the run did, printed on the way out.
///
/// The idle census is the headline. On a strategy whose normal state is quiet, "posted
/// nothing" is the expected outcome, and the only way to tell a working engine from a
/// broken one is to read *why* it stayed quiet.
fn report(runtime: &Runtime) {
    println!("\n=== paper run ===");
    println!("ticks: {}", runtime.ticks);
    println!("open orders: {}", runtime.session.open_order_count());
    println!("free collateral: {}", runtime.session.ledger().collateral().free());
    if runtime.idle_census.is_empty() {
        println!("idle reasons: none recorded");
    } else {
        println!("idle reasons:");
        for (reason, count) in &runtime.idle_census {
            println!("  {count:>6}  {reason}");
        }
    }
}

/// The taker's side of a print, as the matching engine needs it.
///
/// A print tagged `Buy` means a taker lifted an offer, which is what decides whether
/// the print consumed bids or asks -- and therefore whose queue moved.
/// Our side, as the book's wire representation names it.
fn wire_side_of(side: pm_core::Side) -> pm_md::WireSide {
    match side {
        pm_core::Side::Buy => pm_md::WireSide::Buy,
        pm_core::Side::Sell => pm_md::WireSide::Sell,
    }
}

fn aggressor_of(side: pm_md::WireSide) -> pm_core::Side {
    match side {
        pm_md::WireSide::Buy => pm_core::Side::Buy,
        pm_md::WireSide::Sell => pm_core::Side::Sell,
    }
}
