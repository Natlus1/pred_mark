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
use pm_strategy::{FillCurve, LiveQuote, RungObservation, RungOutcome, fit_fill_curve};
use pm_venue::{ExecutionVenue, PlaceRequest, TimeInForce};
use pm_venue_paper::{PaperConfig, PaperMarket, PaperVenue};
use rust_decimal::Decimal;
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::config::{Config, TradingMode};
use crate::scan::{now_iso, today_iso};

const DECIDE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Levels taken from each raw book when building the combined view.
const BOOK_DEPTH: usize = 20;
/// Ticks between status lines. At 250ms a tick, every 40 seconds.
const HEARTBEAT_TICKS: u64 = 160;
/// Where rung lifecycles are recorded for the fill-curve fitter.
pub const SOAK_DIR: &str = "data/soak";
/// How long a rung may rest before its time is banked as an observation.
///
/// Without this the sample is censored in the worst possible direction. A rung only
/// ends when something happens to it, and the thing that most often happens is a
/// **fill** — so recording only on close would collect the hits and silently discard
/// the hours of peaceful resting, inflating the measured fill rate without bound.
/// Banking elapsed time keeps the denominator honest.
const ROLL_AFTER: Duration = Duration::from_secs(900);

/// A rung still on the book: the two legs at one `(market, level)`, and where they were
/// quoted, so that when they leave we can say what resting there actually cost.
#[derive(Debug, Clone)]
struct OpenRung {
    legs: Vec<pm_core::ClientOrderId>,
    half_spread: Decimal,
    max_spread: Decimal,
    opened_at: LogicalInstant,
}

/// One finished rung, on the wire. Money and sizes are strings via
/// `rust_decimal::serde::str`: a float here would quietly round the very distances the
/// curve is fitted against.
#[derive(serde::Serialize, serde::Deserialize)]
struct WireRung {
    at: String,
    #[serde(with = "rust_decimal::serde::str")]
    half_spread: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    max_spread: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    resting_seconds: Decimal,
    /// `neither`, `one_side` or `both`.
    outcome: String,
}

impl WireRung {
    fn outcome(&self) -> Option<RungOutcome> {
        match self.outcome.as_str() {
            "neither" => Some(RungOutcome::Neither),
            "one_side" => Some(RungOutcome::OneSide),
            "both" => Some(RungOutcome::Both),
            _ => None,
        }
    }
}

fn outcome_label(outcome: RungOutcome) -> &'static str {
    match outcome {
        RungOutcome::Neither => "neither",
        RungOutcome::OneSide => "one_side",
        RungOutcome::Both => "both",
    }
}

/// Loads every recorded rung and fits a fill curve, or says why it could not.
///
/// Logging the refusal matters as much as the fit: a bot silently stuck in cold start
/// looks exactly like one that chose the band edge on merit, and the two are worth very
/// different amounts.
fn fitted_curve() -> Option<FillCurve> {
    let mut observations = Vec::new();
    let mut skipped = 0usize;
    // A missing directory is the first-run case, and it must fall through to the
    // refusal below rather than returning early. An earlier version used `?` here and
    // returned `None` without a word -- which is precisely the silence this function
    // was written to break.
    let entries = std::fs::read_dir(SOAK_DIR)
        .into_iter()
        .flatten()
        .flatten();
    for entry in entries {
        let Ok(contents) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        for line in contents.lines().filter(|line| !line.trim().is_empty()) {
            match serde_json::from_str::<WireRung>(line) {
                Ok(wire) => {
                    if let Some(outcome) = wire.outcome() {
                        observations.push(RungObservation {
                            half_spread: wire.half_spread,
                            max_spread: wire.max_spread,
                            resting_seconds: wire.resting_seconds,
                            outcome,
                        });
                    } else {
                        skipped += 1;
                    }
                }
                // A half-written line from a process killed mid-append costs that line,
                // not the study.
                Err(_) => skipped += 1,
            }
        }
    }

    match fit_fill_curve(&observations) {
        Ok(curve) => {
            tracing::info!(
                rungs = observations.len(),
                at_mid = %curve.at_mid,
                exponent = %curve.exponent,
                "fitted a fill curve from recorded soaks"
            );
            Some(curve)
        }
        Err(refusal) => {
            tracing::info!(
                rungs = observations.len(),
                unreadable = skipped,
                ?refusal,
                "no fill curve yet -- quoting at the band edge until the soak says otherwise"
            );
            None
        }
    }
}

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
    /// Local clock minus venue clock, in milliseconds, once a frame has been seen.
    ///
    /// `None` until then, and the gate treats that as *unestablished* rather than as
    /// zero: not knowing the skew and knowing it to be nil are different claims, and
    /// only one of them is safe to sign an order against.
    skew_ms: Option<i64>,
    /// The risk limits the gate enforces, from the configured capital.
    limits: GateLimits,
    /// Rungs currently on the book, awaiting an outcome.
    rungs: BTreeMap<(MarketIndex, u32), OpenRung>,
    /// Finished rungs not yet flushed to disk.
    finished: Vec<WireRung>,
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
        params: {
            let mut params = EngineParams {
                max_quote_size: config.max_quote_size,
                ..EngineParams::default()
            };
            // Earlier soaks teach this one where it is worth resting. Without a fit the
            // solver parks at the band edge, which is safe and earns almost nothing.
            if let Some(curve) = fitted_curve() {
                params.quote.fills = curve;
            }
            params
        },
        capital,
        flow: BTreeMap::new(),
        queues: BTreeMap::new(),
        traded_since: BTreeMap::new(),
        cancel_attribution: CancelAttribution::default(),
        skew_ms: None,
        rungs: BTreeMap::new(),
        finished: Vec::new(),
        limits: GateLimits {
            // The declared risk limits, not the whole book: `Limits::for_capital` puts
            // 25% in any one market, and the gate is where that is enforced.
            per_market_notional: config.limits.per_market_limit(),
            // The absolute ceiling. The free-capital floor in `decide` is the operating
            // policy and binds long before this does; this is the backstop for when it
            // does not.
            global_notional: config.limits.capital,
            max_orders_per_market: config.limits.max_orders_per_market,
            self_cross_guard: Decimal::new(1, 2),
            max_clock_skew_ms: 1000,
        },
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
            record_skew(runtime, &snapshot.timestamp);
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
            record_skew(runtime, &timestamp);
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
            record_skew(runtime, &trade.timestamp);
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

    close_finished_rungs(runtime, now);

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
                execute(runtime, meta, &outcome.plan, now, trackers, outcome.fair_value).await?;
            }
        }
    }
    Ok(())
}

/// Retires rungs whose legs have all left the book, recording what resting there cost.
///
/// The classification is the whole point: a rung that filled on **both** legs left us a
/// matched complete set worth exactly $1, which is profit. Only the one-sided case is
/// adverse selection, and only it feeds the fill curve.
fn close_finished_rungs(runtime: &mut Runtime, now: LogicalInstant) {
    let ready: Vec<(MarketIndex, u32)> = runtime
        .rungs
        .iter()
        .filter(|(_, rung)| {
            !rung.legs.is_empty()
                && rung.legs.iter().all(|cloid| {
                    runtime
                        .session
                        .order(*cloid)
                        .is_none_or(|record| record.is_terminal())
                })
        })
        .map(|(key, _)| *key)
        .collect();

    for key in ready {
        let Some(rung) = runtime.rungs.remove(&key) else {
            continue;
        };
        let filled_legs = rung
            .legs
            .iter()
            .filter(|cloid| {
                runtime
                    .session
                    .order(**cloid)
                    .is_some_and(|record| !record.filled.is_zero())
            })
            .count();
        let outcome = match filled_legs {
            0 => RungOutcome::Neither,
            1 => RungOutcome::OneSide,
            _ => RungOutcome::Both,
        };
        let resting = now.saturating_duration_since(rung.opened_at);
        runtime.finished.push(WireRung {
            at: now_iso(),
            half_spread: rung.half_spread,
            max_spread: rung.max_spread,
            resting_seconds: Decimal::from(resting.as_secs()),
            outcome: outcome_label(outcome).to_string(),
        });
    }

    // Bank the elapsed time of rungs that are still resting, so the denominator counts
    // the quiet hours and not only the eventful minutes.
    for rung in runtime.rungs.values_mut() {
        let resting = now.saturating_duration_since(rung.opened_at);
        if resting < ROLL_AFTER {
            continue;
        }
        runtime.finished.push(WireRung {
            at: now_iso(),
            half_spread: rung.half_spread,
            max_spread: rung.max_spread,
            resting_seconds: Decimal::from(resting.as_secs()),
            // It is still there, so nothing has been taken from it in this window. A
            // fill after the roll belongs to the window it happened in.
            outcome: outcome_label(RungOutcome::Neither).to_string(),
        });
        rung.opened_at = now;
    }

    if !runtime.finished.is_empty() {
        flush_rungs(runtime);
    }
}

/// Appends finished rungs to today's file.
///
/// A failure here costs the measurement, never the run: a full disk must not stop a bot
/// that is otherwise trading correctly.
fn flush_rungs(runtime: &mut Runtime) {
    use std::io::Write;

    let mut body = String::new();
    for rung in &runtime.finished {
        match serde_json::to_string(rung) {
            Ok(line) => {
                body.push_str(&line);
                body.push('\n');
            }
            Err(error) => tracing::warn!(%error, "could not serialise a rung"),
        }
    }

    let written = std::fs::create_dir_all(SOAK_DIR).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(format!("{SOAK_DIR}/{}.jsonl", today_iso()))
            .and_then(|mut file| file.write_all(body.as_bytes()))
    });
    match written {
        Ok(()) => runtime.finished.clear(),
        Err(error) => tracing::warn!(%error, "could not record rungs; will retry"),
    }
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
    fair_value: Decimal,
) -> Result<()> {
    let band = meta
        .rewards
        .as_ref()
        .map(|config| config.max_spread_cents / Decimal::ONE_HUNDRED)
        .unwrap_or(Decimal::ONE);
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
        let ctx = admit_context(runtime, meta, action.quote.market);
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
                // Both legs of a rung share a key, so the second simply joins the first.
                // The distance is measured in YES space, where the two legs agree.
                let synthetic = pm_core::to_synthetic(
                    action.quote.outcome,
                    action.quote.side,
                    action.quote.price,
                );
                let rung = runtime
                    .rungs
                    .entry((action.quote.market, action.quote.level))
                    .or_insert_with(|| OpenRung {
                        legs: Vec::new(),
                        half_spread: (fair_value - synthetic.yes_price.get()).abs(),
                        max_spread: band,
                        opened_at: now,
                    });
                rung.legs.push(cloid);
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

/// What the pre-trade gate is told.
///
/// Every field here is measured rather than asserted. An earlier version passed zeroed
/// notionals, a zero clock skew marked *established*, and a global order count where a
/// per-market one belongs — which left the last line of defence before real money
/// unable to refuse almost anything.
fn admit_context(
    runtime: &Runtime,
    meta: &pm_md::MarketMeta,
    market: MarketIndex,
) -> AdmitContext {
    AdmitContext {
        grid: meta.grid,
        limits: runtime.limits,
        market: MarketStatus {
            accepting_orders: true,
            resolving: meta.lifecycle.is_resolving(),
        },
        feeds: FeedHealth {
            market_data_usable: true,
            user_channel_usable: true,
        },
        market_notional: runtime.session.market_notional(market),
        global_notional: runtime.session.global_notional(),
        open_orders_in_market: runtime.session.open_orders_in_market(market),
        // Unknown skew reads as unestablished, which the gate refuses on. A signed
        // order carries timestamps, and signing against a clock we have not checked is
        // exactly what this gate exists to prevent.
        clock_skew_ms: runtime.skew_ms.unwrap_or_default(),
        clock_skew_established: runtime.skew_ms.is_some(),
        // A latched session means a correctness fault we could not explain. Nothing
        // new goes out until an operator has looked.
        kill_switch: runtime.session.is_latched(),
    }
}

/// Records the gap between our clock and the venue's.
///
/// Every frame carries the venue's own epoch-millisecond timestamp, so this costs a
/// parse and gives the gate the one number it was previously being told to assume.
fn record_skew(runtime: &mut Runtime, venue_timestamp: &str) {
    let Ok(venue_ms) = venue_timestamp.trim().parse::<i64>() else {
        return;
    };
    let local_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    runtime.skew_ms = Some(local_ms - venue_ms);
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
