//! The quote engine.
//!
//! # Complete-set quoting
//!
//! The risk-neutral opening posture is a bid on YES *and* a bid on NO of the same
//! market. On the YES price axis that is simply a two-sided quote: a bid on NO at `q`
//! is an offer on YES at `1 - q`. So both legs are derived from one pair of YES-space
//! prices, which makes the governing invariant fall out arithmetically rather than
//! having to be checked and patched:
//!
//! ```text
//! yes_bid = fv - half_spread - skew
//! yes_ask = fv + half_spread - skew      (posted as a NO bid at 1 - yes_ask)
//!
//! raw sum of the two bids
//!   = (fv - hs - skew) + (1 - fv - hs + skew)
//!   = 1 - 2*hs
//! ```
//!
//! The skew cancels. Whatever the inventory tilt, the two bids sum to `1 - 2*half_spread`,
//! so the complete set is bought below par by exactly the spread we chose. Snapping only
//! helps: both legs round *down*, which lowers the sum further.
//!
//! That is why skew is applied as a **shift of both prices together** rather than
//! separately per leg. Skewing the legs independently would let the sum drift above one
//! and have us mint against ourselves, and no amount of downstream checking would make
//! that a good design.
//!
//! # What the spread has to cover
//!
//! Resting liquidity is free on this venue -- the fee schedule is taker-only -- so the
//! half-spread does not have to cover a maker fee. What it must cover is adverse
//! selection: we are filled precisely when the market is running through our level.
//! The floor is therefore one tick, widened by the risk band and by order flow.

use pm_core::{
    FeeSchedule, Grid, MarketIndex, Outcome, PassiveSide, Price, Qty, Side, TokenId,
};
use pm_rewards::{DEFAULT_ONE_SIDED_DIVISOR, RewardParams};
use rust_decimal::Decimal;

use crate::band::{BandChoice, BandInput, BandRefusal, FillCurve, best_half_spread, candidates};

/// What the risk engine permits in one market.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuoteDirective {
    /// Whether exposure-increasing quotes may be posted at all.
    pub allow_new_risk: bool,
    /// Multiplier on the base half-spread.
    pub widen: Decimal,
    /// Ceiling on any single quote.
    pub max_size: Qty,
    /// Only quotes that reduce existing exposure.
    pub reduce_only: bool,
}

impl QuoteDirective {
    pub fn normal(max_size: Qty) -> Self {
        Self {
            allow_new_risk: true,
            widen: Decimal::ONE,
            max_size,
            reduce_only: false,
        }
    }
}

/// How inventory and flow tilt the quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkewMode {
    /// Shift both YES-space prices together. The classic posture, and the right one
    /// when there is no reward programme to lose.
    #[default]
    Price,
    /// Leave the prices alone and lean by *size* instead.
    ///
    /// Under the reward rule a price shift moves one leg closer to the scoring
    /// midpoint and the other further away, and `Q_min` then scores the further one —
    /// so the tilt costs weight **quadratically**. Shrinking a leg instead costs
    /// `min(x1, x2)`, which is linear. Same signal, cheaper expression.
    Size,
}

/// The reward programme as it applies to one market, from the book.
///
/// Separate from [`QuoteParams`] because these vary per market and per tick, while the
/// parameters are a property of the strategy.
#[derive(Debug, Clone)]
pub struct MarketRewards {
    pub params: RewardParams,
    /// Weighted resting size competing for the pool, excluding ours.
    pub competition: Decimal,
    /// The midpoint the venue measures band distances from, when it is knowable.
    ///
    /// `None` when the book is one-sided or crossed. A missing scoring midpoint
    /// disables the divergence gate rather than failing it: the gate exists to catch
    /// disagreement, and there is nothing to disagree with.
    pub scoring_mid: Option<Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuoteParams {
    /// Half-spread before widening, in price units.
    ///
    /// Used only when the market has no reward programme. With one, the half-spread is
    /// solved for over the eligible band — see [`crate::band::best_half_spread`].
    pub base_half_spread: Decimal,
    /// Minimum clearance the two bids must leave below par, over and above costs.
    pub min_edge: Decimal,
    /// How hard inventory pushes the quote away from more of the same.
    pub inventory_skew: Decimal,
    /// How hard order flow pushes the quote.
    pub flow_tilt: Decimal,
    /// Inventory, in shares, at which the skew reaches its full strength.
    pub inventory_scale: Decimal,
    /// Number of price levels to post per side.
    pub levels: usize,
    /// Extra half-spread per additional level.
    pub level_step: Decimal,
    /// How the inventory and flow tilts are expressed.
    pub skew_mode: SkewMode,
    /// The measured one-sided fill rate. Pessimistic until the soak replaces it.
    pub fills: FillCurve,
    /// `m`: what one one-sided fill costs, in USDC.
    pub adverse_cost: Decimal,
    /// Daily return the capital a quote ties up must beat, as a fraction.
    ///
    /// The hurdle the scanner applies at market selection, applied again here at
    /// position selection. Without it the solver would post at the band edge for
    /// arbitrarily little — see `band::BandInput::capital_opportunity_cost`.
    pub capital_hurdle_per_day: Decimal,
    /// How far our fair value may sit from the venue's scoring midpoint, as a fraction
    /// of the band, before we decline to quote.
    ///
    /// The programme measures distance from *its* midpoint; we quote around *ours*.
    /// When they disagree materially, chasing the band means posting at a price our own
    /// model calls wrong — collecting a subsidy for standing in front of a move we
    /// predict, which is the definition of adverse selection.
    pub max_mid_divergence: Decimal,
}

impl Default for QuoteParams {
    fn default() -> Self {
        Self {
            base_half_spread: Decimal::new(2, 2),
            min_edge: Decimal::new(5, 3),
            inventory_skew: Decimal::new(2, 2),
            flow_tilt: Decimal::new(1, 2),
            inventory_scale: Decimal::from(100),
            levels: 1,
            level_step: Decimal::new(1, 2),
            // `Price` is the default because it is right for an unincentivised market.
            // `quote_market` switches to `Size` wherever a reward programme is present,
            // so the cheaper expression is used exactly where it pays.
            skew_mode: SkewMode::Price,
            fills: FillCurve::unmeasured(),
            adverse_cost: Decimal::ONE,
            // 10 bp/day, matching the scanner's default hurdle.
            capital_hurdle_per_day: Decimal::new(1, 3),
            // A quarter of the band. Wide enough that ordinary tick-level disagreement
            // does not stop us quoting, tight enough that a leg cannot end up outside
            // the band while the other sits on the midpoint.
            max_mid_divergence: Decimal::new(25, 2),
        }
    }
}

/// Everything the engine needs about one market.
#[derive(Debug, Clone)]
pub struct MarketInput {
    pub market: MarketIndex,
    pub yes_token: TokenId,
    pub no_token: TokenId,
    pub grid: Grid,
    pub fees: FeeSchedule,
    /// Consensus fair value for YES, in `(0, 1)`.
    pub fair_value: Decimal,
    /// Net YES exposure: `qty(YES) - qty(NO)`. Positive means long the outcome.
    pub delta: Decimal,
    /// Order-flow tilt in `[-1, 1]`. Positive means buyers are pressing.
    ///
    /// Only the **sign** is used here, to decide which leg to shrink. The magnitude
    /// goes to `adverse_pressure`, because one-sidedness costs us whichever way it
    /// points.
    pub flow: Decimal,
    /// Multiplier on the expected one-sided fill rate for current conditions, `>= 1`.
    ///
    /// Carries order flow and queue position into the band solver. See
    /// [`crate::band::BandInput::adverse_pressure`] for why this is the only channel
    /// they get.
    pub adverse_pressure: Decimal,
    pub directive: QuoteDirective,
    /// The reward programme, when this market has one.
    pub rewards: Option<MarketRewards>,
}

/// One quote the engine wants resting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredQuote {
    pub market: MarketIndex,
    pub token: TokenId,
    pub outcome: Outcome,
    pub side: Side,
    pub price: Price,
    pub size: Qty,
    pub reduce_only: bool,
    /// Which rung of the ladder this leg belongs to, counting outward from the touch.
    ///
    /// Carried so that the two legs of one rung can be identified as a pair. Size will
    /// not do: the moment the legs are skewed by size they stop sharing a key, and the
    /// complete-set invariant that is supposed to compare them stops comparing
    /// anything. See [`complete_set_is_below_par`].
    pub level: u32,
}

/// Why no quote was produced on a side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteSkip {
    /// The band forbids adding exposure and this leg would add it.
    WouldAddRisk,
    /// The spread would not clear costs plus the required edge.
    EdgeTooThin,
    /// The price snapped outside the tradeable range.
    PriceUnrepresentable,
    /// Below the venue's minimum order size.
    SizeTooSmall,
    /// No position inside the reward band is worth holding: either the band holds no
    /// grid price strictly inside it, or every eligible position loses money once
    /// adverse selection is priced.
    ///
    /// Deliberately not a zero-scoring quote at the band edge. A resting order that
    /// earns nothing is pure adverse-selection exposure.
    OutsideRewardBand,
    /// Our size is below the size the programme scores. All or nothing: a shrunken
    /// non-scoring quote has the exposure of a real one and none of the income.
    BelowRewardMinSize,
    /// Our fair value and the venue's scoring midpoint disagree by more than the
    /// configured fraction of the band.
    MidpointDiverged,
    /// The market has no live reward programme, so there is no income to quote for.
    ///
    /// The objective `E(h) = daily_rate·share(h) − λ₁(h)·m` has no spread-capture term
    /// — by decision, because for this strategy a fill is the *cost*. With no pool the
    /// income is identically zero and every quote is pure adverse-selection exposure
    /// bought for nothing.
    ///
    /// Reward programmes **lapse**: a market quoted happily this morning can be
    /// unincentivised by the afternoon, and the engine has to notice rather than carry
    /// on quoting it.
    NoRewardProgramme,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteSet {
    pub quotes: Vec<DesiredQuote>,
    /// Legs deliberately not posted, with the reason, so a quiet engine can be
    /// distinguished from a broken one.
    pub skipped: Vec<(Outcome, QuoteSkip)>,
}

impl QuoteSet {
    /// A whole-market refusal, recorded against both legs.
    ///
    /// Both, rather than one: the caller's census counts legs, and a market-level
    /// refusal that showed up as a single skipped leg would read as a half-quoted
    /// market rather than an absent one.
    pub fn refused(reason: QuoteSkip) -> Self {
        Self {
            quotes: Vec::new(),
            skipped: vec![(Outcome::Yes, reason), (Outcome::No, reason)],
        }
    }
}

/// Builds the desired quotes for one market.
pub fn quote_market(input: &MarketInput, params: &QuoteParams) -> QuoteSet {
    let mut quotes = Vec::new();
    let mut skipped = Vec::new();

    let tick = input.grid.tick.get();

    // The reward programme, if there is one, decides both the half-spread and whether
    // to quote at all. Resolved before any price is computed, because every refusal
    // here is a refusal of the whole market rather than of one leg.
    let reward_plan = match resolve_rewards(input, params) {
        Ok(plan) => plan,
        Err(reason) => return QuoteSet::refused(reason),
    };

    // Two tilts, and they pull in opposite directions by design.
    //
    // A positive skew shifts both YES-space prices *down*, making us keener to shed
    // YES exposure. Inventory therefore enters with a positive sign: being long YES
    // should make us sell it. Order flow enters with a negative sign, because buyers
    // pressing means the price is going up and we want to follow the market rather
    // than lean into it -- shifting down in the face of buying is how a market maker
    // gets run over.
    let inventory_term = (input.delta / params.inventory_scale.max(Decimal::ONE))
        .clamp(-Decimal::ONE, Decimal::ONE)
        * params.inventory_skew;
    let flow_term = input.flow.clamp(-Decimal::ONE, Decimal::ONE) * params.flow_tilt;
    let raw_skew = inventory_term - flow_term;

    // The same lean, expressed one way or the other. In `Size` mode the prices stay
    // symmetric and the heavier leg is shrunk instead; see `SkewMode::Size`.
    let skew_mode = reward_plan.skew_mode(params);
    let (skew, size_lean) = match skew_mode {
        SkewMode::Price => (raw_skew, Decimal::ZERO),
        SkewMode::Size => (Decimal::ZERO, size_lean_from(raw_skew, params)),
    };

    for level in 0..params.levels.max(1) {
        let half_spread = match reward_plan.half_spread {
            // Solved over the eligible band. The directive's widening still applies,
            // but it may not push the quote outside the band it was solved in.
            Some(solved) => (solved * input.directive.widen)
                .min(reward_plan.outer_bound.unwrap_or(solved))
                .max(solved)
                + params.level_step * Decimal::from(level as u64),
            None => params.base_half_spread * input.directive.widen
                + params.level_step * Decimal::from(level as u64),
        }
        // A quote inside one tick of fair value is not a quote, it is a gift.
        .max(tick);

        // Both legs come from one pair of YES-space prices, so the skew cancels in
        // their sum. See the module docs.
        let yes_bid_raw = input.fair_value - half_spread - skew;
        let yes_ask_raw = input.fair_value + half_spread - skew;

        let base_size = level_size(input, params, level);
        let (yes_size, no_size) = lean_sizes(base_size, size_lean, &input.grid);

        // The YES leg: a bid on the YES token. Buying YES *increases* delta, so it
        // reduces exposure only when we are already short the outcome.
        match build_leg(
            input,
            Outcome::Yes,
            yes_bid_raw,
            yes_size,
            input.delta < Decimal::ZERO,
            level as u32,
        ) {
            Ok(quote) => quotes.push(quote),
            Err(reason) => skipped.push((Outcome::Yes, reason)),
        }

        // The NO leg: a bid on the NO token at `1 - yes_ask`, which is the same thing
        // as offering YES, but locks collateral instead of requiring inventory. Buying
        // NO *decreases* delta, so it reduces exposure when we are long the outcome.
        match build_leg(
            input,
            Outcome::No,
            Decimal::ONE - yes_ask_raw,
            no_size,
            input.delta > Decimal::ZERO,
            level as u32,
        ) {
            Ok(quote) => quotes.push(quote),
            Err(reason) => skipped.push((Outcome::No, reason)),
        }
    }

    // The governing invariant, re-checked on the snapped prices actually being sent.
    // It should hold by construction; verifying it here means a future change to the
    // skew or the rounding cannot quietly break it.
    quotes.retain(|quote| quote.size >= input.grid.min_size);
    if !complete_set_is_below_par(&quotes, params.min_edge) {
        return QuoteSet::refused(QuoteSkip::EdgeTooThin);
    }

    // All or nothing, now applied to *leg construction* and not only to size.
    //
    // The legs are built independently and either can fail on its own — most easily
    // near the extremes, where `1 - (fair_value + h)` goes negative and the NO bid is
    // dropped as unrepresentable. Keeping the survivor looks harmless and is not: under
    // `Q_min` a lone leg scores `x/c` instead of `x` while carrying the full
    // adverse-selection exposure of a two-sided quote. Found by the paper soak, which
    // quoted a 0.9785 market on one leg and reported `legs_per_market=[1, 2, 2, 2, …]`.
    //
    // Only when we are quoting to *earn*. A reduce-only posture posts one leg on
    // purpose, and refusing that would strand us in a position.
    if reward_plan.incentivised
        && input.directive.allow_new_risk
        && let Some(orphan) = lone_leg_level(&quotes)
    {
        quotes.retain(|quote| quote.level != orphan);
        let reason = skipped
            .iter()
            .find(|(_, skip)| *skip != QuoteSkip::WouldAddRisk)
            .map(|(_, skip)| *skip)
            .unwrap_or(QuoteSkip::PriceUnrepresentable);
        if quotes.is_empty() {
            return QuoteSet::refused(reason);
        }
    }

    QuoteSet { quotes, skipped }
}

/// Whether each level's two bids sum below par by at least `min_edge`.
///
/// Crossing par is not merely unprofitable: the engine would mint a complete set out of
/// our own collateral, so we would be paying for the privilege of trading with
/// ourselves.
///
/// # Why the key is `(market, level)` and not `(market, size)`
///
/// It was `(market, size)`, which worked only because the two legs of a rung happened
/// to be the same size. The moment they differ -- which is the whole point of size
/// skew -- each leg lands in a bucket of its own, each bucket holds a single price of
/// about 0.48, every bucket passes, and the invariant silently stops comparing
/// anything. A check that cannot fail is worse than no check, because it reads as
/// coverage.
pub fn complete_set_is_below_par(quotes: &[DesiredQuote], min_edge: Decimal) -> bool {
    use std::collections::BTreeMap;

    // Pair the legs by the rung they were emitted on. Identity, not coincidence.
    let mut by_level: BTreeMap<(MarketIndex, u32), Decimal> = BTreeMap::new();
    for quote in quotes {
        if quote.side != Side::Buy {
            continue;
        }
        *by_level
            .entry((quote.market, quote.level))
            .or_insert(Decimal::ZERO) += quote.price.get();
    }

    by_level
        .values()
        .all(|sum| *sum <= Decimal::ONE - min_edge)
}

fn build_leg(
    input: &MarketInput,
    outcome: Outcome,
    raw_price: Decimal,
    size: Qty,
    reduces_risk: bool,
    level: u32,
) -> Result<DesiredQuote, QuoteSkip> {
    if !reduces_risk && (!input.directive.allow_new_risk || input.directive.reduce_only) {
        return Err(QuoteSkip::WouldAddRisk);
    }

    // Bids always round down: a snap must never make a quote more aggressive than the
    // engine asked for.
    let price = Price::snap(raw_price, input.grid.tick, PassiveSide::Bid)
        .map_err(|_| QuoteSkip::PriceUnrepresentable)?;

    let size = input
        .grid
        .snap_size(size.min(input.directive.max_size))
        .ok_or(QuoteSkip::SizeTooSmall)?;

    Ok(DesiredQuote {
        market: input.market,
        token: match outcome {
            Outcome::Yes => input.yes_token.clone(),
            Outcome::No => input.no_token.clone(),
        },
        outcome,
        side: Side::Buy,
        price,
        size,
        reduce_only: reduces_risk && input.directive.reduce_only,
        level,
    })
}

/// What the reward programme decided about this market, before any price is computed.
struct RewardPlan {
    /// The solved half-spread, or `None` when the market is unincentivised and the
    /// configured base spread applies.
    half_spread: Option<Decimal>,
    /// The outermost eligible position. Widening may not push a quote past it: outside
    /// the band the quote earns nothing, and a wider *non-scoring* quote is strictly
    /// worse than a narrower scoring one.
    outer_bound: Option<Decimal>,
    incentivised: bool,
}

impl RewardPlan {
    /// `Size` wherever a reward programme is present, whatever the configured default.
    ///
    /// A price lean costs reward weight quadratically and a size lean costs it
    /// linearly, so the choice is not a matter of taste once there is a pool to lose.
    fn skew_mode(&self, params: &QuoteParams) -> SkewMode {
        if self.incentivised {
            SkewMode::Size
        } else {
            params.skew_mode
        }
    }
}

/// Decides whether and where to quote in an incentivised market.
fn resolve_rewards(input: &MarketInput, params: &QuoteParams) -> Result<RewardPlan, QuoteSkip> {
    let Some(rewards) = input.rewards.as_ref() else {
        return Ok(RewardPlan {
            half_spread: None,
            outer_bound: None,
            incentivised: false,
        });
    };
    if !rewards.params.is_incentivised() {
        return Ok(RewardPlan {
            half_spread: None,
            outer_bound: None,
            incentivised: false,
        });
    }

    // The gate, before the solve: the band solver measures distance from fair value
    // while the venue measures it from the scoring midpoint, and treating those as the
    // same number is only legitimate while they agree.
    if let Some(scoring_mid) = rewards.scoring_mid {
        let divergence = (input.fair_value - scoring_mid).abs();
        if divergence > params.max_mid_divergence * rewards.params.max_spread {
            return Err(QuoteSkip::MidpointDiverged);
        }
    }

    let band_input = BandInput {
        tick: input.grid.tick.get(),
        min_edge: params.min_edge,
        rewards: rewards.params.clone(),
        competition: rewards.competition,
        size: input.directive.max_size,
        adverse_cost: params.adverse_cost,
        fills: params.fills,
        adverse_pressure: input.adverse_pressure,
        // Both legs together tie up very nearly the share count in dollars, because the
        // two prices sum to just under one.
        capital_opportunity_cost: input.directive.max_size.get()
            * params.capital_hurdle_per_day,
    };

    match best_half_spread(&band_input) {
        BandChoice::Quote { half_spread, .. } => Ok(RewardPlan {
            half_spread: Some(half_spread),
            outer_bound: candidates(&band_input).last().copied(),
            incentivised: true,
        }),
        BandChoice::Decline(BandRefusal::BelowMinSize) => Err(QuoteSkip::BelowRewardMinSize),
        BandChoice::Decline(_) => Err(QuoteSkip::OutsideRewardBand),
    }
}

/// Turns the price-units skew into a size lean in `[-max, max]`.
///
/// Positive means *shrink the YES leg*, matching the sign convention of the price skew:
/// a positive skew shifts YES-space prices down to shed YES exposure, and shrinking the
/// YES bid sheds it the cheaper way.
///
/// Normalised by the largest skew the parameters can produce, so the lean reaches its
/// cap exactly when the price skew would have reached its own.
fn size_lean_from(skew: Decimal, params: &QuoteParams) -> Decimal {
    let full = params.inventory_skew.abs() + params.flow_tilt.abs();
    if full <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    (skew / full).clamp(-Decimal::ONE, Decimal::ONE)
}

/// Applies the lean, shrinking one leg and leaving the other whole.
///
/// Only ever *shrinks*. Growing the heavy leg instead would buy nothing — `Q_min` is
/// pinned to the lighter side — while tying up more capital for it.
///
/// # The floor, and why it is a floor rather than a capped fraction
///
/// `Q_min` takes `min(one, two)` only until the heavy side exceeds `c` times the light
/// one; past that, `max(one, two)/c` takes over and the quote is scored as though the
/// light leg were not there. So the light leg may never fall below `base / c`.
///
/// Expressed as a floor on the result rather than as a cap of `1 - 1/c` on the lean,
/// because `1/c` does not divide exactly: at `c = 3` the capped-fraction form left the
/// legs at 50:16.66, a ratio of 3.0006 that breached the very bound it was meant to
/// enforce.
///
/// The floor is rounded **up** onto the size lot for the same reason. `Grid::snap_size`
/// floors, correctly — rounding an order size up would over-trade — so a floor of
/// `50/3 = 16.666…` would be snapped down to `16.66` and breach the bound again, one
/// lot at a time. Round up here and the snap has nowhere to fall.
fn lean_sizes(base: Qty, lean: Decimal, grid: &Grid) -> (Qty, Qty) {
    if lean.is_zero() || DEFAULT_ONE_SIDED_DIVISOR <= Decimal::ZERO {
        return (base, base);
    }
    let exact_floor = base.get() / DEFAULT_ONE_SIDED_DIVISOR;
    let floor = (exact_floor / grid.lot).ceil() * grid.lot;
    let shrunk = Qty::clamped((base.get() * (Decimal::ONE - lean.abs())).max(floor));
    if lean > Decimal::ZERO {
        (shrunk, base)
    } else {
        (base, shrunk)
    }
}

/// The first rung carrying only one of its two legs, if any.
///
/// A rung is a complete set or it is nothing: the two legs together are what buy a
/// dollar for `1 - 2h`, and one of them alone is a directional bet we did not intend to
/// make.
fn lone_leg_level(quotes: &[DesiredQuote]) -> Option<u32> {
    let mut counts: std::collections::BTreeMap<u32, usize> = Default::default();
    for quote in quotes {
        *counts.entry(quote.level).or_default() += 1;
    }
    counts
        .into_iter()
        .find(|(_, count)| *count == 1)
        .map(|(level, _)| level)
}

/// Size decays with distance from the touch, so the inner level carries the most.
fn level_size(input: &MarketInput, params: &QuoteParams, level: usize) -> Qty {
    let divisor = Decimal::from((level + 1) as u64);
    let scaled = input.directive.max_size.get() / divisor;
    let _ = params;
    Qty::clamped(scaled)
}

#[cfg(test)]
mod tests {
    use pm_core::Tick;
    use rust_decimal_macros::dec;

    use super::*;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn input(fair_value: Decimal, delta: Decimal, flow: Decimal) -> MarketInput {
        MarketInput {
            market: MarketIndex(0),
            yes_token: TokenId::new("yes"),
            no_token: TokenId::new("no"),
            grid: Grid::new(tick(), dec!(0.01), qty(dec!(5))).unwrap(),
            fees: FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25)),
            fair_value,
            delta,
            flow,
            directive: QuoteDirective::normal(qty(dec!(50))),
            adverse_pressure: Decimal::ONE,
            // Unincentivised by default, so the existing cases keep testing the plain
            // posture. The reward cases opt in through `with_rewards`.
            rewards: None,
        }
    }

    /// The live Michigan programme: 6.5c band, 50-share minimum, $600/day.
    fn with_rewards(mut input: MarketInput, competition: Decimal) -> MarketInput {
        input.rewards = Some(MarketRewards {
            params: RewardParams::from_venue(dec!(6.5), qty(dec!(50)), dec!(600)),
            competition,
            scoring_mid: None,
        });
        input
    }

    fn leg(set: &QuoteSet, outcome: Outcome) -> Option<&DesiredQuote> {
        set.quotes.iter().find(|q| q.outcome == outcome)
    }

    fn skipped_for(set: &QuoteSet, reason: QuoteSkip) -> bool {
        set.skipped.iter().any(|(_, got)| *got == reason)
    }

    #[test]
    fn a_fresh_market_is_quoted_with_bids_on_both_legs() {
        // The risk-neutral opening posture: no position, so both sides are bids and we
        // are flat in open-order space.
        let set = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &QuoteParams::default());

        assert_eq!(set.quotes.len(), 2);
        assert!(set.quotes.iter().all(|q| q.side == Side::Buy));
        assert_eq!(leg(&set, Outcome::Yes).unwrap().price.get(), dec!(0.48));
        assert_eq!(leg(&set, Outcome::No).unwrap().price.get(), dec!(0.48));
    }

    #[test]
    fn the_two_bids_always_sum_below_par() {
        // The governing invariant. Crossing par does not merely lose money -- the
        // engine would mint a complete set out of our own collateral.
        let params = QuoteParams::default();
        for fair in [dec!(0.05), dec!(0.19), dec!(0.50), dec!(0.81), dec!(0.95)] {
            for delta in [dec!(-500), dec!(-50), Decimal::ZERO, dec!(50), dec!(500)] {
                for flow in [dec!(-1), Decimal::ZERO, dec!(1)] {
                    let set = quote_market(&input(fair, delta, flow), &params);
                    let sum: Decimal = set.quotes.iter().map(|q| q.price.get()).sum();
                    if set.quotes.len() == 2 {
                        assert!(
                            sum <= Decimal::ONE - params.min_edge,
                            "fair {fair} delta {delta} flow {flow} summed to {sum}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_incentivised_market_is_quoted_inside_its_band_not_at_the_default_spread() {
        // The posture this whole phase exists to fix. The default half-spread is 2c
        // against a 6.5c band, which is neither solved for nor related to the
        // programme. The solved quote must come from the band's own tick window.
        let input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(10_000));
        let set = quote_market(&input, &QuoteParams::default());

        let yes = leg(&set, Outcome::Yes).expect("a YES leg");
        let half_spread = dec!(0.50) - yes.price.get();
        assert!(
            half_spread < dec!(0.065),
            "a quote outside the band earns nothing: {half_spread}"
        );
        assert!(half_spread >= dec!(0.01), "and it must clear a tick");
    }

    #[test]
    fn an_unincentivised_market_still_uses_the_configured_spread() {
        // The reward path must not leak into markets that have no programme.
        let set = quote_market(
            &input(dec!(0.50), Decimal::ZERO, Decimal::ZERO),
            &QuoteParams::default(),
        );
        let yes = leg(&set, Outcome::Yes).expect("a YES leg");
        assert_eq!(dec!(0.50) - yes.price.get(), dec!(0.02));
    }

    #[test]
    fn a_band_too_narrow_to_hold_a_quote_posts_nothing_rather_than_a_free_option() {
        // Not a quote at the band edge, which would earn exactly zero while carrying
        // the full adverse-selection exposure of a real one.
        let mut input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(100));
        input.rewards.as_mut().unwrap().params =
            RewardParams::from_venue(dec!(1), qty(dec!(50)), dec!(600));

        let set = quote_market(&input, &QuoteParams::default());
        assert!(set.quotes.is_empty());
        assert!(skipped_for(&set, QuoteSkip::OutsideRewardBand));
    }

    #[test]
    fn an_incentivised_market_is_never_quoted_on_one_leg_alone() {
        // Found by the paper soak. Near the extremes the NO bid price
        // `1 - (fair_value + h)` goes negative and is dropped as unrepresentable; the
        // surviving YES leg looks harmless and is not, because under Q_min it scores
        // x/c while carrying the exposure of a full two-sided quote.
        let mut input = with_rewards(input(dec!(0.98), Decimal::ZERO, Decimal::ZERO), dec!(100));
        input.grid = Grid::new(Tick::new(dec!(0.001)).unwrap(), dec!(0.01), qty(dec!(5))).unwrap();

        let set = quote_market(&input, &QuoteParams::default());
        assert!(
            set.quotes.is_empty(),
            "expected no quote at all, got {:?}",
            set.quotes
        );
        assert!(!set.skipped.is_empty(), "and a reason for it");
    }

    #[test]
    fn a_reduce_only_posture_may_still_post_a_single_leg() {
        // The exception that keeps the rule safe. Refusing a lone leg while unwinding
        // would strand us in the position we are trying to leave.
        let mut input = with_rewards(input(dec!(0.50), dec!(500), Decimal::ZERO), dec!(100));
        input.directive.allow_new_risk = false;
        input.directive.reduce_only = true;

        let set = quote_market(&input, &QuoteParams::default());
        assert_eq!(set.quotes.len(), 1, "{:?}", set.quotes);
        assert_eq!(set.quotes[0].outcome, Outcome::No, "the risk-reducing leg");
    }

    #[test]
    fn an_unincentivised_market_may_still_be_quoted_on_one_leg() {
        // With no reward programme there is no Q_min to lose, so a single leg is an
        // ordinary one-sided quote rather than a mistake.
        let mut input = input(dec!(0.98), Decimal::ZERO, Decimal::ZERO);
        input.grid = Grid::new(Tick::new(dec!(0.001)).unwrap(), dec!(0.01), qty(dec!(5))).unwrap();

        let set = quote_market(&input, &QuoteParams::default());
        assert_eq!(set.quotes.len(), 1, "{:?}", set.quotes);
    }

    #[test]
    fn a_size_under_the_reward_minimum_refuses_the_market_rather_than_shrinking() {
        // All or nothing. A 20-share quote against a 50-share minimum scores zero, so
        // posting it buys exposure and no income.
        let mut input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(100));
        input.directive.max_size = qty(dec!(20));

        let set = quote_market(&input, &QuoteParams::default());
        assert!(set.quotes.is_empty());
        assert!(skipped_for(&set, QuoteSkip::BelowRewardMinSize));
    }

    #[test]
    fn a_fair_value_far_from_the_scoring_midpoint_declines_to_quote() {
        // Chasing the band when our model disagrees with the venue's midpoint means
        // posting at a price we ourselves call wrong -- a subsidy collected for
        // standing in front of a move we predict.
        let mut input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(100));
        let params = QuoteParams::default();
        // Tolerance is a quarter of a 6.5c band, so 0.01625.
        input.rewards.as_mut().unwrap().scoring_mid = Some(dec!(0.48));
        let diverged = quote_market(&input, &params);
        assert!(skipped_for(&diverged, QuoteSkip::MidpointDiverged));

        // Just inside the tolerance, and it quotes.
        input.rewards.as_mut().unwrap().scoring_mid = Some(dec!(0.49));
        let agreed = quote_market(&input, &params);
        assert!(!agreed.quotes.is_empty(), "{:?}", agreed.skipped);

        // And the gate is symmetric: the same gap the other way must also refuse.
        input.rewards.as_mut().unwrap().scoring_mid = Some(dec!(0.52));
        assert!(skipped_for(
            &quote_market(&input, &params),
            QuoteSkip::MidpointDiverged
        ));
    }

    #[test]
    fn an_unknowable_scoring_midpoint_disables_the_gate_rather_than_failing_it() {
        // A one-sided book has no midpoint to disagree with. Refusing on that basis
        // would silence the engine in exactly the thin markets it is aimed at.
        let mut input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(100));
        input.rewards.as_mut().unwrap().scoring_mid = None;
        assert!(!quote_market(&input, &QuoteParams::default()).quotes.is_empty());
    }

    #[test]
    fn inventory_leans_by_size_in_an_incentivised_market_and_by_price_otherwise() {
        // The substitution this phase makes. With a pool to lose, the lean must not
        // move the prices -- a price shift costs reward weight quadratically.
        let flat = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(100));
        let long = with_rewards(input(dec!(0.50), dec!(100), Decimal::ZERO), dec!(100));
        let params = QuoteParams::default();

        let flat_set = quote_market(&flat, &params);
        let long_set = quote_market(&long, &params);
        let flat_yes = leg(&flat_set, Outcome::Yes).expect("a YES leg");
        let long_yes = leg(&long_set, Outcome::Yes).expect("a YES leg");

        assert_eq!(
            flat_yes.price, long_yes.price,
            "an incentivised lean must leave the prices alone"
        );
        assert!(
            long_yes.size < flat_yes.size,
            "being long YES must shrink the YES bid: {} vs {}",
            long_yes.size.get(),
            flat_yes.size.get()
        );
        // The NO leg is untouched: only ever shrink, never grow, because Q_min is
        // pinned to the lighter side and growing the heavy one just locks up capital.
        let long_no = leg(&long_set, Outcome::No).expect("a NO leg");
        let flat_no = leg(&flat_set, Outcome::No).expect("a NO leg");
        assert_eq!(long_no.size, flat_no.size);
    }

    #[test]
    fn a_size_lean_never_exceeds_the_one_sided_divisor() {
        // Past `c:1` the venue scores the quote as though the light leg were absent,
        // so leaning further stops being a lean and becomes a one-sided quote.
        // Asserted against `pm_rewards` directly so the two crates cannot drift.
        let params = QuoteParams::default();
        for delta in [dec!(50), dec!(500), dec!(5_000), dec!(1_000_000)] {
            let input = with_rewards(input(dec!(0.50), delta, dec!(-1)), dec!(100));
            let set = quote_market(&input, &params);
            let (Some(yes), Some(no)) = (leg(&set, Outcome::Yes), leg(&set, Outcome::No)) else {
                continue;
            };
            let (light, heavy) = if yes.size <= no.size {
                (yes.size.get(), no.size.get())
            } else {
                (no.size.get(), yes.size.get())
            };
            assert!(
                heavy <= light * DEFAULT_ONE_SIDED_DIVISOR,
                "delta {delta} leaned {heavy}:{light}, past the {DEFAULT_ONE_SIDED_DIVISOR}:1 cap"
            );
        }
    }

    #[test]
    fn the_two_bids_still_sum_below_par_under_a_size_lean() {
        // Phase 0 re-keyed the par invariant from (market, size) to (market, level)
        // precisely so that size-skewed legs stay comparable. This is the case that
        // was silently unchecked before that fix.
        let params = QuoteParams {
            levels: 3,
            ..QuoteParams::default()
        };
        for delta in [dec!(-500), dec!(-80), Decimal::ZERO, dec!(80), dec!(500)] {
            for flow in [dec!(-1), Decimal::ZERO, dec!(1)] {
                let input = with_rewards(input(dec!(0.50), delta, flow), dec!(100));
                let set = quote_market(&input, &params);
                let mut by_level: std::collections::BTreeMap<u32, Decimal> = Default::default();
                for quote in &set.quotes {
                    *by_level.entry(quote.level).or_default() += quote.price.get();
                }
                for (level, sum) in by_level {
                    assert!(
                        sum <= Decimal::ONE - params.min_edge,
                        "delta {delta} flow {flow} level {level} summed to {sum}"
                    );
                }
            }
        }
    }

    #[test]
    fn widening_under_stress_cannot_push_a_quote_outside_the_band() {
        // The risk band widens quotes; the reward band caps them. A widened quote that
        // lands outside the programme earns nothing, which is strictly worse than a
        // narrower one that still scores.
        let input = with_rewards(input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), dec!(10_000));
        let mut stressed = input.clone();
        stressed.directive.widen = dec!(10);

        let set = quote_market(&stressed, &QuoteParams::default());
        let yes = leg(&set, Outcome::Yes).expect("a YES leg");
        let half_spread = dec!(0.50) - yes.price.get();
        assert!(
            half_spread < dec!(0.065),
            "widening pushed the quote out of the band: {half_spread}"
        );
    }

    #[test]
    fn legs_of_different_sizes_at_one_level_are_still_compared_against_par() {
        // The bug this keying change exists to kill. Two legs of one rung, summing to
        // 1.02 -- plainly above par -- but carrying different sizes. Keyed by
        // `(market, size)` they landed in separate buckets of 0.51 each, both passed,
        // and the invariant reported success without ever adding them together.
        let leg = |outcome: Outcome, price: Decimal, size: Decimal| DesiredQuote {
            market: MarketIndex(0),
            token: TokenId::new("t"),
            outcome,
            side: Side::Buy,
            price: Price::new(price, tick()).unwrap(),
            size: qty(size),
            reduce_only: false,
            level: 0,
        };
        let skewed = vec![
            leg(Outcome::Yes, dec!(0.51), dec!(50)),
            leg(Outcome::No, dec!(0.51), dec!(30)),
        ];
        assert!(
            !complete_set_is_below_par(&skewed, dec!(0.005)),
            "two legs of one rung summing to 1.02 must fail however they are sized"
        );

        // Different rungs are independent, and must stay so: rung 0 and rung 1 are not
        // a complete set and summing across them would reject correct ladders.
        let two_rungs = vec![
            leg(Outcome::Yes, dec!(0.48), dec!(50)),
            leg(Outcome::No, dec!(0.48), dec!(30)),
            DesiredQuote {
                level: 1,
                ..leg(Outcome::Yes, dec!(0.47), dec!(25))
            },
            DesiredQuote {
                level: 1,
                ..leg(Outcome::No, dec!(0.47), dec!(25))
            },
        ];
        assert!(complete_set_is_below_par(&two_rungs, dec!(0.005)));
    }

    #[test]
    fn inventory_skew_shifts_both_legs_together_so_the_sum_is_unchanged() {
        // Skewing the legs independently would let the sum drift above one. Shifting
        // both prices by the same amount makes the invariant arithmetic rather than
        // something to be checked and patched.
        let params = QuoteParams::default();
        let flat = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);
        let long = quote_market(&input(dec!(0.50), dec!(100), Decimal::ZERO), &params);

        let flat_sum: Decimal = flat.quotes.iter().map(|q| q.price.get()).sum();
        let long_sum: Decimal = long.quotes.iter().map(|q| q.price.get()).sum();
        assert_eq!(flat_sum, long_sum, "the skew cancels in the sum");

        // But the individual legs did move: being long YES lowers the YES bid.
        assert!(
            leg(&long, Outcome::Yes).unwrap().price < leg(&flat, Outcome::Yes).unwrap().price
        );
        assert!(
            leg(&long, Outcome::No).unwrap().price > leg(&flat, Outcome::No).unwrap().price
        );
    }

    #[test]
    fn being_short_skews_the_other_way() {
        let params = QuoteParams::default();
        let flat = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);
        let short = quote_market(&input(dec!(0.50), dec!(-100), Decimal::ZERO), &params);

        assert!(
            leg(&short, Outcome::Yes).unwrap().price > leg(&flat, Outcome::Yes).unwrap().price,
            "holding NO makes us keener to buy YES"
        );
    }

    #[test]
    fn order_flow_tilts_the_quote_with_the_market() {
        let params = QuoteParams::default();
        let calm = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);
        let buying = quote_market(&input(dec!(0.50), Decimal::ZERO, dec!(1)), &params);

        // Buyers pressing: we are less willing to sell YES exposure, so the NO bid
        // retreats and the YES bid firms.
        assert!(leg(&buying, Outcome::No).unwrap().price < leg(&calm, Outcome::No).unwrap().price);
    }

    #[test]
    fn amber_posts_only_the_leg_that_reduces_exposure() {
        // "Stop adding risk" means exactly one side of the quote survives.
        let mut market = input(dec!(0.50), dec!(100), Decimal::ZERO);
        market.directive.allow_new_risk = false;

        let set = quote_market(&market, &QuoteParams::default());

        assert_eq!(set.quotes.len(), 1);
        assert_eq!(
            set.quotes[0].outcome,
            Outcome::No,
            "long YES, so only the NO bid -- which sheds exposure -- is posted"
        );
        assert!(
            set.skipped
                .iter()
                .any(|(outcome, reason)| *outcome == Outcome::Yes
                    && *reason == QuoteSkip::WouldAddRisk)
        );
    }

    #[test]
    fn a_short_position_reverses_which_leg_survives() {
        let mut market = input(dec!(0.50), dec!(-100), Decimal::ZERO);
        market.directive.allow_new_risk = false;

        let set = quote_market(&market, &QuoteParams::default());
        assert_eq!(set.quotes.len(), 1);
        assert_eq!(set.quotes[0].outcome, Outcome::Yes);
    }

    #[test]
    fn a_flat_book_under_amber_posts_nothing() {
        // With no exposure, neither leg reduces risk, so both are refused.
        let mut market = input(dec!(0.50), Decimal::ZERO, Decimal::ZERO);
        market.directive.allow_new_risk = false;

        let set = quote_market(&market, &QuoteParams::default());
        assert!(set.quotes.is_empty());
        assert_eq!(set.skipped.len(), 2);
    }

    #[test]
    fn the_half_spread_never_falls_below_one_tick() {
        // A quote inside a tick of fair value is a gift, and on a one-tick market there
        // is nothing to capture anyway.
        let params = QuoteParams {
            base_half_spread: dec!(0.0001),
            ..QuoteParams::default()
        };
        let set = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);

        assert_eq!(leg(&set, Outcome::Yes).unwrap().price.get(), dec!(0.49));
        assert_eq!(leg(&set, Outcome::No).unwrap().price.get(), dec!(0.49));
    }

    #[test]
    fn widening_under_stress_pushes_both_quotes_away_from_fair_value() {
        let params = QuoteParams::default();
        let calm = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);

        let mut stressed = input(dec!(0.50), Decimal::ZERO, Decimal::ZERO);
        stressed.directive.widen = dec!(3);
        let stressed = quote_market(&stressed, &params);

        assert!(leg(&stressed, Outcome::Yes).unwrap().price < leg(&calm, Outcome::Yes).unwrap().price);
        assert!(leg(&stressed, Outcome::No).unwrap().price < leg(&calm, Outcome::No).unwrap().price);
    }

    #[test]
    fn a_ladder_decays_in_size_and_widens_in_price() {
        let params = QuoteParams {
            levels: 3,
            ..QuoteParams::default()
        };
        let set = quote_market(&input(dec!(0.50), Decimal::ZERO, Decimal::ZERO), &params);

        let yes: Vec<_> = set
            .quotes
            .iter()
            .filter(|q| q.outcome == Outcome::Yes)
            .collect();
        assert_eq!(yes.len(), 3);

        for pair in yes.windows(2) {
            assert!(pair[1].price < pair[0].price, "each level is further out");
            assert!(pair[1].size <= pair[0].size, "and carries less size");
        }
    }

    #[test]
    fn every_ladder_level_independently_sums_below_par() {
        let params = QuoteParams {
            levels: 3,
            ..QuoteParams::default()
        };
        let set = quote_market(&input(dec!(0.50), dec!(80), dec!(0.5)), &params);
        assert!(complete_set_is_below_par(&set.quotes, params.min_edge));
    }

    #[test]
    fn quotes_near_the_extremes_are_dropped_rather_than_clamped() {
        // At a fair value of 0.02 with a 2c half-spread, the YES bid would snap to zero,
        // which is not a tradeable price. Dropping the leg is correct; clamping it to
        // one tick would post a quote the engine never asked for.
        let params = QuoteParams::default();
        let set = quote_market(&input(dec!(0.02), Decimal::ZERO, Decimal::ZERO), &params);

        assert!(
            set.skipped
                .iter()
                .any(|(_, reason)| *reason == QuoteSkip::PriceUnrepresentable)
                || set.quotes.iter().all(|q| q.price.get() > Decimal::ZERO)
        );
    }

    #[test]
    fn a_size_below_the_venue_minimum_is_refused_not_rounded_up() {
        let mut market = input(dec!(0.50), Decimal::ZERO, Decimal::ZERO);
        market.directive.max_size = qty(dec!(2));

        let set = quote_market(&market, &QuoteParams::default());

        assert!(set.quotes.is_empty());
        assert!(
            set.skipped
                .iter()
                .all(|(_, reason)| *reason == QuoteSkip::SizeTooSmall)
        );
    }

    #[test]
    fn the_invariant_check_catches_a_hand_built_crossing_pair() {
        // Guards the check itself: if a future change to skew or rounding produced
        // these, the engine must refuse them.
        let crossing = vec![
            DesiredQuote {
                market: MarketIndex(0),
                token: TokenId::new("yes"),
                outcome: Outcome::Yes,
                side: Side::Buy,
                price: Price::new(dec!(0.62), tick()).unwrap(),
                size: qty(dec!(50)),
                reduce_only: false,
                level: 0,
            },
            DesiredQuote {
                market: MarketIndex(0),
                token: TokenId::new("no"),
                outcome: Outcome::No,
                side: Side::Buy,
                price: Price::new(dec!(0.39), tick()).unwrap(),
                size: qty(dec!(50)),
                reduce_only: false,
                level: 0,
            },
        ];

        assert!(!complete_set_is_below_par(&crossing, dec!(0.005)));
    }
}

