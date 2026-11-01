# Polymarket order book in Rust

This CLI connects to Polymarket's public CLOB market WebSocket, subscribes to one
or more outcome-token asset IDs, builds an aggregated L2 book from each `book`
snapshot, and keeps it current with `price_change` events.

## Run

The easiest setup is to paste a complete Polymarket event URL into `.env`:

```dotenv
POLYMARKET_EVENT_URL=https://polymarket.com/event/your-event-slug
```

Then run the Rust client with no token lookup or copy/paste step:

```powershell
cargo run --release -- --latency --depth 5
```

The client queries the public Gamma API, prints each market/outcome mapping, and
subscribes to every asset in the event. It supports legacy `clobTokenIds` and
newer V2 `positionIds`. No credentials are required for discovery.

### Runtime structure

Discovery builds a `MarketRegistry` with both indexes:

```text
by_condition: HashMap<ConditionId, Vec<ResolvedAsset>>
by_asset:     HashMap<AssetId, ResolvedAsset>
```

Each `ResolvedAsset` retains its event title, market question, condition ID,
outcome, asset type, and asset ID. One WebSocket task receives the shared market
feed and routes snapshots/deltas through bounded Tokio channels. Every asset has
its own asynchronous worker and exclusively owns its `OrderBook`; books never
share mutable state. Output is serialized with an async lock so updates from
different assets cannot interleave in the terminal.

You can still override URL discovery by providing IDs explicitly:

```powershell
cargo run --release -- --depth 5 <CLOB_TOKEN_ID> [ANOTHER_TOKEN_ID]
```

Enable latency monitoring with:

```powershell
cargo run --release -- --latency --depth 5 <CLOB_TOKEN_ID>
```

This reports three separately tracked measurements over rolling 256-sample
windows:

- **Clock-adjusted delta delivery age:** live `price_change` age after subtracting
  the rolling minimum raw age. The raw age and estimated `local-minus-server`
  clock offset remain visible alongside latest, average, p95, minimum, and
  maximum corrected values.
- **Snapshot age:** the same calculation for `book` snapshots, tracked separately
  because an initial snapshot timestamp may represent the book's last update and
  therefore includes book staleness as well as delivery time.
- **Heartbeat RTT:** elapsed time from the client sending the application-level
  `PING` until it receives `PONG`, with the same statistics.

Clock adjustment uses the lowest raw delta age in the rolling window as an
estimate of the clock offset plus minimum network delay. This removes negative
ages and makes jitter useful to monitor, but it is an estimate rather than an
NTP-quality absolute one-way measurement. Heartbeat RTT uses a monotonic clock
and is not affected by wall-clock adjustments.

Use a **CLOB token/asset ID**, not the market's condition ID or slug. Each market
normally has one token ID per outcome (for example, Yes and No). You can get these
from the market metadata's `clobTokenIds` field.

## Environment configuration

Copy the example file before running:

```powershell
Copy-Item .env.example .env
```

The CLI loads `.env` automatically. `POLYMARKET_EVENT_URL` selects the event and
`POLYMARKET_WS_URL` optionally overrides the market-data socket. The current
market WebSocket and Gamma discovery API are public, so `CLOB_API_KEY`,
`CLOB_SECRET`, `CLOB_PASS_PHRASE`, and `POLYMARKET_PRIVATE_KEY` are not sent by
the order-book client. Real `.env` files are excluded by `.gitignore`.

## Generate CLOB API credentials

The authentication utility implements Polymarket's L1 create-or-derive flow.
First, put only your signing key into `.env`:

```dotenv
POLYMARKET_PRIVATE_KEY=0xYOUR_PRIVATE_KEY
CLOB_API_URL=https://clob.polymarket.com
```

Then run:

```powershell
cargo run --release -- credentials
```

It creates nonce-0 credentials for a new wallet or derives the existing nonce-0
credentials, and prints exactly these dotenv-compatible values to stdout:

```text
CLOB_API_KEY=...
CLOB_SECRET=...
CLOB_PASS_PHRASE=...
```

The private key is used locally to sign Polymarket's EIP-712 authentication
message and is never printed. The three generated values are also secrets: do
not paste terminal output into chat, logs, screenshots, or source control.

The client:

- sends the documented subscription payload immediately after connecting;
- accepts either a single event or an array of initial snapshots;
- stores prices as exact decimals rather than floating point values;
- sends the required text `PING` every 10 seconds;
- reconnects with exponential backoff and receives fresh snapshots; and
- exits cleanly on Ctrl+C.

For local integration testing, `POLYMARKET_WS_URL` can override the endpoint.

## Important consistency rule

Deltas are applied only after a full snapshot for that asset has arrived on the
current connection. After any disconnect, the in-memory books are discarded and
rebuilt from the server's new snapshots, so stale levels cannot leak across
connections.

Protocol reference: <https://docs.polymarket.com/api-reference/wss/market>
