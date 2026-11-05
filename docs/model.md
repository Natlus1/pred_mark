# The market-making model

Everything the bot believes, stated as formulas, with the file each one lives in.
`architecture.md` says how the crates are wired; this says what they compute.

---

## 0. The inversion everything else follows from

A normal market maker earns the spread. It quotes two-sided, gets filled on both
sides over time, and pockets the difference. Fills are the income; no fills is no
business.

This strategy is not that. Polymarket's liquidity-reward programme pays for **resting
size inside a band**, and the payment does not depend on being filled. So:

> **Income is a function of where you rest. A fill is the cost.**

And not every fill. A quote on YES at `f − h` and on NO at `1 − f − h` that fills on
*both* legs leaves a matched complete set: one share of every outcome, which pays
exactly $1 at resolution, bought for `1 − 2h`. That is a profit of `2h`, not a loss.

> **Only a one-sided fill costs anything.**

Those two sentences determine the entire objective, the choice of signals, why skew is
expressed as size rather than price, and why the engine widens instead of chasing.
Every formula below is downstream of them.

---

## 1. Notation

| symbol | meaning | where it comes from |
|---|---|---|
| `f` | our fair value, YES space | `pm-signal::fair_value` |
| `M` | the venue's **scoring midpoint** — not `f` | `pm-rewards::scoring_mid` |
| `v` | reward band half-width, price units | venue, per market |
| `h` | our half-spread, measured from `f` | the solver's output |
| `u` | `(v − h) / v` — 1 at the mid, 0 at the band edge | derived |
| `x` | shares resting per leg | `max_quote_size` |
| `R` | pool, USDC/day | venue, per market |
| `c` | one-sided divisor, **unverified**, believed 3 | `DEFAULT_ONE_SIDED_DIVISOR` |
| `q_min` | programme's minimum scoring size | venue, per market |
| `D` | competition: weighted resting size inside the band, ours excluded | book |
| `λ₁(h)` | **one-sided** fill rate, fills/day | measured by the soak |
| `k` | fall-off exponent of `λ₁` | measured, floored at 2.1 |
| `m` | cost of one one-sided fill, USDC | `adverse_cost` |
| `π` | adverse-pressure multiplier, `≥ 1` | flow + queue |
| `C` | opportunity cost of the committed capital, USDC/day | `x · 0.001` |
| `δ` | inventory imbalance, shares | position |
| `φ` | signed order-flow imbalance, `[−1, 1]` | `pm-signal::flow` |
| `τ` | tick size | venue, per market |

---

## 2. What the venue pays — `pm-rewards`

### 2.1 The distance weight

```
w(s) = ((v − |s|) / v)²     for |s| < v
     = 0                    otherwise
```

Quadratic, so halving the distance **quadruples** the score: on a 6.5¢ band,
`w(6.5¢) = 0` but `w(3.25¢) = 0.25` and `w(1¢) = 0.716`. An order resting exactly at
the band edge is *eligible and earns nothing* — "inside the band" and "earning" are
different questions, and conflating them is how a quote parked at the edge looks like
income.

### 2.2 Per-side score

```
Q_one = Σ_{bids}  w(p_i − M) · size_i      over levels with size_i ≥ q_min
Q_two = Σ_{asks}  w(p_i − M) · size_i
```

`q_min` is a **cliff, not a taper**. 49 shares against a 50-share minimum scores zero,
however well placed. This is why a shrunken quote can be strictly worse than no quote:
the exposure of a real one, none of the income.

### 2.3 The market score — the rule everything hinges on

```
Q_min = max( min(Q_one, Q_two), max(Q_one, Q_two) / c )
```

**The legs are not added.** A balanced quote of `x` on each side scores `x`, not `2x`.
Three consequences shape the strategy rather than merely the arithmetic:

1. Growing the *heavier* side buys nothing while the lighter one is the `min`. So a
   lean must **shrink the heavy leg**, never grow the light one (§7).
2. `max/c` overtakes `min` once the heavy side exceeds `c ×` the light one. Past that
   ratio the quote is scored as though the light leg were absent — so **`c` is the
   hard ceiling on size skew**, 3:1 at the believed value.
3. A fully one-sided quote scores `Q/c` rather than zero. Penalised, not excluded.

### 2.4 Our share

```
share = Q_ours / (Q_ours + D)
```

`D` must exclude our own orders. The public book contains them, so they are subtracted
before this is evaluated — and subtracted in **weighted** units and in **YES space**,
because a NO bid at 0.44 is a YES *ask* at 0.56, on the other side of the midpoint.
Both of those were unit bugs caught by tests.

### 2.5 The scoring midpoint

```
M = (best_bid + best_ask) / 2    over levels with size ≥ mid_size_cutoff
```

`None` on a one-sided or crossed book — a midpoint invented from one side is not a
midpoint. The cutoff exists because one share parked a cent inside the touch would
otherwise drag the whole band with it for free.

**`M ≠ f`.** The venue centres its band on the plain midpoint; we quote around a
microprice. They answer different questions and a one-tick disagreement is the
difference between scoring and not scoring. §8 is the gate that keeps them close.

---

## 3. Fair value — `pm-signal::fair_value`

### 3.1 The microprice

```
f = (b · A_sz + a · B_sz) / (B_sz + A_sz)
```

where `b, a` are the touch prices and `B_sz, A_sz` the sizes resting there. Note the
**cross**-weighting: the price leans toward the side with *less* size behind it. A book
quoted 0.49/0.51 with 500 bid and 5 offered is not worth 0.50 — that offer is one small
order from vanishing, and the midpoint throws away the only information the touch
carries. Falls back to the plain midpoint when both sides are empty.

### 3.2 Quality gates

`f` is refused rather than defaulted. The classifier is in **ticks**, not cents:

```
spread/τ ≤ 4   → Tight          usable
spread/τ ≤ 20  → Wide           usable, carries real error
otherwise      → Untrustworthy  refused
```

Size-weighting does not rescue an unreadable book: it relocates a point inside the same
interval of ignorance. A market quoted 0.023/0.705 has a "mid" of 0.364 that estimates
nothing.

### 3.3 Group consensus

Within an exhaustive neg-risk group, marks are normalised to sum to 1 and `raw_sum` is
carried alongside with an uncertainty of half the total bid-ask width.

**Normalisation carries no relative-value information**, and this is worth stating
because it is an easy mistake to build a strategy on. With marks `mᵢ` summing to `S`:

```
deviation = mᵢ − mᵢ/S = mᵢ(S − 1)/S
```

Every deviation has the **same sign**. That is the overround spread across outcomes in
proportion to price — not a signal about which outcome is rich.

What *is* tradeable is the sum of **executable** prices: `Σ asks < 1` buys the whole
state space below par. The midpoint sum is a diagnostic only; a mid-based edge is not
executable, and treating it as one is how a backtest finds arbitrage that is not there.
A live example from this repo: midpoint sum 0.829 (a 17¢ "discount") on a book where
buying the set actually costs 1.331.

---

## 4. The objective — `pm-strategy::band`

### 4.1 The function being maximised

```
E(h) = R · share(Q(h), D)  −  λ₁(h) · π · m  −  C
```

with, for a balanced two-sided quote,

```
Q(h)  = w(h) · x
λ₁(h) = λ₀ · u^k,        u = (v − h)/v
```

Income from resting. Cost from one-sided fills only. Minus what the capital would earn
elsewhere. There is **no spread-capture term** — by decision, per §0.

### 4.2 Why `k` must exceed 2

Substitute `u` and assume `x·u² ≪ D` (competition dominates, which it does — our share
is well under a percent in every live market measured):

```
E(u) ≈ A·u² − B·u^k − C
```

The income exponent is **2 because the venue decreed it**. For `k ≤ 2` this is convex
or linear in `u`, so the optimum is always an *endpoint* — the tightest eligible tick or
nothing. That is a bang-bang rule that **can never widen**, and widening is the engine's
entire response to rising danger.

At `k = 3`:

```
dE/du = 2A·u − 3B·u²  =  0   →   u* = 2A / (3B)
```

An interior optimum that moves **outward monotonically as `B` rises**. Adverse pressure
widens the quote. That posture exists only at `k > 2`, which is why `MIN_FILL_EXPONENT
= 2.1` is a floor on the fitted value rather than a nicety.

> An earlier version of this module used `k = 1` and asserted the opposite in its own
> documentation. The claim was simply wrong; the three lines above are why.

The closed form is intuition only — the solver **enumerates** every tick and evaluates
the exact `share` ratio, which is not quite `A·u²`.

### 4.3 Why it needs the floor `C`

`k > 2` has a price. As `u → 0` the income term `u²` dominates the cost term `u^k`, so
the outermost tick is *always* profitable and the engine would never refuse anything —
a quote earning a hundredth of a cent a day would be posted.

`C = x · 0.001` (10 bp/day on committed capital) is what makes refusal reachable.
Rising `π` widens the quote until even the best tick cannot beat `C`, at which point the
market is declined. **Widen-then-withdraw is a property of the objective, not a policy
bolted beside it** — which is why there is no `widen_multiplier` anywhere in the code.

### 4.4 The candidate window

```
h ∈ { n·τ : n ∈ ℕ,  n ≥ max(1, ⌈min_edge / 2τ⌉),  n·τ ≤ v − τ }
```

Five constraints on one number:

| constraint | bound |
|---|---|
| complete-set invariant `1 − 2h ≤ 1 − min_edge` | `h ≥ min_edge/2` |
| representable on the grid | `h ≥ τ` |
| reward eligibility, **after snapping** | `h ≤ v − τ` |
| the score `w(h)` | pulls `h` toward 0 |
| adverse selection | pushes `h` up |

The first three are hard; the last two are the optimisation between them. The window
holds at most ten ticks on published bands, so the optimum is found by **enumeration**
rather than by solving anything — exact, deterministic, hand-checkable.

**The ceiling is `v − τ`, not `v`,** and this cost a live bug. Both legs snap *down*
onto the grid — correct, since a snap must never make a quote more aggressive than
asked for — which moves each leg *away* from `f` by up to one more tick. At
`f = 0.4293, h = 0.06`, the YES leg lands 0.0693 out, past a 0.065 band, scoring
nothing. The quote looks two-sided and is not.

The same reasoning gives the quotability gate: `h ≥ τ` plus `h ≤ v − τ` needs

```
band_holds_a_quote  ⟺  v ≥ 2τ
```

This was found by reading the soak's own recordings, which logged rungs at `h/v = 1.03`.
The measurement loop found a bug in the thing it was built to measure.

### 4.5 Cold start

With no measured curve, `best_half_spread` **short-circuits** to the outermost
candidate. This is a branch, not a parameter choice — a pessimistic parameter can be
tuned back into optimism by accident, a branch cannot. Least income the band can pay,
least adverse selection on offer: the right trade while the cost of being wrong is
unknown.

Ties go to the **wider** quote. A tie means the model cannot tell two points apart, and
when the model is indifferent the tie-break should be the side taking less adverse
selection, not the side that looks busier.

---

## 5. Adverse pressure — `pm-engine::state`

Everything the microstructure knows reaches the quote through **one scalar**:

```
π = 1 + w_flow · clamp(|φ|, 0, 1) + min(V / A, π_max)
```

| term | meaning | default |
|---|---|---|
| `w_flow · \|φ\|` | order-flow one-sidedness | `w_flow = 1.0` |
| `V / A` | recent volume over size queued ahead of us | capped at `π_max = 2` |

Two design points:

**The magnitude, not the sign.** A normal maker cares which way flow points. Here
one-sidedness costs us *whichever direction it points*, so `|φ|` enters the fill rate
and the sign goes somewhere else entirely (§7).

**No separate control paths.** Flow and queue position do not get their own branches —
they raise `π`, and §4's objective does the rest: raising `π` makes `E(h)` fall fastest
at tight `h` where the fill rate is highest, so the chosen `h` moves outward. Raise it
far enough and no tick clears zero, which is `NothingPays`.

The queue term is capped because the estimate rests on cancel attribution, which is
ambiguous by construction (§9). An unbounded term would let an inference we cannot
verify shut the strategy down on its own.

---

## 6. Order flow — `pm-signal::flow`

Two signed quantities, each at three horizons (half-lives 10s / 60s / 300s):

```
trade_flow:  signed by the aggressor's side — a buyer lifting an offer is positive
book_flow:   signed by which side grew — a growing bid and a shrinking ask both read
             as buying pressure
```

Each decays exponentially and is normalised by an unsigned total over the same horizon:

```
φ_trade(T) = trade_flow(T) / volume(T)   ∈ [−1, 1]
φ_book(T)  = book_flow(T)  / churn(T)    ∈ [−1, 1]
```

Decay is exact in `Decimal`: repeated halving for the whole number of half-lives, `powd`
for the fractional remainder, truncated past 32 half-lives where the weight is under one
part in four billion.

```
pressure = max over horizons of |φ_trade|     → feeds π (§5)
burst    = φ_trade(fast) − φ_trade(slow)      → a market that *just turned*
```

One number cannot distinguish a market drifting for five minutes from one that just
turned; the difference between the fast and slow horizons *is* that turn.

`None`, not zero, when nothing has traded in a horizon. "No data" and "balanced" are
different statements, and in a thin incentivised market the former is the common case.
Book flow is weaker evidence than trade flow and is treated as such: quotes are free to
cancel, trades are not.

---

## 7. Price and size construction — `pm-strategy::quote`

### 7.1 The complete-set invariant falls out arithmetically

Both legs come from **one pair of YES-space prices**:

```
yes_bid = f − h − σ
yes_ask = f + h − σ          posted as a NO bid at 1 − yes_ask

sum of the two bids = (f − h − σ) + (1 − f − h + σ) = 1 − 2h
```

**The skew cancels.** Whatever the tilt, the two bids sum to `1 − 2h` and the complete
set is bought below par by exactly the spread we chose. Snapping only helps: both legs
round down, lowering the sum further.

This is why skew is a **shift of both prices together** rather than per-leg. Skewing
legs independently would let the sum drift above 1 and have us mint against ourselves,
and no amount of downstream checking would make that a good design. The invariant is
arithmetic, not an assertion.

### 7.2 The raw skew

```
σ_raw = clamp(δ/δ_scale, −1, 1) · κ_inv  −  clamp(φ, −1, 1) · κ_flow
```

The signs are opposite **by design**. A positive skew shifts both prices *down*, making
us keener to shed YES. Inventory enters positive: being long YES should make us sell it.
Flow enters **negative**: buyers pressing means price is going up and we follow the
market rather than lean into it — shifting down in the face of buying is how a maker
gets run over.

Defaults: `κ_inv = 0.02`, `κ_flow = 0.01`, `δ_scale = 100` shares.

### 7.3 Size skew, and why it replaces price skew wherever rewards exist

Under `Q_min` a price shift moves one leg toward `M` and the other away, and `Q_min`
then scores **the further one** — so a price tilt costs weight *quadratically*.
Shrinking a leg instead costs `min(x₁, x₂)`, which is *linear*. Same signal, cheaper
expression. So `SkewMode::Size` is used wherever a reward programme exists, and
`SkewMode::Price` only where there is none.

```
lean   = clamp( σ_raw / (|κ_inv| + |κ_flow|), −1, 1 )
floor  = ⌈ (x / c) / lot ⌉ · lot
shrunk = max( x · (1 − |lean|), floor )
```

It only ever **shrinks**. Growing the heavy leg buys nothing (§2.3.1) while tying up
more capital for it.

The floor is a **floor on the light leg**, not a cap of `1 − 1/c` on the lean, because
`1/c` does not divide exactly: at `c = 3` the capped-fraction form left legs at
50 : 16.66 — a ratio of 3.0006, breaching the very bound it enforced. And it is rounded
**up** onto the lot, because `snap_size` floors (correctly — rounding an order size up
would over-trade), so a floor of 16.666… would snap down to 16.66 and breach again, one
lot at a time.

---

## 8. Gates and refusals

Every refusal is a named variant, because a quiet engine must be distinguishable from a
broken one.

| gate | condition | variant |
|---|---|---|
| no programme | `R = 0` or `v = 0` | `NoRewardProgramme` |
| band too narrow | `v < 2τ` | `OutsideRewardBand` |
| below min size | `x < q_min` | `BelowRewardMinSize` |
| nothing pays | `max_h E(h) ≤ 0` | `OutsideRewardBand` |
| **midpoint divergence** | `\|f − M\| > 0.25·v` | `MidpointDiverged` |
| risk band | band forbids new risk | `WouldAddRisk` |
| capital floor | free collateral `< 0.40 · capital` | `Idle::CapitalFloor` |
| no mark | fair value unavailable | `Idle::NoFairValue` |

The **divergence gate** is what licenses §4's one simplification: the solver measures
`h` from `f` while the venue measures from `M`, and they are treated as the same number.
That is legitimate only while they are close, which is exactly what this enforces. A
quarter of the band — wide enough that ordinary tick-level disagreement does not stop
us, tight enough that one leg cannot sit outside the band while the other sits on the
midpoint.

Note `NoRewardProgramme` is checked **every tick**, not at startup. Programmes *lapse*:
a market quoted happily this morning can be unincentivised by the afternoon, and
anything resting there comes down. With no pool, income is identically zero and every
quote is pure adverse-selection exposure bought for nothing.

---

## 9. Queue position — `pm-signal::queue`

Our orders are not in the venue's book, so position must be inferred. On joining we sit
behind everything resting at our price, and advance only as that size leaves.

A shrinking level is **ambiguous**: a trade consumes strictly from the front and
advances us; a cancel could come from anywhere. This is the single largest source of
bias in any backtest, so it is made explicit and configurable rather than buried in a
default:

| attribution | rule | effect |
|---|---|---|
| `AllAhead` | every cancel advances us | optimistic; inflates fills |
| `ProRata` *(default)* | split by our share of the queue | unbiased under uniform cancels |
| `AllBehind` | we advance only by trading | conservative; stress test |

Trade volume is attributed separately and always from the front — that part is *not*
ambiguous: a trade at our price must have matched everything ahead of us first.

A large gap between `ProRata` and `AllBehind` fill counts means the measured `λ₁` is
mostly an attribution assumption and must be reported as such.

---

## 10. Measuring the fill curve — `pm-strategy::fit`

The unit of observation is a **rung** — the two legs at one `(market, level)` — not an
order, because `λ₁` is the *one-sided* rate and a both-legs fill is profit.

```
outcome ∈ { Neither, OneSide, Both }
```

Bucket by `u` in width-0.1 buckets, weighting each bucket's representative `u` by
resting time so it sits where the time was actually spent. Per bucket:

```
rate_j = one_sided_count_j / resting_days_j
```

Then ordinary least squares in log space, exact in `Decimal` via `MathematicalOps::ln`:

```
ln rate = ln λ₀ + k · ln u

k  = (n Σxy − Σx Σy) / (n Σx² − (Σx)²)        x = ln u,  y = ln rate
λ₀ = exp( (Σy − k Σx) / n )
```

### It refuses more readily than it fits

A badly fitted curve makes the bot **aggressive**, which is the one direction a
measurement error must never push it.

| refusal | trigger |
|---|---|
| `TooFewRungs` | fewer than 200 **usable** rungs |
| `TooFewBuckets` | fewer than 2 distinct buckets with one-sided fills |
| `NoSignal` | no resting time, or no one-sided fills at all |
| `ExponentTooLow` | fitted `k < 2.1` — rejected, not clamped |

"Usable" excludes rungs that rested outside their own band (`h > v`). Counting them
would let a bot quoting ineligibly report "not enough data yet" indefinitely — the same
refusal a healthy bot shows in its first hour, which is the one confusion this must
avoid.

`ExponentTooLow` is a rejection rather than a clamp: below 2 the objective loses its
interior optimum (§4.2), and clamping would present the curve as a shape it did not have.

### The loop

Rungs are appended to `data/soak/<UTC date>.jsonl` as each leaves the book, and
additionally **rolled every 15 minutes**. The roll matters: recording only on close
censors the sample, because fills end rungs while quiet rungs never record — which
inflates `λ₁` exactly where it should be lowest. At startup the bot loads the directory,
fits, and **logs the refusal when it cannot**, or a bot stuck in cold start looks
identical to one that chose the band edge on merit.

---

## 11. Risk bands — `pm-risk::bands`

A scalar utilisation maps to a posture, with hysteresis so noise cannot make the bot
oscillate.

| band | new risk | quoting | widen `×` |
|---|---|---|---|
| Green | yes | normal | 1.0 |
| Amber | no | reduce-only | 1.5 |
| Orange | no | passive unwind | 2.0 |
| Red | no | may cross, where proven economic | 3.0 |
| Black | no | **cancel everything, latch** | — |

Escalation and de-escalation are deliberately **not** mirror images:

- Escalation is immediate, reads *instantaneous* utilisation, and may skip levels
  (Green → Red is allowed). Dwell never delays it. Being trapped in a calm band while
  risk explodes is the one failure this machine must not have.
- De-escalation requires the exit threshold held *continuously* for a dwell period,
  steps down one level at a time, and reads a *smoothed* value so one quiet tick cannot
  release the band.

**Black halts; it does not liquidate.** Every hard fault means our view of the world is
untrustworthy — stale marks, dead feed, position mismatch, a market resolving underneath
us. Market-ordering out on untrustworthy state turns a data outage into a realised loss.
Red is the liquidating band, reached through the *score*, on data we still trust.

---

## 12. The screen — `pm-scan::score`

What the scanner ranks on, before any of the above runs:

```
capital ≈ x                               (yes + no ≈ 1, so a 5¢ market costs the
                                           same to quote as a 50¢ one)
share   = x / (x + band_depth)
reward/day = R · share
bps/day = reward/day ÷ capital × 10,000
```

Deliberately conservative in three places:

- **Spread capture is a boolean, not a number.** It needs a fill rate, which needs a
  queue model, which needs assumptions this module has no business making. Reported as
  "is there room inside the touch" rather than folded into a dollar figure that would
  look more precise than it is.
- **Competition is over-counted.** `band_depth` is raw, both sides, unweighted. If every
  competitor were balanced two-sided theirs would be about half of it — but the
  denominator also ignores `w(s) ≤ 1`, which pulls the other way. Over-counting
  understates our share. *A screen that errs low costs an opportunity; one that errs
  high costs money.*
- **`earning_days = max(days_to_resolution, 0.5)`.** A high *rate* on a market with an
  hour left is not an opportunity. Without this floor the ranking is dominated by
  same-day sports props whose headline bp/day is arithmetically true and practically
  meaningless.

Hard screens: `liquidity ≥ $5,000`, `spread ≤ 10 ticks`, `days ≤ 14`,
`band_depth / x ≤ 400`, `total reward ≥ $5`, `≥ 10 bp/day`.

The spread screen is separate from liquidity on purpose: a market can carry a large
headline liquidity figure and still be unquotable because its touch is 26¢ wide. There
is no fair value to quote around, the band becomes meaningless, and any mid-derived
estimate is fiction.

---

## 13. Parameters, and which are actually known

| parameter | value | status |
|---|---|---|
| reward weight exponent | 2 | **venue rule** |
| `c`, one-sided divisor | 3 | **UNVERIFIED** |
| in-money range | 0.10 – 0.90 | **UNVERIFIED** |
| `mid_size_cutoff` | 0 | **UNVERIFIED** |
| `k`, fill exponent | 3 | guess; soak must measure |
| `λ₀`, fill rate at mid | — | **unmeasured**; cold start active |
| `m`, adverse cost | 1.0 | guess |
| `w_flow` | 1.0 | guess |
| `π_max` | 2.0 | bounded by choice |
| `C` / capital hurdle | 10 bp/day | policy |
| free-capital floor | 40% | policy |
| max mid divergence | 0.25 · `v` | policy |
| `κ_inv`, `κ_flow`, `δ_scale` | 0.02, 0.01, 100 | policy |

`verified_against_venue` is **never defaulted to true**. Every unverified constant is a
named field rather than a literal, so a probe has exactly one thing to correct — a guess
buried in a scoring function is a guess nobody can find later.

The one-sided penalty is applied at **every** midpoint, not only inside the in-money
range, because the range is a guess. Applying it everywhere can only under-credit us;
skipping it in a range we have guessed wrong would over-credit, and an over-credit is
the one that spends real money on a quote that earns nothing.

---

## 14. What this model does *not* claim

Stated explicitly, because the gaps matter more than the formulas:

- **`λ₀` is unmeasured.** Until the soak clears 200 usable rungs the bot quotes at the
  outer edge of the band, which is the least it can earn. Every number in §4 is live
  code; none of it is yet *choosing* anything.
- **`m` is a guess.** The adverse cost of a one-sided fill is set to $1 per fill. It
  scales the entire cost term.
- **`c` is unverified.** It bounds size skew (§7.3) and sets the one-sided penalty. If
  it is wrong, both are wrong.
- **No spread-capture term.** Intentional (§0), but it means this model will decline
  markets a conventional maker would quote.
- **No cross-market hedging.** Sets are held to resolution; Polymarket's auto-redeem
  collects them. No on-chain merge path exists in this version.
- **Queue position is an inference, not an observation**, resting on an attribution
  rule we cannot verify from public data (§9).
- **The solver measures `h` from `f`, the venue from `M`.** Treated as equal, licensed
  only by the divergence gate (§8).

---

## File index

| § | crate / file |
|---|---|
| 2 | `pm-rewards/src/score.rs`, `params.rs` |
| 3 | `pm-signal/src/fair_value.rs` |
| 4 | `pm-strategy/src/band.rs` |
| 5 | `pm-engine/src/state.rs` |
| 6 | `pm-signal/src/flow.rs` |
| 7 | `pm-strategy/src/quote.rs` |
| 8 | `pm-strategy/src/quote.rs`, `pm-engine/src/state.rs` |
| 9 | `pm-signal/src/queue.rs` |
| 10 | `pm-strategy/src/fit.rs`, `pm-bot/src/run.rs` |
| 11 | `pm-risk/src/bands.rs` |
| 12 | `pm-scan/src/score.rs` |
