# Polymarket reward-floor market making

> **Status as of 2026-11-05.** 490 tests green, clippy clean, and **committed** at last.
> **The bot runs.** `pm run --event <slug> --capital 1000 --max-quote-size 200`
> connects, quotes both legs inside the reward band, respects a 40% free-capital floor,
> and prints an idle census explaining its own silence.
>
> **Two things stand between here and live money**, in order:
> 1. **A long soak.** The measurement loop is now closed — `run` records every rung's
>    life to `data/soak/` and fits `λ₁` from it at startup — so this is a matter of
>    letting it accumulate rather than of building anything.
> 2. **The ~$20 probe.** Every constant in `RewardParams` is still
>    `verified_against_venue: false`, and `run` refuses `TradingMode::Live` until that
>    changes.
>
> *(This file was rebuilt on 2026-11-05 after the original was lost to the repo being
> untracked. It records the current state and the findings worth keeping; it is not a
> verbatim history.)*

## The strategy

Polymarket only — the Kalshi leg is untradeable from this account, so the cross-venue
study was deleted. Two parts:

- **Provide liquidity where the reward programme pays best.** The business.
- **Take occasional probability inconsistencies net of fees.** An opportunistic bolt-on,
  measured continuously rather than assumed.

### What the live scans say

Scanned 2026-11-05, 263 markets, $1,000 of capital, 50-share quotes:

| | result |
|---|---|
| Reward markets clearing the hurdle | **9**, **$7.59/day** on ~$450 of capital |
| Complete-set arbitrage | 2 found: net **$1.26**, **$0.32** |
| Threshold ladders | 158 found, 91 readable, **zero violations** |

The same scan before the scoring fix read 17 markets and $22.8/day — twice the truth.
This figure is still a *model* estimate with every reward constant unverified and no
adverse-selection term.

The arbitrage side is a clean negative on every snapshot so far (~$2 each time). Worth
*watching* continuously — which is what the JSONL recorder does — not worth building a
strategy around.

### Thin or liquid

| market | band depth | our share | pool | earns |
|---|---|---|---|---|
| Russia-Ukraine talks | 478 (thinnest) | 17.3% | ~$3/day | $0.51/day |
| Gemini Carbon Nov 11 | 728 | 12.1% | ~$50/day | **$6.03/day** |
| Israel×Iran ceasefire | 17k (thickest) | 0.55% | ~$202/day | $1.11/day |

Neither extreme wins. The winner maximises **reward density =
`reward_rate_per_day / band_depth`**, which the scanner's `bp/day` column ranks on. So
thin-versus-liquid is not the selection axis.

Where it bites is risk, both ways: thin markets have a low one-sided fill rate — the cost
that matters — but no exit and no trustworthy external mark. **Density picks the market,
liquidity picks the size.**

## The inversion that shapes everything

**For a reward farmer the usual market-maker intuitions invert.** The programme pays for
*resting*, not for trading. A fill is the cost, not the income — and specifically the
*one-sided* fill, because both legs filling leaves a matched complete set worth exactly
$1 at resolution.

Consequences that follow, each of which is load-bearing somewhere in the code:

- Being at the **front of the queue is a liability**. The reward is identical either way.
- Order flow is a reason to **widen or withdraw**, never to chase.
- Queue position and flow are inputs to the **adverse-selection** side only.
- A market with **no reward programme is not worth quoting at all** — the objective has
  no spread-capture term, so it is `0 − cost`.

## The objective

Everything the engine knows reaches the quote through one function, over
`u = (v − h)/v`:

```
E(h) = daily_rate · share(h) − λ₁(h) · adverse_cost − capital_opportunity_cost
     = A·u²                  − B·u³                 − C
```

Order flow and queue position have **no control path of their own**: they raise `λ₁`, and
the solver turns a higher fill rate into a wider quote and eventually into no quote at
all. Widen-then-withdraw is a property of the objective, not a policy beside it.

Two shape constraints make that work:

- **The fill curve must be sharper than the reward curve.** With income `∝ u²` (the
  venue's rule) and cost `∝ u^k`, any `k ≤ 2` makes `E` convex and the optimum is always
  an endpoint — bang-bang, never widening. `k = 3` puts it interior at `u* = 2A/(3B)`,
  moving outward as pressure rises.
- **The objective needs a floor.** `k > 2` means income beats cost arbitrarily close to
  the band edge, so without `C` every market is worth quoting at the outermost tick and
  nothing is ever refused.

## What is built

| crate | role |
|---|---|
| `pm-rewards` | the `Q_min` scoring model, in one place, shared by scanner and engine |
| `pm-signal` | microprice fair value, multi-horizon flow, queue position, ladder coherence |
| `pm-strategy` | the band solver, the quote engine, the differ |
| `pm-oms` | order FSM, reservation ledger, pre-trade gate, self-cross book |
| `pm-engine` | `decide` (pure) and `Session` (the order driver) |
| `pm-scan` | market selection by reward density, plus the sweep recorder |
| `pm-bot` | the binary: `discover`, `scan`, `run`, `credentials` |

See [architecture.md](architecture.md) for how they fit together.

**Dropped deliberately:** on-chain merge (`pm-chain`). Matched sets are **held to
resolution** — price-risk-free, proven by `a_complete_set_is_always_risk_neutral` in
`pm-core` — and Polymarket's native **Auto-Redeem** toggle collects them. *Turn it on.*
The cost is capital velocity, which the 40% free-capital floor bounds and the soak
measures. Note that `pm-flatten` carried the `allow_onchain` flag and was deleted in the
concision pass, so reinstating merges means rebuilding that crate too.

## Findings worth keeping

Each of these was a bug or a wrong belief that the work itself corrected.

**Scoring.** `score.rs` summed both legs (`quote_size * 2`) where the venue's `Q_min`
takes the *smaller* — every reward estimate was twice the truth. `band_depth` is
deliberately *not* halved to compensate: it is a raw both-sides sum that also ignores the
`w(s) ≤ 1` weighting, so leaving it makes the screen pessimistic. A screen that errs low
costs an opportunity; one that errs high costs money.

**`complete_set_is_below_par` keyed by `(market, size)`.** Different-sized legs landed in
separate buckets, each holding one price of ~0.48, so every bucket passed and the
governing invariant compared nothing. A check that cannot fail is worse than no check.
Now keyed `(market, level)` — identity rather than coincidence.

**`c` bounds size skew.** `max(one, two)/c` overtakes `min(one, two)` once the heavy side
exceeds `c` times the light one, past which the quote is scored as though the light leg
were absent. The cap is a *floor on the light leg*, rounded up onto the size lot — the
fraction form left legs at 50:16.66, a ratio of 3.0006 breaching the bound it enforced.

**The snap costs a tick, so the band needs two.** `band_holds_a_quote` was `>= 2·tick`,
was loosened to `> tick` on the reasoning that a 1.5¢ band on a 1¢ grid admits a quote
at 1¢ scoring `((1.5-1)/1.5)² = 0.111`, and is `>= 2·tick` again. The loosening was
wrong: both legs snap *down* onto the grid — a snap must never make a quote more
aggressive than asked for — which moves each leg *away* from fair value by up to one
more tick. At `fv = 0.4293, h = 0.06`, the YES leg lands 0.0693 out, past a 0.065 band,
scoring nothing. So a chosen `h` is only safe when `h + tick <= v`, which with `h >=
tick` needs `v >= 2·tick`; `candidates()` now stops at `v - tick` rather than `v`.

This was not reasoned out — it was **read off the soak's own recordings**, which logged
rungs at `h/v = 1.03`. The measurement loop found a bug in the thing it was built to
measure, within an hour of being wired up. The matching lesson for the fitter: it counts
*usable* rungs, so an ineligible sample refuses with `have: 0` instead of reporting a
full one.

**Two unit errors in the competition figure.** Band depth is distance-weighted, so
subtracting our own *raw* share count over-subtracts. And our orders are quoted in token
space while the band is measured in YES space — a NO bid at 0.44 is a YES *ask* at 0.56,
on the other side of the midpoint.

**A double-advance in the queue model.** `consume_by_trading` advanced the queue without
updating `last_level_size`, so the level change reporting that same trade looked like an
unexplained shrinkage and was attributed to cancels — advancing us twice for one trade.
Zero tests had combined the two paths.

**The engine quoted markets with no reward programme.** Programmes *lapse*: a market
paying 100/day in the morning paid nothing by the afternoon and the engine carried on
quoting it on its default spread. Now `QuoteSkip::NoRewardProgramme`, and anything
resting there comes down.

**Every `info!` in the binary was suppressed.** `init_tracing` filtered on `pm_bot`, but
the tracing target is the `[[bin]]` name, `pm`. Invisible precisely because it suppressed
the evidence of itself.

**A group mark does not rescue an incentivised market with an unreadable book.** The
reward band is centred on the venue's midpoint, which comes from that same wide book, so
knowing what the market is worth does not say where the programme pays.

## Verification

House style: inline `#[cfg(test)] mod tests`, sentence-like names stating the invariant,
`dec!` literals. `cargo test --workspace` green (479) and
`cargo clippy --workspace --all-targets` clean. The workspace is **not** rustfmt-clean
(pre-existing) — do not run `cargo fmt --all`, it would bury the diff.

The live checks, because a compile is not a behaviour test:

```
pm scan --max-events 300 --min-return-bps 0
pm run  --event us-iran-effective-ceasefire-continues-throughptptpt-20261103 \
        --capital 1000 --max-quote-size 200
```

`run` should reach a stable heartbeat like:

```
heartbeat ticks=160 open_orders=8 legs_per_market=[0, 2, 2, 2, 2, 0] free=304
          idle={"CapitalFloor { free: $304, floor: $400 }": 14,
                "Refused(NoRewardProgramme)": 11}
```

Eight paired orders, the lapsed market declined, zero alarms. **Odd numbers in
`legs_per_market` are the signal to investigate** — that asymmetry is what found the
lone-leg bug, and an aggregate count would have hidden it.

Every recorded rung must also satisfy `half_spread <= max_spread`. A rung outside its
own band earned nothing while it rested, and the fitter will not count it.

## What a longer soak has to produce

- **`λ₁` and its exponent**, so `FillCurve::unmeasured()` stops parking quotes at the
  band edge and the solver starts optimising.
- **`adverse_cost`** — the real cost of a one-sided fill.
- **The set-accumulation rate**, which decides whether `pm-chain` ever needs building.
- **A re-run under `CancelAttribution::AllBehind`.** A large gap in fill counts means the
  measured `λ₁` is mostly an attribution assumption and must be reported as such.
- **`QuotePlan.deferred` near zero.** Steadily nonzero means `replace_ticks` is too
  tight, and raising it is cheaper than buying churn budget.


---

## The necessary-fixes pass (2026-11-05)

Three gaps, chosen by what they cost rather than by what was interesting.

### Version control

~24,000 lines across 13 crates were untracked. Two pieces of work had already been lost
irrecoverably — `FlowTracker` in the concision pass, and an earlier copy of this file.
Now committed.

### The measurement loop, closed

`FillCurve::unmeasured()` parks every quote at the outermost eligible tick, which is
right while the fill rate is unknown and costs about **120×** the reward score of a
quote one tick inside the band. Nothing ever made it known: the only measured curve in
the tree was in a test.

Now `crates/pm-strategy/src/fit.rs` fits `λ₁(u) = at_mid · u^k` by least squares in log
space, and `run` records each rung's life to `data/soak/` and fits from it at startup.

**The unit of observation is a rung, not an order** — the two legs at one
`(market, level)`. A rung filling on *both* legs leaves a matched set worth exactly $1,
which is profit; counting it as adverse selection would teach the engine to flee the
thing it exists to do.

Two bugs found while wiring it, both of the same shape — a silence that looks like a
decision:

- **A missing `data/soak/` returned `None` without a word**, via a `?` on `read_dir`.
  That is precisely the "silently stuck in cold start" failure the logging was written
  to prevent. Now the first-run case falls through to a logged refusal
  (`TooFewRungs { have: 0, need: 200 }`).
- **Recording only on close censors the sample in the worst direction.** A rung ends
  when something happens to it, and the most common something is a *fill* — so the
  collected sample would be the hits, with the quiet hours discarded, inflating the
  measured rate without bound. Open rungs now bank their elapsed resting time every 15
  minutes.

The fitter **refuses more readily than it fits**, because a flat or low curve makes the
engine quote *tighter*: under `MIN_RUNGS`, fewer than two distance buckets (one point
cannot identify a slope), no one-sided fills at all, or a fitted exponent below the
venue's own reward exponent — rejected, not clamped.

### The pre-trade gate, made real

`admit_context` had been feeding it constants that disabled most of its checks: zeroed
notionals so neither cap could bind, a zero clock skew marked *established*, a hardcoded
`kill_switch: false`, and the **global** open-order count where a per-market one belongs.
It was also configured four times looser than `Limits::for_capital` declares.

Every figure is now measured — `Session::market_notional`, `global_notional` and
`open_orders_in_market` derive from the order records rather than from a counter kept
alongside them, so they cannot drift out of step with what is actually resting. Clock
skew comes from the venue's own epoch-millisecond timestamp on every frame, and an
unmeasured clock reads as *unestablished* rather than as zero: not knowing the skew and
knowing it to be nil are different claims, and only one is safe to sign an order against.

The tests assert the caps now **bind**, which is the whole point of the exercise.
