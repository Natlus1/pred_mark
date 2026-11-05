# Polymarket neg-risk market maker

A market-making system for Polymarket's CLOB, built around cross-market neg-risk
relative value. It quotes across every outcome in a mutually exclusive event so that
resting orders are risk-neutral in aggregate, then manages the directional exposure
that fills create.

**Dry run is the default. The process cannot send a real order unless explicitly
armed — see [Live trading](#live-trading).**

## The idea

In a mutually-exclusive-and-exhaustive event, buying one unit of every outcome pays
exactly $1 at resolution. So the edge is:

> Post bids across a complete set such that the sum of bid prices is below $1 minus
> costs. If every leg fills, the entire state space has been bought below par — which
> is risk-free. If only some fill, quote the remaining legs to close the set.

Realisation is via CTF `mergePositions` (YES + NO → $1, instantly) or by holding to
resolution and redeeming.

## Quick start

```powershell
cargo run -- discover --event michigan-senate-election-winner
```

This resolves the event's contract graph from the public Gamma API — no credentials
needed — and prints every market, its tokens, tick size, fee schedule, reward
configuration and lifecycle flags, plus the sum of YES marks, which in an exhaustive
group should be 1.

## Commands

| Command | Status | Description |
|---|---|---|
| `discover` | working | Resolve an event and print its contract graph |
| `scan` | working | Rank markets by reward density; records every sweep to `data/scan/` |
| `run` | working | Run the market maker against the paper venue |
| `credentials` | working | Create or derive CLOB API credentials |

## Workspace layout

For how these fit together — dependency graph, the trading loop, the order lifecycle —
see [docs/architecture.md](docs/architecture.md). For what they *compute* — the
objective, the reward rule, fair value, the fill-curve fit, every formula and which
constants are still guesses — see [docs/model.md](docs/model.md).


| Crate | Contents |
|---|---|
| `pm-core` | Ids, exact money, payoff algebra, clock, determinacy. No I/O, no async |
| `pm-md` | L2 books, Gamma discovery, the combined YES-space view |
| `pm-rewards` | The liquidity-reward scoring model, in one place. Pure |
| `pm-signal` | Fair value, mark quality, threshold-ladder coherence |
| `pm-risk` | The risk-band machine: quote, reduce-only, unwind, halt. Pure |
| `pm-strategy` | The band solver, the quote engine, the quote differ. Pure |
| `pm-oms` | Order lifecycle FSM, reservation ledger, pre-trade gate, self-cross book |
| `pm-engine` | `decide`: one market's state in, a quote plan out. Plus the order driver |
| `pm-scan` | The market scanner and the sweep recorder |
| `pm-venue` / `pm-venue-paper` | The venue trait, and the simulator the soak runs against |
| `pm-venue-live` | The **only** crate depending on `polymarket_client_sdk_v2` |
| `pm-bot` | Binary: configuration, wiring, the trading loop, the live-trading gate |

## Key design decisions

**Money is exact.** No `f64` reaches a price, a size, or a risk comparison. Rounding
direction is always named at the call site — there is no "nearest" — because every
rounding decision here has a safe direction and naming it keeps that auditable.

**The YES price axis.** Polymarket's engine has no self-trade prevention, and it
crosses `BUY YES @ p` against `BUY NO @ q` when `p + q >= 1` by minting a complete set.
Since the risk-neutral opening posture is precisely bids on both YES and NO, the bot
can trade with itself and pay for it. Every order is therefore normalised onto a single
YES price axis, where "would these two cross?" is one comparison that covers the
direct, mint and merge cases at once. See `pm-core::synthetic`.

**The YES and NO books are the same book.** Verified against the live venue: fetch both
books for a market, reflect the NO side onto the YES axis, and the level maps are
byte-identical (56 levels, zero differences). Polymarket runs one unified book per
condition and shows it in two token views. The combined book therefore **coalesces**
mirrored levels rather than summing them — summing would report double the real depth
and the liquidation walk would promise an exit the book cannot provide.

What the mirror *is* good for is choosing which token to express an order in. To shed
YES exposure without owning YES, you buy NO: same book, same price, but a buy that locks
collateral rather than a sell that needs inventory. That is the escape hatch from the
no-shorting rule, and it is why levels carry a `RouteSet` rather than a price alone.

**Book integrity is checked on every delta.** Each `price_change` carries the venue's
resulting `best_bid`/`best_ask` (undocumented, found by capturing live frames). After
applying a delta we compare our computed touch against theirs; a mismatch means we have
drifted and must resubscribe. The `hash` field is *not* usable for this — live capture
confirms it is a hash of the order that caused the change, not a book checksum.

**Exhaustiveness is read, never inferred.** The `negRisk` flag decides whether
`NO_i == sum_{j != i} YES_j`, which decides whether neg-risk conversion is
payoff-neutral or payoff-destroying. Inferring it from prices would be a correctness
bug waiting for an unusual book.

**Canonical ordering everywhere.** Markets sort by condition id, and nothing in a
decision path iterates a `HashMap`, so identical state always produces a byte-identical
decision.

**Makers pay no fees.** The live politics schedule is
`{rate: 0.04, exponent: 1, takerOnly: true, rebateRate: 0.25}`, read per market from
the venue rather than hardcoded. Resting liquidity is free; only the opportunistic lift
pays. The rebate is never netted off a cost estimate — counting money we have not
received, in the denominator of an "is this trade economic" test, is how a planner
talks itself into an unprofitable unwind.

## Live trading

`--live` is refused unless **all three** of these hold:

1. the `--live` flag is passed,
2. `PM_LIVE_CONFIRM=i-understand-this-trades-real-money` is set in the environment, and
3. `--capital` is given explicitly.

Three independent signals, so no single mistake — a typo, a stale shell variable, a
copied command line — can arm real trading. Without `--live` the process cannot send an
order whatever else is configured.

```powershell
$env:PM_LIVE_CONFIRM = "i-understand-this-trades-real-money"
cargo run --release -- run --event <slug> --capital 1000 --live
```

**There is a fourth gate, and it is not a flag.** `run` refuses `--live` outright today:
the reward programme's constants � the one-sided divisor `c`, the in-money bounds, the
midpoint size cutoff � are still `verified_against_venue: false`. Until a live probe
confirms them, every income figure the bot produces is a model output rather than a
measurement, and sizing real money against one would be trusting arithmetic nobody has
checked against the venue. See Phase 2b in `docs/plan.md`.

## The paper run

```powershell
cargo run --release -- run --event <slug> --capital 1000 --max-quote-size 200
```

Streams both books per market, decides every 250ms, and quotes inside the reward band.
It reports a heartbeat rather than running silently, because a market maker whose normal
state is *quiet* is otherwise indistinguishable from one that has wedged:

```
heartbeat ticks=160 open_orders=8 legs_per_market=[0, 2, 2, 2, 2, 0] free=302
          idle={"CapitalFloor { free: $302, floor: $400 }": 52,
                "Refused(PriceUnrepresentable)": 1}
```

Four markets quoted on both legs, one refused because its price is unrepresentable near
the boundary, two held back by the free-capital floor. The idle census is the point: it
says *why* nothing is happening.

## Environment

Copy the example file before running:

```powershell
Copy-Item .env.example .env
```

`POLYMARKET_EVENT_URL` selects a default event. `POLYMARKET_WS_URL` overrides the
market-data socket. The Gamma API and the market WebSocket are public, so `discover`
and `watch` need no credentials. `CLOB_API_KEY`, `CLOB_SECRET`, `CLOB_PASS_PHRASE` and
`POLYMARKET_PRIVATE_KEY` are needed only for authenticated trading.

### Generating CLOB credentials

Put only your signing key in `.env`, then:

```powershell
cargo run -- credentials
```

This implements Polymarket's L1 create-or-derive flow. The private key signs an EIP-712
message locally and is never printed. The three values written to stdout are themselves
secrets — do not paste them into chat, logs, screenshots, or source control.

## Testing

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
```

The highest-value tests are the algebraic ones: the YES-axis mint/merge cross cases in
`pm-core::synthetic`, and (as they land) the payoff-neutrality of merge/split/convert
and the ledger property that sellable inventory can never go negative.

Protocol reference: <https://docs.polymarket.com/api-reference/wss/market>
