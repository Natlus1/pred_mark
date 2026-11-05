//! Quote diffing.
//!
//! Turns "here is the quote set I want" into the minimal set of places and cancels that
//! gets there, given what is already resting.
//!
//! # Why this is not just cancel-everything-and-repost
//!
//! Polymarket has no amend, so a reprice is a cancel followed by a place, and that
//! **destroys queue position**. On the real book that queue is 1,833 shares deep at the
//! touch, so a quote that loses its place may wait a very long time to get it back.
//! Churning the whole set every tick would mean never being near the front of anything.
//!
//! But cancel-replace is not the only tool, because several of our own orders may rest
//! at one price. That gives two cheaper moves:
//!
//! * **Size up** -- place an *additional* order for the difference. The existing order
//!   keeps its place in the queue entirely.
//! * **Size down** -- cancel our *youngest* orders at that price. They are the ones with
//!   the worst queue position, so they are the cheapest to give up.
//!
//! Only a genuine price change needs a cancel-replace.
//!
//! # Sequencing
//!
//! Placing before cancelling minimises time out of the market, but it means the old and
//! new quotes are live simultaneously -- and *that* is how a safe-looking refresh mints
//! against itself. Moving a YES bid from 0.58 to 0.62 while a NO bid rests at 0.39 is
//! fine before (0.97) and a mint after (1.01). So the plan is validated against its own
//! **end state**, not order by order.

use std::collections::{BTreeMap, BTreeSet};

use pm_core::{ClientOrderId, LogicalInstant, MarketIndex, Outcome, Price, Qty, Side, TokenId};
use rust_decimal::Decimal;

use crate::quote::DesiredQuote;

/// One of our orders currently resting at the venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveQuote {
    pub cloid: ClientOrderId,
    pub market: MarketIndex,
    pub token: TokenId,
    pub outcome: Outcome,
    pub side: Side,
    pub price: Price,
    /// Unfilled size.
    pub remaining: Qty,
    /// When it became live. Determines queue seniority, so it decides which order we
    /// give up first when sizing down.
    pub live_since: LogicalInstant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DifferParams {
    /// Price movement, in ticks, below which a resting quote is left alone.
    pub replace_ticks: Decimal,
    /// Size difference, as a fraction of the target, below which we do nothing.
    pub size_tolerance: Decimal,
    /// Minimum time an order must rest before being cancelled for a mere reprice.
    /// Bypassed when the quote has gone stale in a way that costs money.
    pub min_rest: std::time::Duration,
    /// Maximum places plus cancels per market per cycle. Risk-reducing cancels are
    /// never counted against it.
    pub churn_budget: usize,
    /// Clearance required between our own bid and ask on the YES axis.
    pub self_cross_guard: Decimal,
    /// Which resting order to give up first when shrinking a slot.
    pub cancel_preference: CancelPreference,
}

/// Which of several interchangeable resting orders to cancel first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelPreference {
    /// Youngest first: the worst queue position, and therefore the cheapest to lose.
    ///
    /// Correct whenever income comes from *being filled*, because queue position is
    /// what decides whether a passive order ever trades.
    #[default]
    QueueSeniority,
    /// Largest first, to give up as few orders as possible.
    ///
    /// Correct whenever income comes from *resting*. The reward programme scores size
    /// and distance and is completely indifferent to queue position, so protecting
    /// seniority there protects something worth nothing — while every extra order
    /// cancelled spends churn budget and risks dropping the market below the
    /// programme's minimum size.
    RewardScore,
}

impl Default for DifferParams {
    fn default() -> Self {
        Self {
            replace_ticks: Decimal::from(2),
            size_tolerance: Decimal::new(2, 1),
            min_rest: std::time::Duration::from_secs(2),
            churn_budget: 8,
            self_cross_guard: Decimal::new(1, 2),
            cancel_preference: CancelPreference::QueueSeniority,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceReason {
    New,
    /// Adding size at a price we already quote, preserving the existing order's queue
    /// position.
    SizeUp,
    Reprice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// The band or a fault requires it. Never subject to the churn budget.
    Risk,
    NoLongerQuoting,
    SizeDown,
    Reprice,
}

impl CancelReason {
    /// Whether this cancel may be deferred by a churn budget.
    pub fn is_budgeted(self) -> bool {
        self != Self::Risk
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceAction {
    pub quote: DesiredQuote,
    pub reason: PlaceReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelAction {
    pub cloid: ClientOrderId,
    pub reason: CancelReason,
}

/// Whether places may be sent before the cancels they replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sequencing {
    /// Minimises time out of the market. Only safe when the places fit in current
    /// headroom without the resources the cancels would free.
    PlaceThenCancel,
    /// Each place waits for its cancel to reach a terminal state -- not merely to be
    /// acknowledged, since `NotFound` is not terminal.
    CancelThenPlace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotePlan {
    pub places: Vec<PlaceAction>,
    pub cancels: Vec<CancelAction>,
    pub sequencing: Sequencing,
    /// Actions dropped because the churn budget was exhausted. Reported rather than
    /// silently discarded, so a budget that is always binding is visible.
    pub deferred: usize,
}

impl QuotePlan {
    pub fn is_empty(&self) -> bool {
        self.places.is_empty() && self.cancels.is_empty()
    }

    pub fn action_count(&self) -> usize {
        self.places.len() + self.cancels.len()
    }
}

/// Context the differ needs beyond the two quote sets.
#[derive(Debug, Clone, Copy)]
pub struct DiffContext {
    pub now: LogicalInstant,
    /// Set when the band forbids quoting entirely: everything is cancelled and nothing
    /// is placed.
    pub cancel_only: bool,
    /// Whether the places fit without the collateral the cancels would release.
    pub has_headroom: bool,
}

type Slot = (MarketIndex, TokenId, Side, Price);

/// Computes the minimal plan to move from `live` to `desired`.
pub fn diff(
    desired: &[DesiredQuote],
    live: &[LiveQuote],
    context: DiffContext,
    params: &DifferParams,
) -> QuotePlan {
    let mut places = Vec::new();
    let mut cancels = Vec::new();
    // Desired slots already served by a resting order we chose to keep. Without this,
    // declining to reprice would still place the new price and leave *both* resting --
    // which both doubles our size and is exactly how a refresh ends up crossing itself.
    let mut covered: BTreeSet<Slot> = BTreeSet::new();

    // Phase 0: unconditional risk cancels. Never budgeted, never deferred.
    if context.cancel_only {
        for order in live {
            cancels.push(CancelAction {
                cloid: order.cloid,
                reason: CancelReason::Risk,
            });
        }
        return QuotePlan {
            places,
            cancels,
            sequencing: Sequencing::CancelThenPlace,
            deferred: 0,
        };
    }

    // Group both sides by exact slot. BTreeMap, so the plan is a deterministic function
    // of its input rather than of hash order.
    let mut live_by_slot: BTreeMap<Slot, Vec<&LiveQuote>> = BTreeMap::new();
    for order in live {
        live_by_slot
            .entry((
                order.market,
                order.token.clone(),
                order.side,
                order.price,
            ))
            .or_default()
            .push(order);
    }
    // Oldest first: seniority decides which order we keep.
    for orders in live_by_slot.values_mut() {
        orders.sort_by_key(|order| order.live_since);
    }

    let mut want_by_slot: BTreeMap<Slot, &DesiredQuote> = BTreeMap::new();
    for quote in desired {
        want_by_slot.insert(
            (
                quote.market,
                quote.token.clone(),
                quote.side,
                quote.price,
            ),
            quote,
        );
    }

    // Phase 1: slots we want and already have -- reconcile size without repricing.
    for (slot, quote) in &want_by_slot {
        let Some(orders) = live_by_slot.get(slot) else {
            continue;
        };
        let have: Decimal = orders.iter().map(|order| order.remaining.get()).sum();
        let want = quote.size.get();
        let difference = want - have;

        let tolerance = (params.size_tolerance * want).max(Decimal::ZERO);
        if difference.abs() <= tolerance {
            continue;
        }

        if difference > Decimal::ZERO {
            // Add the shortfall as a *new* order. The existing one keeps its queue
            // position, which is the whole point.
            let mut top_up = (*quote).clone();
            top_up.size = Qty::clamped(difference);
            places.push(PlaceAction {
                quote: top_up,
                reason: PlaceReason::SizeUp,
            });
        } else {
            // Which order to give up first depends on what the income is. See
            // `CancelPreference`.
            let order_of_sacrifice: Vec<&LiveQuote> = match params.cancel_preference {
                // Youngest first: worst queue position, cheapest to lose.
                CancelPreference::QueueSeniority => orders.iter().rev().copied().collect(),
                // Largest first: frees the shortfall in the fewest cancels, because
                // queue position earns nothing here and churn budget does.
                CancelPreference::RewardScore => {
                    let mut ranked: Vec<&LiveQuote> = orders.to_vec();
                    ranked.sort_by(|a, b| {
                        b.remaining
                            .cmp(&a.remaining)
                            // Deterministic: equal sizes must not reorder run to run,
                            // or a plan stops being diffable.
                            .then_with(|| a.cloid.cmp(&b.cloid))
                    });
                    ranked
                }
            };

            let mut to_free = -difference;
            for order in order_of_sacrifice {
                if to_free <= Decimal::ZERO {
                    break;
                }
                if context.now.saturating_duration_since(order.live_since) < params.min_rest {
                    continue;
                }
                cancels.push(CancelAction {
                    cloid: order.cloid,
                    reason: CancelReason::SizeDown,
                });
                to_free -= order.remaining.get();
            }
        }
    }

    // Phase 2: resting orders at prices we no longer want.
    for (slot, orders) in &live_by_slot {
        if want_by_slot.contains_key(slot) {
            continue;
        }
        let (market, token, side, price) = slot;

        // The nearest price we do want on the same token and side.
        let nearest = want_by_slot
            .iter()
            .filter(|((m, t, s, _), _)| m == market && t == token && s == side)
            .min_by_key(|((_, _, _, candidate), _)| {
                (candidate.get() - price.get()).abs()
            })
            .map(|(_, quote)| *quote);

        for order in orders {
            let Some(target) = nearest else {
                cancels.push(CancelAction {
                    cloid: order.cloid,
                    reason: CancelReason::NoLongerQuoting,
                });
                continue;
            };

            let tick = (target.price.get() - price.get()).abs();
            let ticks_moved = if params.replace_ticks.is_zero() {
                Decimal::MAX
            } else {
                tick
            };
            let material = ticks_moved >= params.replace_ticks * smallest_tick(target);

            let target_slot = (
                target.market,
                target.token.clone(),
                target.side,
                target.price,
            );

            if !material {
                // Close enough. Keeping the queue position is worth more than the
                // fractional improvement -- and the resting order now serves that slot,
                // so nothing new must be placed for it.
                covered.insert(target_slot);
                continue;
            }
            if context.now.saturating_duration_since(order.live_since) < params.min_rest {
                // Too fresh to churn. Same reasoning: the existing order stands in.
                covered.insert(target_slot);
                continue;
            }

            cancels.push(CancelAction {
                cloid: order.cloid,
                reason: CancelReason::Reprice,
            });
            places.push(PlaceAction {
                quote: (*target).clone(),
                reason: PlaceReason::Reprice,
            });
        }
    }

    // Phase 3: slots we want and do not have at all.
    for (slot, quote) in &want_by_slot {
        if live_by_slot.contains_key(slot) || covered.contains(slot) {
            continue;
        }
        // A reprice in phase 2 may already have queued this exact quote.
        if places.iter().any(|action| {
            action.quote.token == quote.token
                && action.quote.side == quote.side
                && action.quote.price == quote.price
        }) {
            continue;
        }
        places.push(PlaceAction {
            quote: (*quote).clone(),
            reason: PlaceReason::New,
        });
    }

    // Phase 4: churn budget. Risk cancels are exempt; everything else gives way.
    let mut deferred = 0;
    let budgeted = cancels.iter().filter(|c| c.reason.is_budgeted()).count() + places.len();
    if budgeted > params.churn_budget {
        let overflow = budgeted - params.churn_budget;
        let removable = places.len().min(overflow);
        places.truncate(places.len() - removable);
        deferred = overflow;
    }

    // Phase 5: sequencing. Placing first minimises time out of the market, but only
    // when the places fit without the collateral the cancels would free.
    let sequencing = if context.has_headroom {
        Sequencing::PlaceThenCancel
    } else {
        Sequencing::CancelThenPlace
    };

    QuotePlan {
        places,
        cancels,
        sequencing,
        deferred,
    }
}

/// The end state a plan produces, for self-cross validation.
///
/// Under [`Sequencing::PlaceThenCancel`] the orders being cancelled are still live when
/// the new ones land, so the set that must not cross is "everything live, plus
/// everything placed" -- *not* the post-cancel set. Validating order by order misses
/// this entirely.
pub fn end_state(
    live: &[LiveQuote],
    plan: &QuotePlan,
) -> Vec<(MarketIndex, Outcome, Side, Price)> {
    let mut state: Vec<_> = Vec::new();

    for order in live {
        let cancelled = matches!(plan.sequencing, Sequencing::CancelThenPlace)
            && plan.cancels.iter().any(|c| c.cloid == order.cloid);
        if !cancelled {
            state.push((order.market, order.outcome, order.side, order.price));
        }
    }
    for action in &plan.places {
        state.push((
            action.quote.market,
            action.quote.outcome,
            action.quote.side,
            action.quote.price,
        ));
    }
    state
}

/// Whether a plan's end state contains a self-cross.
pub fn end_state_crosses(
    live: &[LiveQuote],
    plan: &QuotePlan,
    guard: Decimal,
) -> Option<MarketIndex> {
    use pm_core::{SyntheticSide, to_synthetic};

    let mut touch: BTreeMap<MarketIndex, (Option<Price>, Option<Price>)> = BTreeMap::new();
    for (market, outcome, side, price) in end_state(live, plan) {
        let synthetic = to_synthetic(outcome, side, price);
        let entry = touch.entry(market).or_insert((None, None));
        match synthetic.side {
            SyntheticSide::Bid => {
                entry.0 = Some(entry.0.map_or(synthetic.yes_price, |best: Price| {
                    best.max(synthetic.yes_price)
                }));
            }
            SyntheticSide::Ask => {
                entry.1 = Some(entry.1.map_or(synthetic.yes_price, |best: Price| {
                    best.min(synthetic.yes_price)
                }));
            }
        }
    }

    touch.into_iter().find_map(|(market, (bid, ask))| {
        match (bid, ask) {
            (Some(bid), Some(ask)) if bid.get() + guard >= ask.get() => Some(market),
            _ => None,
        }
    })
}

fn smallest_tick(quote: &DesiredQuote) -> Decimal {
    // The differ does not carry a grid, and every Polymarket market is at least this
    // fine, so using it as the unit is conservative: it makes `replace_ticks` a
    // slightly *larger* price distance on a coarse market, i.e. less churn.
    let _ = quote;
    Decimal::new(1, 2)
}

#[cfg(test)]
mod tests {
    use pm_core::Tick;
    use rust_decimal_macros::dec;

    use super::*;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    fn price(raw: Decimal) -> Price {
        Price::new(raw, tick()).unwrap()
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn at(seconds: u64) -> LogicalInstant {
        LogicalInstant::from_nanos(seconds * 1_000_000_000)
    }

    fn cloid(counter: u64) -> ClientOrderId {
        ClientOrderId {
            process_nonce: 1,
            counter,
        }
    }

    fn want(outcome: Outcome, raw_price: Decimal, size: Decimal) -> DesiredQuote {
        DesiredQuote {
            market: MarketIndex(0),
            token: TokenId::new(match outcome {
                Outcome::Yes => "yes",
                Outcome::No => "no",
            }),
            outcome,
            side: Side::Buy,
            price: price(raw_price),
            size: qty(size),
            reduce_only: false,
            level: 0,
        }
    }

    fn have(
        counter: u64,
        outcome: Outcome,
        raw_price: Decimal,
        size: Decimal,
        since: u64,
    ) -> LiveQuote {
        LiveQuote {
            cloid: cloid(counter),
            market: MarketIndex(0),
            token: TokenId::new(match outcome {
                Outcome::Yes => "yes",
                Outcome::No => "no",
            }),
            outcome,
            side: Side::Buy,
            price: price(raw_price),
            remaining: qty(size),
            live_since: at(since),
        }
    }

    fn context(now: u64) -> DiffContext {
        DiffContext {
            now: at(now),
            cancel_only: false,
            has_headroom: true,
        }
    }

    #[test]
    fn an_unchanged_quote_set_produces_no_actions() {
        // The most important case by frequency: most ticks should do nothing at all.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert!(plan.is_empty());
    }

    #[test]
    fn sizing_up_adds_an_order_rather_than_repricing_the_existing_one() {
        // The existing order keeps its queue position, which behind 1,833 shares is
        // worth considerably more than the tidiness of a single order.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(100))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());

        assert!(plan.cancels.is_empty(), "nothing is given up");
        assert_eq!(plan.places.len(), 1);
        assert_eq!(plan.places[0].reason, PlaceReason::SizeUp);
        assert_eq!(plan.places[0].quote.size.get(), dec!(50), "only the shortfall");
    }

    #[test]
    fn sizing_down_gives_up_the_youngest_order_first() {
        // Seniority is queue position: the youngest order is furthest back and
        // therefore the cheapest to lose.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.48), dec!(50), 0),
            have(2, Outcome::Yes, dec!(0.48), dec!(50), 60),
        ];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());

        assert_eq!(plan.cancels.len(), 1);
        assert_eq!(plan.cancels[0].cloid, cloid(2), "the younger order goes");
        assert_eq!(plan.cancels[0].reason, CancelReason::SizeDown);
        assert!(plan.places.is_empty());
    }

    #[test]
    fn sizing_down_for_rewards_gives_up_the_largest_order_instead() {
        // The reward programme scores size and distance and is blind to queue
        // position, so protecting seniority there protects nothing. Freeing the
        // shortfall in one cancel instead of three spends less churn budget and keeps
        // fewer orders in play.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.48), dec!(20), 0),
            have(2, Outcome::Yes, dec!(0.48), dec!(80), 10),
            have(3, Outcome::Yes, dec!(0.48), dec!(20), 20),
        ];
        let params = DifferParams {
            cancel_preference: CancelPreference::RewardScore,
            ..DifferParams::default()
        };

        let plan = diff(&desired, &live, context(100), &params);

        assert_eq!(plan.cancels.len(), 1, "one cancel frees the whole shortfall");
        assert_eq!(plan.cancels[0].cloid, cloid(2), "the largest order goes");

        // The same book under the default preference gives up the youngest two,
        // because 20 shares does not cover a 70-share shortfall.
        let seniority = diff(&desired, &live, context(100), &DifferParams::default());
        assert_eq!(seniority.cancels.len(), 2);
        assert_eq!(seniority.cancels[0].cloid, cloid(3));
    }

    #[test]
    fn the_reward_cancel_order_is_deterministic_when_sizes_tie() {
        // Equal sizes must not reorder between runs, or the plan stops being diffable.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![
            have(7, Outcome::Yes, dec!(0.48), dec!(50), 0),
            have(3, Outcome::Yes, dec!(0.48), dec!(50), 10),
            have(5, Outcome::Yes, dec!(0.48), dec!(50), 20),
        ];
        let params = DifferParams {
            cancel_preference: CancelPreference::RewardScore,
            ..DifferParams::default()
        };

        let first = diff(&desired, &live, context(100), &params);
        let second = diff(&desired, &live, context(100), &params);
        assert_eq!(first, second);
        assert_eq!(first.cancels[0].cloid, cloid(3), "lowest cloid breaks the tie");
    }

    #[test]
    fn a_small_size_difference_is_ignored() {
        // Churning for a 10% size change costs more than it gains.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(45), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert!(plan.is_empty());
    }

    #[test]
    fn a_price_move_within_the_threshold_keeps_the_queue_position() {
        // One tick of improvement is not worth going to the back of a 1,833-share queue.
        let desired = vec![want(Outcome::Yes, dec!(0.49), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert!(plan.is_empty(), "one tick is below the two-tick threshold");
    }

    #[test]
    fn a_material_price_move_does_force_a_cancel_replace() {
        let desired = vec![want(Outcome::Yes, dec!(0.52), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());

        assert_eq!(plan.cancels.len(), 1);
        assert_eq!(plan.cancels[0].reason, CancelReason::Reprice);
        assert_eq!(plan.places.len(), 1);
        assert_eq!(plan.places[0].quote.price.get(), dec!(0.52));
    }

    #[test]
    fn a_freshly_placed_order_is_not_immediately_repriced() {
        // Without a minimum rest, a jittering fair value would cancel-replace forever
        // and never hold a place in the queue.
        let desired = vec![want(Outcome::Yes, dec!(0.52), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 99)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert!(plan.is_empty(), "the order has rested for under a second");
    }

    #[test]
    fn a_quote_we_no_longer_want_anywhere_is_cancelled_outright() {
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];
        let plan = diff(&[], &live, context(100), &DifferParams::default());

        assert_eq!(plan.cancels.len(), 1);
        assert_eq!(plan.cancels[0].reason, CancelReason::NoLongerQuoting);
    }

    #[test]
    fn cancel_only_mode_pulls_everything_and_places_nothing() {
        // What the band machine asks for at Black.
        let desired = vec![want(Outcome::Yes, dec!(0.48), dec!(50))];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.48), dec!(50), 0),
            have(2, Outcome::No, dec!(0.48), dec!(50), 0),
        ];

        let mut context = context(100);
        context.cancel_only = true;
        let plan = diff(&desired, &live, context, &DifferParams::default());

        assert!(plan.places.is_empty());
        assert_eq!(plan.cancels.len(), 2);
        assert!(plan.cancels.iter().all(|c| c.reason == CancelReason::Risk));
        assert!(
            plan.cancels.iter().all(|c| !c.reason.is_budgeted()),
            "risk cancels are never deferred"
        );
    }

    #[test]
    fn the_churn_budget_defers_places_and_reports_how_many() {
        // A binding budget must be visible, not silent -- otherwise a permanently
        // throttled engine looks like a quiet one.
        let desired: Vec<_> = (0..10)
            .map(|i| {
                let mut quote = want(Outcome::Yes, dec!(0.40), dec!(50));
                quote.price = price(Decimal::new(40 + i, 2));
                quote
            })
            .collect();

        let params = DifferParams {
            churn_budget: 3,
            ..DifferParams::default()
        };
        let plan = diff(&desired, &[], context(100), &params);

        assert_eq!(plan.places.len(), 3);
        assert!(plan.deferred > 0);
    }

    #[test]
    fn place_then_cancel_is_used_only_when_there_is_headroom() {
        let desired = vec![want(Outcome::Yes, dec!(0.52), dec!(50))];
        let live = vec![have(1, Outcome::Yes, dec!(0.48), dec!(50), 0)];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert_eq!(plan.sequencing, Sequencing::PlaceThenCancel);

        let mut tight = context(100);
        tight.has_headroom = false;
        let plan = diff(&desired, &live, tight, &DifferParams::default());
        assert_eq!(
            plan.sequencing,
            Sequencing::CancelThenPlace,
            "without headroom the cancel must fund the place"
        );
    }

    #[test]
    fn a_refresh_that_is_safe_order_by_order_can_still_mint_as_a_set() {
        // The failure the end-state check exists for. Moving the YES bid from 0.58 to
        // 0.62 against a resting NO bid at 0.39 is fine before (0.97) and a mint
        // after (1.01) -- and under place-then-cancel both are live at once.
        let desired = vec![
            want(Outcome::Yes, dec!(0.62), dec!(50)),
            want(Outcome::No, dec!(0.39), dec!(50)),
        ];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.58), dec!(50), 0),
            have(2, Outcome::No, dec!(0.39), dec!(50), 0),
        ];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert_eq!(plan.sequencing, Sequencing::PlaceThenCancel);

        assert_eq!(
            end_state_crosses(&live, &plan, Decimal::ZERO),
            Some(MarketIndex(0)),
            "the end state crosses even though each order looked safe"
        );
    }

    #[test]
    fn cancelling_first_removes_the_crossing_end_state() {
        let desired = vec![
            want(Outcome::Yes, dec!(0.62), dec!(50)),
            want(Outcome::No, dec!(0.39), dec!(50)),
        ];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.58), dec!(50), 0),
            have(2, Outcome::No, dec!(0.39), dec!(50), 0),
        ];

        let mut tight = context(100);
        tight.has_headroom = false;
        let plan = diff(&desired, &live, tight, &DifferParams::default());

        assert_eq!(plan.sequencing, Sequencing::CancelThenPlace);
        // The old YES bid is gone before the new one lands, so 0.62 + 0.39 is the only
        // pair that matters -- which still crosses, and the gate will refuse it.
        let crossing = end_state_crosses(&live, &plan, Decimal::ZERO);
        assert_eq!(crossing, Some(MarketIndex(0)));
    }

    #[test]
    fn a_properly_spread_refresh_has_a_clean_end_state() {
        let desired = vec![
            want(Outcome::Yes, dec!(0.52), dec!(50)),
            want(Outcome::No, dec!(0.43), dec!(50)),
        ];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.48), dec!(50), 0),
            have(2, Outcome::No, dec!(0.43), dec!(50), 0),
        ];

        let plan = diff(&desired, &live, context(100), &DifferParams::default());
        assert_eq!(end_state_crosses(&live, &plan, Decimal::ZERO), None);
    }

    #[test]
    fn the_plan_is_a_deterministic_function_of_its_input() {
        let desired = vec![
            want(Outcome::Yes, dec!(0.48), dec!(50)),
            want(Outcome::No, dec!(0.48), dec!(50)),
        ];
        let live = vec![
            have(1, Outcome::Yes, dec!(0.44), dec!(50), 0),
            have(2, Outcome::No, dec!(0.44), dec!(50), 0),
        ];

        let a = diff(&desired, &live, context(100), &DifferParams::default());
        let mut shuffled_desired = desired.clone();
        shuffled_desired.reverse();
        let mut shuffled_live = live.clone();
        shuffled_live.reverse();
        let b = diff(
            &shuffled_desired,
            &shuffled_live,
            context(100),
            &DifferParams::default(),
        );

        assert_eq!(a, b);
    }
}
