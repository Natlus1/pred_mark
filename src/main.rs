use std::{
    collections::HashMap,
    env,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use polymarket_orderbook::{
    credentials::print_clob_credentials,
    latency::{ClockAdjustedLatencySummary, LatencyMonitor, LatencySummary},
    market::{MarketRegistry, ResolvedAsset, resolve_event_assets},
    orderbook::{BookSnapshot, OrderBook, PriceChange, PriceChangeEvent},
};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
    time::{MissedTickBehavior, interval, sleep},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const DEFAULT_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Config {
    asset_ids: Vec<String>,
    markets: MarketRegistry,
    depth: usize,
    monitor_latency: bool,
    ws_url: String,
}

#[derive(Serialize)]
struct Subscription<'a> {
    assets_ids: &'a [String],
    #[serde(rename = "type")]
    channel_type: &'static str,
}

enum ConnectionEnd {
    Reconnect,
    Shutdown,
}

#[derive(Clone, Copy)]
enum BookLatency {
    Snapshot(LatencySummary),
    Delta(ClockAdjustedLatencySummary),
}

enum AssetUpdate {
    Snapshot {
        snapshot: BookSnapshot,
        latency: Option<BookLatency>,
    },
    Delta {
        change: PriceChange,
        timestamp: String,
        latency: Option<BookLatency>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // The HTTP SDK and WebSocket stack enable different rustls providers. Pick
    // one explicitly so binaries remain deterministic when both are compiled.
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Load local configuration if a .env file exists. Existing process-level
    // environment variables take precedence.
    dotenvy::dotenv().ok();

    if env::args().nth(1).as_deref() == Some("credentials") {
        return print_clob_credentials().await;
    }

    let mut config = Config::parse()?;
    resolve_config_assets(&mut config).await?;
    let mut retry_delay = Duration::from_secs(1);

    loop {
        eprintln!("connecting to {}", config.ws_url);
        match connect_async(&config.ws_url).await {
            Ok((socket, _response)) => {
                retry_delay = Duration::from_secs(1);
                match run_connection(socket, &config).await {
                    Ok(ConnectionEnd::Shutdown) => return Ok(()),
                    Ok(ConnectionEnd::Reconnect) => eprintln!("connection closed; reconnecting"),
                    Err(error) => eprintln!("connection error: {error:#}"),
                }
            }
            Err(error) => eprintln!("connect failed: {error}"),
        }

        tokio::select! {
            _ = sleep(retry_delay) => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
    }
}

async fn resolve_config_assets(config: &mut Config) -> Result<()> {
    if !config.asset_ids.is_empty() {
        return Ok(());
    }

    let event_url = env::var("POLYMARKET_EVENT_URL")
        .context("provide at least one asset ID or set POLYMARKET_EVENT_URL in .env")?;
    if event_url.contains("replace-with") {
        bail!("POLYMARKET_EVENT_URL still contains the placeholder value");
    }

    let assets = resolve_event_assets(&event_url).await?;
    eprintln!(
        "resolved {} outcome asset(s) from {event_url}",
        assets.len()
    );
    for asset in &assets {
        eprintln!(
            "  event={:?} market={:?} condition={} outcome={} type={} id={}",
            asset.event, asset.market, asset.condition_id, asset.outcome, asset.kind, asset.id
        );
    }
    config.asset_ids = assets.iter().map(|asset| asset.id.clone()).collect();
    config.markets = MarketRegistry::from_assets(assets);
    Ok(())
}

async fn run_connection<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    config: &Config,
) -> Result<ConnectionEnd>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut writer, mut reader) = socket.split();
    let subscription = serde_json::to_string(&Subscription {
        assets_ids: &config.asset_ids,
        channel_type: "market",
    })?;
    writer
        .send(Message::Text(subscription.into()))
        .await
        .context("sending market subscription")?;
    eprintln!("subscribed to {} asset(s)", config.asset_ids.len());

    let output_lock = Arc::new(Mutex::new(()));
    let mut asset_tasks = JoinSet::new();
    let asset_senders = spawn_asset_workers(config, output_lock, &mut asset_tasks);
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    let mut heartbeat_sent_at: Option<Instant> = None;
    let mut latency = config.monitor_latency.then(LatencyMonitor::default);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first tick completes immediately; consume it so the first PING is in 10s.
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if latency.is_some() {
                    heartbeat_sent_at = Some(Instant::now());
                }
                writer.send(Message::Text("PING".into())).await.context("sending heartbeat")?;
            }
            message = reader.next() => {
                match message {
                    Some(Ok(Message::Text(text))) if text == "PONG" => {
                        if let (Some(monitor), Some(sent_at)) = (latency.as_mut(), heartbeat_sent_at.take()) {
                            let elapsed_ms = i64::try_from(sent_at.elapsed().as_millis()).unwrap_or(i64::MAX);
                            print_heartbeat_latency(monitor.record_heartbeat_rtt(elapsed_ms));
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Err(error) = handle_payload(
                            text.as_ref(),
                            &asset_senders,
                            &mut latency,
                        ).await {
                            eprintln!("ignoring malformed message: {error:#}");
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        match std::str::from_utf8(&bytes) {
                            Ok(text) => {
                                if let Err(error) = handle_payload(
                                    text,
                                    &asset_senders,
                                    &mut latency,
                                ).await {
                                    eprintln!("ignoring malformed message: {error:#}");
                                }
                            }
                            Err(error) => eprintln!("ignoring non-UTF-8 binary message: {error}"),
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => writer.send(Message::Pong(payload)).await?,
                    Some(Ok(Message::Close(_))) | None => return Ok(ConnectionEnd::Reconnect),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.into()),
                }
            }
            _ = tokio::signal::ctrl_c() => {
                let _ = writer.send(Message::Close(None)).await;
                return Ok(ConnectionEnd::Shutdown);
            }
        }
    }
}

fn spawn_asset_workers(
    config: &Config,
    output_lock: Arc<Mutex<()>>,
    tasks: &mut JoinSet<()>,
) -> HashMap<String, mpsc::Sender<AssetUpdate>> {
    let mut senders = HashMap::with_capacity(config.asset_ids.len());

    for asset_id in &config.asset_ids {
        let (sender, receiver) = mpsc::channel(1_024);
        let metadata = config.markets.asset(asset_id).cloned();
        let output_lock = Arc::clone(&output_lock);
        let depth = config.depth;
        let worker_asset_id = asset_id.clone();
        tasks.spawn(async move {
            run_asset_worker(worker_asset_id, metadata, depth, receiver, output_lock).await;
        });
        senders.insert(asset_id.clone(), sender);
    }

    senders
}

async fn run_asset_worker(
    asset_id: String,
    metadata: Option<ResolvedAsset>,
    depth: usize,
    mut updates: mpsc::Receiver<AssetUpdate>,
    output_lock: Arc<Mutex<()>>,
) {
    let mut book: Option<OrderBook> = None;

    while let Some(update) = updates.recv().await {
        let (source, latency) = match update {
            AssetUpdate::Snapshot { snapshot, latency } => {
                book = Some(OrderBook::from_snapshot(snapshot));
                ("snapshot", latency)
            }
            AssetUpdate::Delta {
                change,
                timestamp,
                latency,
            } => {
                let Some(book) = book.as_mut() else {
                    eprintln!("ignoring delta for {asset_id} until its snapshot arrives");
                    continue;
                };
                book.apply_change(&change, &timestamp);
                ("delta", latency)
            }
        };

        let Some(book) = book.as_ref() else {
            continue;
        };
        let _output_guard = output_lock.lock().await;
        print_book(book, metadata.as_ref(), depth, source, latency);
    }
}

async fn handle_payload(
    payload: &str,
    asset_senders: &HashMap<String, mpsc::Sender<AssetUpdate>>,
    latency: &mut Option<LatencyMonitor>,
) -> Result<()> {
    let value: Value = serde_json::from_str(payload).context("decoding JSON")?;
    match value {
        Value::Array(events) => {
            for event in events {
                handle_event(event, asset_senders, latency).await?;
            }
        }
        event => handle_event(event, asset_senders, latency).await?,
    }
    Ok(())
}

async fn handle_event(
    value: Value,
    asset_senders: &HashMap<String, mpsc::Sender<AssetUpdate>>,
    latency: &mut Option<LatencyMonitor>,
) -> Result<()> {
    match value.get("event_type").and_then(Value::as_str) {
        Some("book") => {
            let snapshot: BookSnapshot = serde_json::from_value(value)?;
            let latency_summary = latency
                .as_mut()
                .and_then(|monitor| monitor.record_snapshot(&snapshot.timestamp))
                .map(BookLatency::Snapshot);
            let asset_id = snapshot.asset_id.clone();
            if let Some(sender) = asset_senders.get(&asset_id) {
                sender
                    .send(AssetUpdate::Snapshot {
                        snapshot,
                        latency: latency_summary,
                    })
                    .await
                    .with_context(|| format!("asset worker stopped for {asset_id}"))?;
            }
        }
        Some("price_change") => {
            let event: PriceChangeEvent = serde_json::from_value(value)?;
            let latency_summary = latency
                .as_mut()
                .and_then(|monitor| monitor.record_delta(&event.timestamp))
                .map(BookLatency::Delta);
            for change in event.price_changes {
                if let Some(sender) = asset_senders.get(&change.asset_id) {
                    let asset_id = change.asset_id.clone();
                    sender
                        .send(AssetUpdate::Delta {
                            change,
                            timestamp: event.timestamp.clone(),
                            latency: latency_summary,
                        })
                        .await
                        .with_context(|| format!("asset worker stopped for {asset_id}"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn print_book(
    book: &OrderBook,
    metadata: Option<&ResolvedAsset>,
    depth: usize,
    source: &str,
    latency: Option<BookLatency>,
) {
    println!("\n[{source}]");
    if let Some(metadata) = metadata {
        println!("event:   {}", metadata.event);
        println!("market:  {}", metadata.market);
        println!("outcome: {} ({})", metadata.outcome, metadata.kind);
    } else {
        println!("outcome: unknown (asset ID supplied directly)");
    }
    println!(
        "asset:   {}\ncondition: {}\ntimestamp: {}",
        book.asset_id, book.market, book.timestamp
    );
    match latency {
        Some(BookLatency::Snapshot(summary)) => print_snapshot_latency(summary),
        Some(BookLatency::Delta(summary)) => print_delta_latency(summary),
        None => {}
    }
    println!(
        "{:>12} {:>18} | {:>12} {:>18}",
        "bid size", "bid price", "ask price", "ask size"
    );
    println!("{}", "-".repeat(68));

    let bids: Vec<_> = book.top_bids(depth).collect();
    let asks: Vec<_> = book.top_asks(depth).collect();
    for row in 0..bids.len().max(asks.len()) {
        let bid = bids.get(row);
        let ask = asks.get(row);
        println!(
            "{:>12} {:>18} | {:>12} {:>18}",
            bid.map(|level| level.size.to_string()).unwrap_or_default(),
            bid.map(|level| level.price.to_string()).unwrap_or_default(),
            ask.map(|level| level.price.to_string()).unwrap_or_default(),
            ask.map(|level| level.size.to_string()).unwrap_or_default(),
        );
    }

    match (book.best_bid(), book.best_ask(), book.spread()) {
        (Some(bid), Some(ask), Some(spread)) => {
            println!(
                "best bid={} best ask={} spread={spread}",
                bid.price, ask.price
            );
        }
        _ => println!("book is one-sided or empty"),
    }
}

fn print_snapshot_latency(summary: LatencySummary) {
    println!(
        "snapshot age (uncorrected): latest={}ms avg={:.1}ms p95={}ms min={}ms max={}ms samples={}",
        summary.latest_ms,
        summary.average_ms,
        summary.p95_ms,
        summary.min_ms,
        summary.max_ms,
        summary.samples
    );
}

fn print_delta_latency(summary: ClockAdjustedLatencySummary) {
    let corrected = summary.corrected;
    println!(
        "delta delivery age (clock-adjusted): latest={}ms avg={:.1}ms p95={}ms min={}ms max={}ms samples={}",
        corrected.latest_ms,
        corrected.average_ms,
        corrected.p95_ms,
        corrected.min_ms,
        corrected.max_ms,
        corrected.samples
    );
    println!(
        "clock estimate: local-minus-server={}ms raw_latest_age={}ms",
        summary.local_minus_server_ms, summary.raw_latest_ms
    );
}

fn print_heartbeat_latency(summary: LatencySummary) {
    eprintln!(
        "[latency] heartbeat RTT: latest={}ms avg={:.1}ms p95={}ms min={}ms max={}ms samples={}",
        summary.latest_ms,
        summary.average_ms,
        summary.p95_ms,
        summary.min_ms,
        summary.max_ms,
        summary.samples
    );
}

impl Config {
    fn parse() -> Result<Self> {
        let mut asset_ids = Vec::new();
        let mut depth = 5_usize;
        let mut monitor_latency = false;
        let mut args = env::args().skip(1);

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--depth" => {
                    depth = args
                        .next()
                        .context("--depth requires a positive integer")?
                        .parse()
                        .context("--depth must be a positive integer")?;
                    if depth == 0 {
                        bail!("--depth must be greater than zero");
                    }
                }
                "--latency" => monitor_latency = true,
                "-h" | "--help" => {
                    println!("Usage: polymarket-orderbook [--depth N] [--latency] [ASSET_ID ...]");
                    println!("       polymarket-orderbook credentials");
                    println!(
                        "\nASSET_ID is a Polymarket CLOB outcome token ID, not a condition ID."
                    );
                    println!(
                        "With no ASSET_ID arguments, assets are discovered from POLYMARKET_EVENT_URL."
                    );
                    println!("--latency shows event age and PING/PONG RTT rolling statistics.");
                    std::process::exit(0);
                }
                value if value.starts_with('-') => bail!("unknown option: {value}"),
                value => asset_ids.push(value.to_owned()),
            }
        }

        Ok(Self {
            asset_ids,
            markets: MarketRegistry::default(),
            depth,
            monitor_latency,
            ws_url: env::var("POLYMARKET_WS_URL").unwrap_or_else(|_| DEFAULT_WS_URL.to_owned()),
        })
    }
}
