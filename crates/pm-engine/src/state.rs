//! The decision itself.

use pm_core::{
    FeeSchedule, Grid, LogicalInstant, MarketIndex, Qty, TokenId, Usdc, to_synthetic,
};
use pm_rewards::{RestingLevel, RewardParams, band_depth_weighted, level_weight, scoring_mid};
use pm_risk::Band;
use pm_signal::{FairValue, FairValueProblem};
use pm_strategy::{
    DiffContext, DifferParams, LiveQuote, MarketInput, MarketRewards, QuoteDirective, QuoteParams,
    QuotePlan, QuoteSkip, diff, end_state_crosses, quote_market,
};
use rust_decimal::Decimal;

/// Everything about one market at one instant.
#[derive(Debug, Clone)]
pub struct MarketState {
    pub market: MarketIndex,
    pub yes_token: TokenId,
    pub no_token: TokenId,
    pub grid: Grid,
    pub fees: FeeSchedule,
    /// The combined book in YES space, best first on each side.
    pub bids: Vec<RestingLevel>,
    pub asks: Vec<RestingLevel>,
    /// The reward programme, when the venue publishes one for this market.
    pub rewards: Option<RewardParams>,
    /// Net YES exposure: `qty(YES) - qty(NO)`.
    pub delta: Decimal,
    /// Order-flow tilt in `[-1, 1]`, signed by the aggressor. Only the sign steers the
    /// size lean; the magnitude goes to the fill-rate estimate.
    pub flow: Decimal,
    /// Decayed traded volume over the medium horizon, in shares.
    ///
    /// Paired with `queue_ahead` it answers the only question queue position is good
    /// for: will the volume that typically arrives reach us?
    pub recent_volume: Decimal,
    /// Shares resting ahead of our *most exposed* leg, when we have one resting.
    ///
    /// The minimum across our legs, not the average: it is the leg nearest the front
    /// that gets hit, and averaging would hide it behind a sheltered one.
    pub queue_ahead: Option<Decimal>,
    /// Our orders currently resting.
    pub live: Vec<LiveQuote>,
    /// The group consensus mark, when this market belongs to an exhaustive group.
    ///
    /// Preferred over the single-market midpoint whenever present: it carries
    /// cross-market information the lone book does not. `None` is the common case —
    /// most incentivised markets are not in an exhaustive group.
    pub group_mark: Option<Decimal>,
}

impl MarketState {
    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.first().map(|level| level.price)
    }

    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.first().map(|level| level.price)
    }

    fn bid_size(&self) -> Decimal {
        self.bids.first().map(|level| level.size).unwrap_or_default()
    }

    fn ask_size(&self) -> Decimal {
        self.asks.first().map(|level| level.size).unwrap_or_default()
    }

    /// What our own resting orders contribute to the venue's scored band depth.
    ///
    /// Subtracted from the competition figure, because counting ourselves as our own
    /// competition understates our share — silently, and in the direction that makes
    /// every market we are already quoting look worse than it is.
    ///
    /// # Two conversions that have to happen, and both are easy to miss
    ///
    /// The depth is **weighted**, so this must be weighted too. Subtracting a raw share
    /// count from a distance-weighted sum over-subtracts, and can drive the competition
    /// negative on a book we are a large part of.
    ///
    /// And our orders are quoted in *token* space while the band is measured in YES
    /// space: a NO bid at 0.44 is a YES ask at 0.56, which sits on the other side of
    /// the midpoint and at a completely different distance from it. `to_synthetic` is
    /// the conversion, and skipping it would weight half our orders by the reflection
    /// of their true distance.
    fn our_scored_depth(&self, mid: Decimal, rewards: &RewardParams) -> Decimal {
        self.live
            .iter()
            .filter(|order| order.remaining >= rewards.min_size)
            .map(|order| {
                let synthetic = to_synthetic(order.outcome, order.side, order.price);
                level_weight(synthetic.yes_price.get() - mid, rewards.max_spread)
                    * order.remaining.get()
            })
            .sum()
    }
}

/// The book-wide state a single market's decision still depends on.
#[derive(Debug, Clone, Copy)]
pub struct PortfolioState {
    /// Declared capital ceiling.
    pub capital: Usdc,
    /// Collateral not already committed to a position or a reservation.
    pub free_collateral: Usdc,
    pub band: Band,
    /// Utilisation, for the band's risk pricing.
    pub utilisation: Decimal,
    /// Whether the places fit without the collateral the cancels would release.
    pub has_headroom: bool,
}

#[derive(Debug, Clone)]
pub struct EngineParams {
    pub quote: QuoteParams,
    pub differ: DifferParams,
    /// Ceiling on one market's quote size.
    pub max_quote_size: Qty,
    /// Fraction of capital that must remain free before a *new* position is opened.
    ///
    /// Holding matched complete sets to resolution rather than merging them means
    /// capital leaves circulation until the market resolves. That is not price risk —
    /// a matched set pays exactly $1 in every state — but it is a slow, quiet drain,
    /// and without a floor the first symptom is an engine that has stopped earning for
    /// reasons nobody looked for.
    pub free_capital_floor: Decimal,
    /// Whether on-chain merges may be planned. `false` for this version: sets are held
    /// to resolution and Polymarket's own auto-redeem collects them.
    pub allow_onchain: bool,
    /// How much a fully one-sided market raises the expected one-sided fill rate.
    ///
    /// `1.0` means an imbalance of 1 doubles it. A parameter rather than a literal
    /// because it is a guess until the soak measures how flow actually predicts fills.
    pub flow_pressure_weight: Decimal,
    /// Ceiling on the extra pressure queue position may contribute.
    ///
    /// Bounded because the queue estimate rests on cancel attribution, which is
    /// ambiguous by construction. An unbounded term would let an inference we cannot
    /// verify shut the strategy down on its own.
    pub max_queue_pressure: Decimal,
}

impl Default for EngineParams {
    fn default() -> Self {
        Self {
            quote: QuoteParams::default(),
            differ: DifferParams::default(),
            max_quote_size: Qty::clamped(Decimal::from(50)),
            free_capital_floor: Decimal::new(40, 2),
            allow_onchain: false,
            flow_pressure_weight: Decimal::ONE,
            max_queue_pressure: Decimal::TWO,
        }
    }
}

/// Why no plan was produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Idle {
    /// No trustworthy mark. Never substituted with a default.
    NoFairValue(FairValueProblem),
    /// The quote engine refused the market.
    Refused(QuoteSkip),
    /// Free capital is below the floor and every leg on offer would add risk.
    ///
    /// Distinct from `Refused(WouldAddRisk)`, which is the band talking. An operator
    /// seeing that would go looking at the risk engine; this says the book has simply
    /// run out of circulating collateral, which is a different problem with a different
    /// fix — and, since the drain is slow and silent, one worth naming explicitly.
    CapitalFloor { free: Usdc, floor: Usdc },
    /// The band forbids sending anything at all.
    BandHalted(Band),
    /// The plan's end state would have crossed our own quotes, so it was discarded
    /// whole rather than patched.
    WouldSelfCross(MarketIndex),
    /// Nothing needed changing.
    AlreadyCorrect,
}

/// What the engine wants done about one market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Act(Box<QuoteOutcome>),
    Idle(Idle),
}

/// An actionable plan, with the reasoning that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteOutcome {
    pub plan: QuotePlan,
    /// The mark the quote was built around.
    pub fair_value: Decimal,
    /// The venue's scoring midpoint, when the book admits one.
    pub scoring_mid: Option<Decimal>,
    /// Whether the free-capital floor forced this market reduce-only.
    pub capital_constrained: bool,
    /// Legs the quote engine declined, so a half-quoted market is explicable.
    pub skipped: Vec<(pm_core::Outcome, QuoteSkip)>,
}

/// Decides what to do about one market.
pub fn decide(
    market: &MarketState,
    portfolio: &PortfolioState,
    params: &EngineParams,
    now: LogicalInstant,
) -> Decision {
    // Black latches and cancels everything. Checked first because no later refusal
    // should be able to leave orders resting that the band wants pulled.
    if !portfolio.band.allows_quoting() {
        let plan = diff(
            &[],
            &market.live,
            DiffContext {
                now,
                cancel_only: true,
                has_headroom: portfolio.has_headroom,
            },
            &params.differ,
        );
        return if plan.is_empty() {
            Decision::Idle(Idle::BandHalted(portfolio.band))
        } else {
            Decision::Act(Box::new(QuoteOutcome {
                plan,
                fair_value: Decimal::ZERO,
                scoring_mid: None,
                capital_constrained: false,
                skipped: Vec::new(),
            }))
        };
    }

    // The mark. Group consensus when there is one, the lone book's midpoint when there
    // is not, and nothing at all when neither can be trusted.
    let fair_value = match market.group_mark {
        Some(mark) => mark,
        None => {
            // The microprice, not the midpoint: the touch carries size, and ignoring
            // it throws away the one piece of information it actually holds.
            let lone = FairValue::from_microprice(
                market.best_bid(),
                market.bid_size(),
                market.best_ask(),
                market.ask_size(),
                market.grid.tick.get(),
            );
            match lone.get(MarketIndex(0)) {
                Some(mark) => mark,
                None => {
                    let problem = match lone {
                        FairValue::Unavailable(problem) => problem,
                        FairValue::Ok { .. } => FairValueProblem::MissingQuotes,
                    };
                    return Decision::Idle(Idle::NoFairValue(problem));
                }
            }
        }
    };

    // No programme, no income. The objective carries no spread-capture term, so an
    // unincentivised market is all cost — and programmes lapse, so a market that paid
    // this morning may not this afternoon. Anything resting there still comes down.
    let incentivised = market
        .rewards
        .as_ref()
        .is_some_and(RewardParams::is_incentivised);
    if !incentivised {
        let plan = diff(
            &[],
            &market.live,
            DiffContext {
                now,
                cancel_only: false,
                has_headroom: portfolio.has_headroom,
            },
            &params.differ,
        );
        return if plan.is_empty() {
            Decision::Idle(Idle::Refused(QuoteSkip::NoRewardProgramme))
        } else {
            Decision::Act(Box::new(QuoteOutcome {
                plan,
                fair_value,
                scoring_mid: None,
                capital_constrained: false,
                skipped: vec![
                    (pm_core::Outcome::Yes, QuoteSkip::NoRewardProgramme),
                    (pm_core::Outcome::No, QuoteSkip::NoRewardProgramme),
                ],
            }))
        };
    }

    // The capital floor. Not a halt: risk-*reducing* legs still go through, because a
    // floor that trapped us inside a position would be worse than the drain it exists
    // to prevent.
    let floor = portfolio.capital.get() * params.free_capital_floor;
    let capital_constrained = portfolio.free_collateral.get() < floor;

    let directive = QuoteDirective {
        allow_new_risk: portfolio.band.allows_new_risk() && !capital_constrained,
        widen: widen_for(portfolio.band),
        max_size: params.max_quote_size,
        reduce_only: !portfolio.band.allows_new_risk(),
    };

    let rewards = market.rewards.as_ref().map(|rewards| {
        let venue_mid = scoring_mid(&market.bids, &market.asks, rewards.mid_size_cutoff);
        // Falls back to our own mark only for the depth arithmetic, never for the
        // divergence gate below -- that one must compare against the venue's number or
        // it is comparing our mark with itself.
        let depth_mid = venue_mid.unwrap_or(fair_value);
        let total = band_depth_weighted(&market.bids, &market.asks, depth_mid, rewards);
        MarketRewards {
            competition: (total - market.our_scored_depth(depth_mid, rewards))
                .max(Decimal::ZERO),
            scoring_mid: venue_mid,
            params: rewards.clone(),
        }
    });
    let scoring_mid_value = rewards.as_ref().and_then(|r| r.scoring_mid);

    let input = MarketInput {
        market: market.market,
        yes_token: market.yes_token.clone(),
        no_token: market.no_token.clone(),
        grid: market.grid,
        fees: market.fees,
        fair_value,
        delta: market.delta,
        flow: market.flow,
        directive,
        rewards,
        adverse_pressure: adverse_pressure(market, params),
    };

    let wanted = quote_market(&input, &params.quote);
    if wanted.quotes.is_empty() {
        // The market was refused outright. Still diff, because resting orders in a
        // market we no longer want to quote must come down.
        let plan = diff(
            &[],
            &market.live,
            DiffContext {
                now,
                cancel_only: false,
                has_headroom: portfolio.has_headroom,
            },
            &params.differ,
        );
        let reason = wanted
            .skipped
            .first()
            .map(|(_, skip)| *skip)
            .unwrap_or(QuoteSkip::EdgeTooThin);
        // Attribute the refusal to the floor when the floor is what caused it. The
        // band and the floor both surface as `WouldAddRisk`, and sending an operator
        // to the wrong one of the two costs a debugging session.
        let reason = if capital_constrained && reason == QuoteSkip::WouldAddRisk {
            Idle::CapitalFloor {
                free: portfolio.free_collateral,
                floor: Usdc::from_decimal(floor, pm_core::Rounding::AgainstUs),
            }
        } else {
            Idle::Refused(reason)
        };
        return if plan.is_empty() {
            Decision::Idle(reason)
        } else {
            Decision::Act(Box::new(QuoteOutcome {
                plan,
                fair_value,
                scoring_mid: scoring_mid_value,
                capital_constrained,
                skipped: wanted.skipped,
            }))
        };
    }

    let plan = diff(
        &wanted.quotes,
        &market.live,
        DiffContext {
            now,
            cancel_only: false,
            has_headroom: portfolio.has_headroom,
        },
        &params.differ,
    );

    // The last gate, and the only one that discards a whole plan. A plan can be
    // individually sensible action by action and still mint a complete set against
    // ourselves in the window where the old and new quotes are both live.
    if let Some(crossed) = end_state_crosses(&market.live, &plan, params.differ.self_cross_guard) {
        return Decision::Idle(Idle::WouldSelfCross(crossed));
    }

    if plan.is_empty() {
        return Decision::Idle(Idle::AlreadyCorrect);
    }

    Decision::Act(Box::new(QuoteOutcome {
        plan,
        fair_value,
        scoring_mid: scoring_mid_value,
        capital_constrained,
        skipped: wanted.skipped,
    }))
}

/// How much more likely a fill is than the measured curve alone would suggest.
///
/// Returns `>= 1`, and `1` exactly when nothing is known or nothing is unusual. This is
/// the **only** channel through which order flow and queue position reach the quote:
/// both raise the expected one-sided fill rate, and the band solver turns a higher fill
/// rate into a wider quote and eventually into no quote at all. See
/// `pm_strategy::band::BandInput::adverse_pressure`.
///
/// # The two terms
///
/// **Flow** enters as a magnitude. One-sidedness is what costs us — we are filled on one
/// leg and not the other — and that is true whichever direction the pressure points. The
/// sign is used elsewhere, to choose which leg to shrink.
///
/// **Queue** enters as *reach*: the fraction of the size ahead of us that recently
/// traded volume would clear. At a reach of 1 the queue in front typically empties
/// within the horizon, so we are exposed; well below 1 we are sheltered behind it, which
/// for a reward farmer is the comfortable place to be. With nothing resting there is no
/// queue to reason about and the term is absent rather than zero.
fn adverse_pressure(market: &MarketState, params: &EngineParams) -> Decimal {
    let flow_term = market.flow.abs().clamp(Decimal::ZERO, Decimal::ONE)
        * params.flow_pressure_weight.max(Decimal::ZERO);

    let queue_term = match market.queue_ahead {
        Some(ahead) if ahead > Decimal::ZERO => {
            let reach = market.recent_volume.max(Decimal::ZERO) / ahead;
            reach.min(params.max_queue_pressure.max(Decimal::ZERO))
        }
        // At the very front of the queue, or nothing ahead of us at all: the next print
        // at our price reaches us. That is the maximum this term can say.
        Some(_) => params.max_queue_pressure.max(Decimal::ZERO),
        None => Decimal::ZERO,
    };

    Decimal::ONE + flow_term + queue_term
}

/// How much the band widens a quote.
///
/// Green quotes normally. Everything above it is unwinding, and a wider quote both
/// earns more per fill and is hit less often — which is what reducing exposure wants.
/// Black never reaches here: it cancels.
pub fn widen_for(band: Band) -> Decimal {
    match band {
        Band::Green => Decimal::ONE,
        Band::Amber => Decimal::new(15, 1),
        Band::Orange => Decimal::TWO,
        Band::Red | Band::Black => Decimal::from(3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_core::{ClientOrderId, Outcome, Price, Side, Tick};
    use rust_decimal_macros::dec;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn at(seconds: u64) -> LogicalInstant {
        LogicalInstant::from_nanos(seconds * 1_000_000_000)
    }

    fn book(bid: Decimal, ask: Decimal, size: Decimal) -> (Vec<RestingLevel>, Vec<RestingLevel>) {
        (
            vec![RestingLevel::new(bid, size)],
            vec![RestingLevel::new(ask, size)],
        )
    }

    fn market() -> MarketState {
        let (bids, asks) = book(dec!(0.49), dec!(0.51), dec!(500));
        MarketState {
            market: MarketIndex(0),
            yes_token: TokenId::new("yes"),
            no_token: TokenId::new("no"),
            grid: Grid::new(tick(), dec!(0.01), qty(dec!(5))).unwrap(),
            fees: FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25)),
            bids,
            asks,
            rewards: None,
            delta: Decimal::ZERO,
            flow: Decimal::ZERO,
            recent_volume: Decimal::ZERO,
            queue_ahead: None,
            live: Vec::new(),
            group_mark: None,
        }
    }

    fn incentivised() -> MarketState {
        MarketState {
            rewards: Some(RewardParams::from_venue(
                dec!(6.5),
                qty(dec!(50)),
                dec!(600),
            )),
            ..market()
        }
    }

    fn portfolio() -> PortfolioState {
        PortfolioState {
            capital: Usdc::exact(dec!(1000)),
            free_collateral: Usdc::exact(dec!(1000)),
            band: Band::Green,
            utilisation: Decimal::ZERO,
            has_headroom: true,
        }
    }

    fn plan_of(decision: &Decision) -> &QuotePlan {
        match decision {
            Decision::Act(outcome) => &outcome.plan,
            Decision::Idle(idle) => panic!("expected a plan, got {idle:?}"),
        }
    }

    #[test]
    fn a_fresh_incentivised_market_is_quoted_on_both_legs() {
        let decision = decide(&incentivised(), &portfolio(), &EngineParams::default(), at(1));
        let plan = plan_of(&decision);
        assert_eq!(plan.places.len(), 2, "{plan:?}");
        assert!(plan.cancels.is_empty());
    }

    #[test]
    fn a_market_with_no_trustworthy_mark_is_left_alone_rather_than_guessed() {
        // The Spotify book: a 68-cent spread whose midpoint is the centre of an
        // interval of ignorance. Quoting around it would be inventing a price.
        let mut market = incentivised();
        (market.bids, market.asks) = book(dec!(0.023), dec!(0.705), dec!(500));

        let decision = decide(&market, &portfolio(), &EngineParams::default(), at(1));
        assert_eq!(
            decision,
            Decision::Idle(Idle::NoFairValue(FairValueProblem::TooWide))
        );
    }

    #[test]
    fn a_one_sided_book_yields_no_mark_and_no_quote() {
        let mut market = incentivised();
        market.asks.clear();
        assert_eq!(
            decide(&market, &portfolio(), &EngineParams::default(), at(1)),
            Decision::Idle(Idle::NoFairValue(FairValueProblem::MissingQuotes))
        );
    }

    #[test]
    fn a_group_mark_is_preferred_to_the_lone_books_midpoint() {
        // The group carries cross-market information the single book does not, so it
        // must win wherever it exists. Within the divergence tolerance, or the gate
        // below would refuse the market before preference could be observed.
        let mut market = incentivised();
        market.group_mark = Some(dec!(0.505));

        let decision = decide(&market, &portfolio(), &EngineParams::default(), at(1));
        match decision {
            Decision::Act(outcome) => assert_eq!(outcome.fair_value, dec!(0.505)),
            Decision::Idle(idle) => panic!("expected a plan, got {idle:?}"),
        }
    }

    #[test]
    fn no_quality_of_mark_rescues_a_market_with_no_programme() {
        // A perfect group mark is not income. The objective pays only from the reward
        // pool, so knowing exactly what an unincentivised market is worth changes
        // nothing about whether it is worth quoting.
        let mut market = market();
        market.group_mark = Some(dec!(0.40));

        assert_eq!(
            decide(&market, &portfolio(), &EngineParams::default(), at(1)),
            Decision::Idle(Idle::Refused(QuoteSkip::NoRewardProgramme))
        );
    }

    #[test]
    fn a_group_mark_does_not_rescue_an_incentivised_market_with_an_unreadable_book() {
        // The subtler case, and the gate is right to refuse it. The reward band is
        // centred on the *venue's* midpoint, which comes from the same wide book --
        // so a trustworthy mark does not make the band's position knowable. Quoting
        // here would be guessing where the programme pays.
        let mut market = incentivised();
        (market.bids, market.asks) = book(dec!(0.023), dec!(0.705), dec!(500));
        market.group_mark = Some(dec!(0.40));

        assert_eq!(
            decide(&market, &portfolio(), &EngineParams::default(), at(1)),
            Decision::Idle(Idle::Refused(QuoteSkip::MidpointDiverged))
        );
    }

    #[test]
    fn the_black_band_cancels_everything_and_places_nothing() {
        let mut market = incentivised();
        market.live = vec![LiveQuote {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            market: MarketIndex(0),
            token: TokenId::new("yes"),
            outcome: Outcome::Yes,
            side: Side::Buy,
            price: Price::new(dec!(0.48), tick()).unwrap(),
            remaining: qty(dec!(50)),
            live_since: at(0),
        }];
        let portfolio = PortfolioState {
            band: Band::Black,
            ..portfolio()
        };

        let decision = decide(&market, &portfolio, &EngineParams::default(), at(100));
        let plan = plan_of(&decision);
        assert!(plan.places.is_empty(), "nothing is placed in Black");
        assert_eq!(plan.cancels.len(), 1);
        assert_eq!(
            plan.cancels[0].reason,
            pm_strategy::CancelReason::Risk,
            "a Black cancel is never budgeted"
        );
    }

    #[test]
    fn a_black_band_with_nothing_resting_is_idle_rather_than_an_empty_plan() {
        let portfolio = PortfolioState {
            band: Band::Black,
            ..portfolio()
        };
        assert_eq!(
            decide(&incentivised(), &portfolio, &EngineParams::default(), at(1)),
            Decision::Idle(Idle::BandHalted(Band::Black))
        );
    }

    #[test]
    fn below_the_capital_floor_new_risk_stops_but_reducing_it_does_not() {
        // The floor exists because holding matched sets to resolution drains free
        // collateral quietly. It must never trap us inside a position, so a market
        // where we are long still gets its risk-reducing leg.
        let mut market = incentivised();
        market.delta = dec!(200);
        let starved = PortfolioState {
            free_collateral: Usdc::exact(dec!(100)),
            ..portfolio()
        };

        let decision = decide(&market, &starved, &EngineParams::default(), at(1));
        let Decision::Act(outcome) = &decision else {
            panic!("expected a plan, got {decision:?}");
        };
        assert!(outcome.capital_constrained);

        // Being long YES, the NO bid is the risk-reducing leg and must survive.
        assert_eq!(outcome.plan.places.len(), 1, "{:?}", outcome.plan);
        assert_eq!(outcome.plan.places[0].quote.outcome, Outcome::No);
    }

    #[test]
    fn above_the_capital_floor_both_legs_are_posted() {
        let mut market = incentivised();
        market.delta = dec!(200);
        let decision = decide(&market, &portfolio(), &EngineParams::default(), at(1));
        let Decision::Act(outcome) = &decision else {
            panic!("expected a plan, got {decision:?}");
        };
        assert!(!outcome.capital_constrained);
        assert_eq!(outcome.plan.places.len(), 2);
    }

    #[test]
    fn the_floor_is_measured_against_declared_capital_not_against_what_is_left() {
        // Measuring the floor against the current balance would make it unreachable:
        // the fraction of what remains is always the same fraction.
        let market = incentivised();
        let params = EngineParams::default();
        let just_above = PortfolioState {
            free_collateral: Usdc::exact(dec!(401)),
            ..portfolio()
        };
        let just_below = PortfolioState {
            free_collateral: Usdc::exact(dec!(399)),
            ..portfolio()
        };

        match decide(&market, &just_above, &params, at(1)) {
            Decision::Act(outcome) => {
                assert!(!outcome.capital_constrained, "401 of 1000 clears a 40% floor")
            }
            other => panic!("expected a plan above the floor, got {other:?}"),
        }

        // Below it, and flat, neither leg reduces risk -- so nothing is posted at all.
        // Reported as the floor rather than as `WouldAddRisk`, which would send an
        // operator to the risk band instead of to the capital that has stopped
        // circulating.
        assert_eq!(
            decide(&market, &just_below, &params, at(1)),
            Decision::Idle(Idle::CapitalFloor {
                free: Usdc::exact(dec!(399)),
                floor: Usdc::exact(dec!(400)),
            })
        );
    }

    #[test]
    fn our_own_contribution_is_weighted_and_cannot_drive_competition_negative() {
        // The unit trap: the band depth is distance-weighted, so subtracting a raw
        // share count over-subtracts and can take the competition below zero on a book
        // we are most of. Our 400 shares sitting one cent from the mid weigh
        // ((6.5-1)/6.5)^2 ~ 0.716, so the honest subtraction is ~286, not 400.
        let mut market = incentivised();
        let rewards = market.rewards.clone().unwrap();
        market.live = vec![LiveQuote {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            market: MarketIndex(0),
            token: TokenId::new("yes"),
            outcome: Outcome::Yes,
            side: Side::Buy,
            price: Price::new(dec!(0.49), tick()).unwrap(),
            remaining: qty(dec!(400)),
            live_since: at(0),
        }];

        let ours = market.our_scored_depth(dec!(0.50), &rewards);
        let whole = band_depth_weighted(&market.bids, &market.asks, dec!(0.50), &rewards);
        assert!(ours < dec!(400), "weighted, not raw: {ours}");
        assert!(ours > Decimal::ZERO);
        assert!(
            ours <= whole,
            "our own contribution cannot exceed the book that contains it"
        );
    }

    #[test]
    fn a_no_bid_is_weighted_by_its_distance_in_yes_space() {
        // A NO bid at 0.44 is a YES ask at 0.56 -- six cents above the midpoint, not
        // six below it. Skipping the conversion weights half our orders by the
        // reflection of their true distance, which on an asymmetric mark is simply a
        // different number.
        let mut market = incentivised();
        let rewards = market.rewards.clone().unwrap();
        let no_bid = |price: Decimal| LiveQuote {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            market: MarketIndex(0),
            token: TokenId::new("no"),
            outcome: Outcome::No,
            side: Side::Buy,
            price: Price::new(price, tick()).unwrap(),
            remaining: qty(dec!(100)),
            live_since: at(0),
        };

        // Against a mark of 0.53, the YES-space price 0.56 is 3c away; read naively as
        // 0.44 it would look 9c away and score zero against a 6.5c band.
        market.live = vec![no_bid(dec!(0.44))];
        let scored = market.our_scored_depth(dec!(0.53), &rewards);
        assert!(
            scored > Decimal::ZERO,
            "a NO bid three cents from the mark must score: {scored}"
        );
        assert_eq!(
            scored,
            level_weight(dec!(0.03), rewards.max_spread) * dec!(100)
        );
    }

    #[test]
    fn our_own_resting_size_is_not_counted_as_our_competition() {
        // Counting ourselves against ourselves understates the share, silently, and in
        // the direction that makes every market we are already in look worse.
        let mut market = incentivised();
        market.live = vec![LiveQuote {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            market: MarketIndex(0),
            token: TokenId::new("yes"),
            outcome: Outcome::Yes,
            side: Side::Buy,
            price: Price::new(dec!(0.49), tick()).unwrap(),
            remaining: qty(dec!(400)),
            live_since: at(0),
        }];

        // The book carries 500 a side; 400 of the bid is ours. Whatever the engine
        // decides, it must not treat that 400 as somebody else's.
        let decision = decide(&market, &portfolio(), &EngineParams::default(), at(100));
        assert!(
            matches!(decision, Decision::Act(_)),
            "a market we already dominate must still be quotable: {decision:?}"
        );
    }

    #[test]
    fn a_market_with_no_reward_programme_is_refused_outright() {
        // The objective has no spread-capture term, so an unincentivised market is all
        // adverse selection and no income. Found live: a programme lapsed mid-session
        // and the engine carried on quoting the market on its default spread.
        assert_eq!(
            decide(&market(), &portfolio(), &EngineParams::default(), at(1)),
            Decision::Idle(Idle::Refused(QuoteSkip::NoRewardProgramme))
        );
    }

    #[test]
    fn a_lapsed_programme_takes_down_what_is_already_resting() {
        // The dangerous half: refusing to quote while leaving orders in the book is the
        // worst of both, and a programme ending is exactly when that happens.
        let mut market = market();
        market.live = vec![LiveQuote {
            cloid: ClientOrderId { process_nonce: 1, counter: 1 },
            market: MarketIndex(0),
            token: TokenId::new("yes"),
            outcome: Outcome::Yes,
            side: Side::Buy,
            price: Price::new(dec!(0.48), tick()).unwrap(),
            remaining: qty(dec!(50)),
            live_since: at(0),
        }];
        let decision = decide(&market, &portfolio(), &EngineParams::default(), at(100));
        let plan = plan_of(&decision);
        assert!(plan.places.is_empty());
        assert_eq!(plan.cancels.len(), 1);
    }

    #[test]
    fn a_correct_book_produces_no_actions_at_all() {
        // By frequency the most important case: most ticks must do nothing. An engine
        // that rewrites its quotes every cycle burns churn budget and queue position
        // for nothing.
        let market = incentivised();
        let params = EngineParams::default();
        let first = decide(&market, &portfolio(), &params, at(1));
        let placed: Vec<LiveQuote> = plan_of(&first)
            .places
            .iter()
            .enumerate()
            .map(|(index, action)| LiveQuote {
                cloid: ClientOrderId {
                    process_nonce: 1,
                    counter: index as u64,
                },
                market: action.quote.market,
                token: action.quote.token.clone(),
                outcome: action.quote.outcome,
                side: action.quote.side,
                price: action.quote.price,
                remaining: action.quote.size,
                live_since: at(1),
            })
            .collect();

        let settled = MarketState {
            live: placed,
            ..market
        };
        assert_eq!(
            decide(&settled, &portfolio(), &params, at(100)),
            Decision::Idle(Idle::AlreadyCorrect)
        );
    }

    #[test]
    fn a_refused_market_still_takes_down_what_is_already_resting() {
        // Refusing to quote and leaving orders in the book is the worst of both: no
        // income and full exposure.
        let mut market = incentivised();
        (market.bids, market.asks) = book(dec!(0.023), dec!(0.705), dec!(500));
        market.group_mark = Some(dec!(0.40));
        // A 20-share quote against a 50-share programme minimum: refused outright.
        market.live = vec![LiveQuote {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            market: MarketIndex(0),
            token: TokenId::new("yes"),
            outcome: Outcome::Yes,
            side: Side::Buy,
            price: Price::new(dec!(0.38), tick()).unwrap(),
            remaining: qty(dec!(50)),
            live_since: at(0),
        }];
        let params = EngineParams {
            max_quote_size: qty(dec!(20)),
            ..EngineParams::default()
        };

        let decision = decide(&market, &portfolio(), &params, at(100));
        let plan = plan_of(&decision);
        assert!(plan.places.is_empty(), "nothing new is posted");
        assert_eq!(plan.cancels.len(), 1, "and the stale order comes down");
    }

    #[test]
    fn the_band_widens_the_quote_as_it_escalates() {
        // Every step above Green is unwinding, and a wider quote is hit less often.
        let market = incentivised();
        let params = EngineParams::default();
        let mut previous: Option<Decimal> = None;
        for band in [Band::Green, Band::Amber, Band::Orange, Band::Red] {
            let portfolio = PortfolioState { band, ..portfolio() };
            let decision = decide(&market, &portfolio, &params, at(1));
            let Decision::Act(outcome) = decision else {
                continue;
            };
            let Some(yes) = outcome
                .plan
                .places
                .iter()
                .find(|action| action.quote.outcome == Outcome::Yes)
            else {
                continue;
            };
            let half_spread = outcome.fair_value - yes.quote.price.get();
            if let Some(previous) = previous {
                assert!(
                    half_spread >= previous,
                    "{band:?} quoted tighter than the band below it: {half_spread} < {previous}"
                );
            }
            previous = Some(half_spread);
        }
        assert!(previous.is_some(), "at least one band must have quoted");
    }

    #[test]
    fn a_quiet_balanced_market_exerts_no_pressure_at_all() {
        // Neutral must be exactly one, or every market takes a silent haircut from a
        // signal that is saying nothing.
        let params = EngineParams::default();
        assert_eq!(adverse_pressure(&incentivised(), &params), Decimal::ONE);
    }

    #[test]
    fn one_sided_flow_raises_pressure_whichever_way_it_points() {
        // The inversion that matters: a fill is the cost, and we are filled on one leg
        // and not the other whether the pressure is buying or selling.
        let params = EngineParams::default();
        let buying = MarketState {
            flow: dec!(0.8),
            ..incentivised()
        };
        let selling = MarketState {
            flow: dec!(-0.8),
            ..incentivised()
        };
        assert_eq!(
            adverse_pressure(&buying, &params),
            adverse_pressure(&selling, &params)
        );
        assert!(adverse_pressure(&buying, &params) > Decimal::ONE);
    }

    #[test]
    fn a_deep_queue_shelters_us_and_the_front_of_the_queue_does_not() {
        // For a reward farmer the usual intuition inverts: being behind a thick queue
        // is the comfortable place, because the reward is identical either way and the
        // fill is the cost.
        let params = EngineParams::default();
        let sheltered = MarketState {
            recent_volume: dec!(100),
            queue_ahead: Some(dec!(10_000)),
            ..incentivised()
        };
        let exposed = MarketState {
            recent_volume: dec!(100),
            queue_ahead: Some(dec!(10)),
            ..incentivised()
        };

        assert!(adverse_pressure(&sheltered, &params) < adverse_pressure(&exposed, &params));
        assert!(
            adverse_pressure(&sheltered, &params) < dec!(1.05),
            "a queue a hundred times the recent volume is shelter"
        );
    }

    #[test]
    fn the_queue_term_is_bounded_however_exposed_we_look() {
        // The estimate rests on cancel attribution, which is ambiguous by construction.
        // An unbounded term would let an inference we cannot verify shut the strategy
        // down on its own.
        let params = EngineParams::default();
        let desperate = MarketState {
            recent_volume: dec!(1_000_000),
            queue_ahead: Some(Decimal::ONE),
            flow: Decimal::ONE,
            ..incentivised()
        };
        let ceiling = Decimal::ONE + params.flow_pressure_weight + params.max_queue_pressure;
        assert_eq!(adverse_pressure(&desperate, &params), ceiling);
    }

    #[test]
    fn with_nothing_resting_the_queue_says_nothing_rather_than_zero() {
        // No orders means no queue to reason about. Treating that as "queue_ahead = 0"
        // would read as being at the front and max out the pressure on an empty book.
        let params = EngineParams::default();
        let flat = MarketState {
            recent_volume: dec!(1000),
            queue_ahead: None,
            ..incentivised()
        };
        assert_eq!(adverse_pressure(&flat, &params), Decimal::ONE);
    }

    #[test]
    fn enough_pressure_stops_us_quoting_rather_than_merely_widening() {
        // End to end: the agreed posture, through `decide` rather than through the
        // solver directly. A measured curve is required, because an unmeasured one
        // short-circuits to the band edge by design.
        let params = EngineParams {
            quote: QuoteParams {
                fills: pm_strategy::FillCurve::measured(dec!(2)),
                adverse_cost: dec!(20),
                // A real hurdle, so the band edge is not profitable by default and
                // refusal is reachable at all.
                capital_hurdle_per_day: dec!(0.05),
                ..QuoteParams::default()
            },
            ..EngineParams::default()
        };
        let calm = incentivised();
        assert!(
            matches!(decide(&calm, &portfolio(), &params, at(1)), Decision::Act(_)),
            "a calm market must still be quotable"
        );

        let hostile = MarketState {
            flow: Decimal::ONE,
            recent_volume: dec!(100_000),
            queue_ahead: Some(Decimal::ONE),
            ..incentivised()
        };
        assert_eq!(
            decide(&hostile, &portfolio(), &params, at(1)),
            Decision::Idle(Idle::Refused(QuoteSkip::OutsideRewardBand)),
            "under enough adverse pressure the objective should refuse the market"
        );
    }

    #[test]
    fn on_chain_merges_are_off_by_default_for_this_version() {
        // Sets are held to resolution; Polymarket's own auto-redeem collects them.
        assert!(!EngineParams::default().allow_onchain);
    }
}
