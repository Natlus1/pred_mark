# Architecture

Thirteen crates, ~24k lines. This describes how they fit together and, where it is not
obvious, why the seam is where it is.

## The one rule that explains most of the layout

**Anything that makes a judgement must be testable without a socket.**

Every decision the bot makes — what a market is worth, where inside the reward band to
rest, whether an order may be sent, what to do about a fill — lives in a crate with no
I/O and no `async`. The crates that *can* talk to a venue contain no logic worth testing.
That is why `pm-engine`, which decides everything, depends on no runtime at all — no
`tokio`, no `reqwest`, no `async-trait`, just sibling crates and `rust_decimal` — and why
`pm-venue-live` is 77 lines.

| | crates | may do I/O? |
|---|---|---|
| **Pure** | `pm-core`, `pm-rewards`, `pm-risk`, `pm-signal`, `pm-strategy`, `pm-oms`, `pm-engine` | no — no `async`, no clock reads, no sockets |
| **Edge** | `pm-md`, `pm-scan`, `pm-venue-live`, `pm-venue-paper` | yes — wire formats, HTTP, the venue SDK |
| **Wiring** | `pm-bot` | yes — the binary; owns the loop and nothing else |

## Crate dependency graph

```mermaid
graph TD
  core["pm-core<br/><i>ids · exact money · payoff<br/>clock · determinacy</i>"]

  rewards["pm-rewards<br/><i>the Q_min scoring model</i>"]
  risk["pm-risk<br/><i>the band machine</i>"]
  signal["pm-signal<br/><i>fair value · coherence</i>"]
  strategy["pm-strategy<br/><i>band solver · quote · differ</i>"]
  oms["pm-oms<br/><i>FSM · ledger · gate · self-cross</i>"]
  venue["pm-venue<br/><i>the ExecutionVenue trait</i>"]

  md["pm-md<br/><i>books · discovery · feed</i>"]
  scan["pm-scan<br/><i>crawler · scoring · recorder</i>"]
  paper["pm-venue-paper<br/><i>the simulator</i>"]
  live["pm-venue-live<br/><i>the SDK boundary</i>"]

  engine["pm-engine<br/><b>decide</b> · <b>Session</b>"]
  bot["pm-bot<br/><i>the binary</i>"]

  rewards --> core
  risk --> core
  signal --> core
  oms --> core
  venue --> core
  md --> core
  live --> core

  strategy --> core
  strategy --> rewards

  scan --> core
  scan --> rewards
  scan --> signal

  paper --> core
  paper --> md
  paper --> venue

  engine --> core
  engine --> rewards
  engine --> risk
  engine --> signal
  engine --> strategy
  engine --> oms
  engine --> venue

  bot --> engine
  bot --> scan
  bot --> md
  bot --> paper
  bot --> live
  bot --> strategy
  bot --> risk
  bot --> oms
  bot --> rewards
  bot --> venue
  bot --> core

  classDef pure fill:#eef7ee,stroke:#5a8f5a,color:#1d3b1d
  classDef edge fill:#fdf3e7,stroke:#b5833c,color:#4a3310
  classDef wiring fill:#eaf0fb,stroke:#4a6fa5,color:#17263d
  class core,rewards,risk,signal,strategy,oms,venue,engine pure
  class md,scan,paper,live edge
  class bot wiring
```

Arrows point from a crate to what it depends on, so the foundation sits at the bottom.
Nothing depends on `pm-bot` — the binary is a leaf, which is exactly what lets every
decision be unit-tested without starting it.

## What each crate is for

| crate | contents | why it is separate |
|---|---|---|
| **`pm-core`** | `ids`, `money`, `payoff`, `space`, `synthetic`, `clock`, `date`, `text`, `determinacy` | The vocabulary. Exact decimals, newtyped ids, and the YES/NO↔synthetic conversion everything else speaks in. |
| **`pm-rewards`** | `RewardParams`, `level_weight`, `market_score`, `scoring_mid` | The venue's reward rule, in **one** place. The scanner and the quote engine must not keep separate copies — when they drift, the scanner promises income the engine cannot collect. |
| **`pm-risk`** | `BandMachine`: Green, Amber, Orange, Red, Black | Escalation is immediate and **may skip levels** — Green straight to Red is allowed; de-escalation requires a continuous dwell. Black latches and only an operator clears it. Kept apart from the quote engine so its transitions are testable without a book. |
| **`pm-signal`** | `fair_value`, `flow`, `queue`, `coherence` | What a market is *worth* (group consensus, else the size-weighted **microprice**, both quality-gated); multi-horizon order flow; where our order sits in the queue at its price; and threshold-ladder inconsistencies. |
| **`pm-strategy`** | `band` (where to rest), `quote` (what to rest), `differ` (how to get there) | The three questions are genuinely separate. `differ` exists because Polymarket has no amend: a reprice destroys queue position, so the minimal plan matters. |
| **`pm-oms`** | `fsm`, `ledger`, `gate`, `selfcross` | Order lifecycle, collateral reservations, the pre-trade gate, and the book that stops us trading with ourselves. All pure state machines. |
| **`pm-venue`** | `ExecutionVenue` trait + wire types | One trait, two implementations. The engine never knows which it is driving. |
| **`pm-md`** | `book`, `feed`, `discovery`, `synthetic_book` | Wire formats and the L2 book. `SyntheticBook` reflects YES and NO onto one price axis, which is what the strategy actually trades against. |
| **`pm-scan`** | `crawl`, `score`, `record` | Market *selection*: ranks by reward density, and records every sweep to JSONL so arrival rates are measurable later. |
| **`pm-engine`** | `state::decide`, `session::Session` | The decision core and the order driver. **Nothing here awaits anything** — see the lifecycle section for why that is load-bearing rather than stylistic. |
| **`pm-venue-paper`** | the simulator | Matching engine fed from the same live book stream. Raises `SimAlarm` on self-cross or ledger disagreement — which fails the soak, by design. |
| **`pm-venue-live`** | `auth` | The **only** crate that may depend on `polymarket_client_sdk_v2`. An anti-corruption layer, deliberately logic-free. |
| **`pm-bot`** | `config`, `scan`, `run` | The binary. Owns the WebSocket, the timer, and nothing else. |

## The trading loop

One task, one `select!`. Market data is applied the instant it arrives; only a **dirty
set** is carried forward, and a 250ms timer drains it.

```mermaid
flowchart TD
  WS[("WebSocket<br/>market channel")] -->|frames| ingest

  subgraph tick_loop["pm-bot/src/run.rs — one task, one select!"]
    ingest["<b>ingest</b><br/>apply deltas · feed the paper venue<br/>mark markets dirty"]
    fast{"tick-size change<br/>or resolution?"}
    timer(["250ms timer"])
    tick["<b>tick</b><br/>drain fills · check alarms<br/>step the band"]
  end

  ingest --> fast
  fast -->|yes| cancelnow["cancel that market<br/><i>now</i> — never waits"]
  fast -->|no| dirtyset[("dirty set<br/><i>coalesces</i>")]
  timer --> tick
  dirtyset --> tick

  tick --> decide

  subgraph engine["pm-engine"]
    decide["<b>decide</b><br/><i>pure</i>"]
    session["<b>Session</b><br/><i>gate · reserve · FSM</i>"]
  end

  decide -->|Decision::Idle| census["idle census<br/><i>why we are quiet</i>"]
  decide -->|Decision::Act| session
  session -->|Dispatch| venuebox[("PaperVenue")]
  venuebox -->|fills, alarms| tick

  classDef pure fill:#eef7ee,stroke:#5a8f5a,color:#1d3b1d
  classDef edge fill:#fdf3e7,stroke:#b5833c,color:#4a3310
  class decide,session pure
  class venuebox,WS edge
```

**Why nothing queues market data.** Deltas are absolute level replacements, so a dropped
one does not degrade the book — it silently corrupts it. A channel between reader and
decider could fill, and both options for a full channel (block the reader, drop a
message) are wrong. Applying inline removes the choice.

**Why 250ms.** The venue samples reward scores roughly once a *minute* and the differ
enforces `min_rest: 2s`. A faster pipeline spends effort on the one axis that does not
pay. The fast path exists only for events that make resting quotes *already known to be
wrong*, and it only ever cancels.

## One decision, end to end

`decide(&MarketState, &PortfolioState, &EngineParams, now) -> Decision` is a pure
function. **Every gate errs toward doing nothing**, and every refusal is *named* rather
than collapsing to an empty plan — on a strategy whose normal state is quiet, that
census is the only thing distinguishing a working engine from a broken one.

```mermaid
flowchart TD
  book["combined book<br/><i>pm-md</i>"] --> fv
  fv["fair value<br/><i>group mark, else microprice</i>"] --> gate0
  gate0{"live reward<br/>programme?"} -->|no| idle6["NoRewardProgramme<br/><i>no pool, no income</i>"]
  gate0 -->|yes| gate1
  gate1{"mark<br/>trustworthy?"} -->|no| idle1["Idle::NoFairValue"]
  gate1 -->|yes| gate2
  gate2{"our mark agrees with<br/>the venue's scoring mid?"} -->|no| idle3["MidpointDiverged"]
  gate2 -->|yes| floor
  floor{"free capital<br/>≥ 40% of book?"} -->|no| reduce["risk-reducing legs only<br/><i>never trapped in a position</i>"]
  floor -->|yes| band
  reduce --> band
  band["band machine<br/><i>pm-risk</i>"] --> solver
  solver{"a tick inside the band<br/>with E(h) &gt; 0?"} -->|no| idle4["OutsideRewardBand"]
  solver -->|yes| size
  size{"size ≥ programme<br/>minimum?"} -->|no| idle5["BelowRewardMinSize<br/><i>all or nothing</i>"]
  size -->|yes| quote
  quote["quote_market<br/><i>both legs, or neither</i>"] --> differ
  differ["diff vs resting<br/><i>minimal plan</i>"] --> cross
  cross{"end state<br/>self-crosses?"} -->|yes| idle2["WouldSelfCross<br/><i>discard the whole plan</i>"]
  cross -->|no| plan["QuotePlan"]

  classDef refuse fill:#fcecec,stroke:#b05151,color:#4a1818
  classDef ok fill:#eef7ee,stroke:#5a8f5a,color:#1d3b1d
  class idle1,idle2,idle3,idle4,idle5,idle6 refuse
  class plan ok
```

The **objective** the solver maximises, over `u = (v−h)/v`:

```
E(h) = daily_rate · share(h) − λ₁(h) · adverse_cost − capital_opportunity_cost
     = A·u²                  − B·u³                 − C
```

`λ₁` is the **one-sided** fill rate, and that is the whole point: both legs filling
leaves a matched complete set worth exactly $1 at resolution, bought for `1 − 2h`. That
is profit. Only the *imbalance* costs anything, so only the imbalance belongs in the
objective. `C` is what the committed capital would earn elsewhere.

**Order flow and queue position have no control path of their own.** They raise `λ₁`,
and the solver turns a higher fill rate into a wider quote and eventually into no quote
at all. Widen-then-withdraw is a property of the objective, not a policy beside it.

Two shape constraints make that work, and both are load-bearing:

- **The fill curve must be *sharper* than the reward curve.** With income `∝ u²` (the
  venue's rule) and cost `∝ u^k`, any `k ≤ 2` makes `E` convex in `u` and the optimum is
  always an endpoint — a bang-bang rule that can never widen. `k = 3` puts the optimum
  interior at `u* = 2A/(3B)`, moving outward as pressure rises.
- **The objective needs a floor.** `k > 2` means income beats cost arbitrarily close to
  the band edge, so without `C` every market is worth quoting at the outermost tick and
  nothing is ever refused.

## The order lifecycle

`Session` owns the order records, the hash index, the reservation ledger and the
self-cross book. It is **synchronous on purpose** — every method returns `Dispatch`es
for the caller to perform, and nothing awaits.

```mermaid
sequenceDiagram
  participant Loop as run.rs
  participant S as Session
  participant L as ledger + gate
  participant V as venue

  Loop->>S: admit(quote)
  activate S
  Note over S,L: one &mut, no .await between
  S->>L: gate::check
  L-->>S: Approved{resource, amount}
  S->>L: ledger.acquire(same resource)
  S->>S: selfcross.insert
  deactivate S
  S-->>Loop: Dispatch::Sign

  Loop->>S: on_signed(hash)
  activate S
  S->>S: BindHash — index updated
  deactivate S
  S-->>Loop: Dispatch::Submit
  Note right of S: hash is bound BEFORE<br/>the order is on the wire

  Loop->>V: place
  V-->>Loop: PlaceAck
  Loop->>S: on_place_ack

  V-->>Loop: fill (may arrive first!)
  Loop->>S: on_fill — correlated by hash
```

Two invariants this shape exists to guarantee:

- **The gate's approval is only meaningful under the same borrow as the reservation.**
  `gate::check` returns the exact resource and amount `acquire` will be asked for. An
  `.await` between them would let another task spend the collateral in the gap, turning
  a correctness fault into an unreproducible race. Keeping both inside one `&mut self`
  makes `acquire` succeed by construction — so when it fails, the session *latches*.
- **`BindHash` lands before `Submit` leaves.** The venue's user channel can beat its own
  REST response. Executing all effects to completion before returning any dispatch is
  what guarantees the index is populated when the order hits the wire.

Effects are matched **exhaustively** — an effect needing no action carries the reason
rather than being omitted. An unhandled effect is state going missing quietly, which is
the one failure that cannot be detected after the fact.

## Market selection — the other command

`pm scan` is a separate path that shares `pm-rewards` with the engine:

```mermaid
flowchart LR
  gamma[("Gamma + CLOB<br/>HTTP")] --> crawl["crawl<br/><i>pm-scan</i>"]
  crawl --> score["score<br/><i>reward density</i>"]
  crawl --> coh["coherence<br/><i>pm-signal</i>"]
  score --> table["ranked table"]
  coh --> arb["arbitrage report"]
  score --> rec["record<br/><i>JSONL per UTC day</i>"]
  arb --> rec
  rec --> disk[("data/scan/")]
  score -.->|same model| rw["pm-rewards"]

  classDef edge fill:#fdf3e7,stroke:#b5833c,color:#4a3310
  class gamma,disk edge
```

The recorder keeps **near-misses**, not just hits. A log of nothing is indistinguishable
from a detector that stopped working, and a snapshot cannot tell "no opportunity" from
"a rare one that closes fast".

## Deliberate asymmetries

Things that look inconsistent and are not:

- **`pm-core::payoff` has no runtime caller and stays.** It holds the proof that a
  matched set is risk-neutral — the justification for holding sets to resolution instead
  of merging on-chain. The proof is the product; its module doc says so.
- **`pm-risk` is one module.** The cost of a crate is compile time, not lines. Folding it
  into `pm-engine` would be churn for no reduction.
- **The scanner and the engine both score rewards, through one crate.** Two copies of
  `Q_min` is how a scanner promises income an engine cannot collect — which it did,
  2× optimistically, when it was the only implementation.
- **`pm-venue-paper` simulates self-crossing rather than preventing it.** If the gate has
  a hole, the soak must find it, not paper over it.
