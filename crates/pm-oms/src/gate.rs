//! The pre-trade gate.
//!
//! One pure function standing between a strategy's intent and a signed order. It has
//! no I/O and no awaits, which is not a stylistic choice: the gate's verdict and the
//! ledger's `acquire` must happen under a single `&mut` borrow with nothing suspending
//! in between, or two orders could both observe the same free inventory and both be
//! approved.
//!
//! # Check order
//!
//! Cheapest and most certain first, so a rejection names the real root cause rather
//! than whichever check happened to run first:
//!
//! 1. global state -- kill switch, feed health, market status, clock trust;
//! 2. pure validation -- price bounds, tick, size, minimum notional;
//! 3. self-cross, including the mint and merge cases;
//! 4. caps -- per market and global;
//! 5. resource headroom, last, because it changes most often.

use pm_core::{
    ClientOrderId, ConditionId, Grid, Outcome, Price, Qty, Rounding, Side, TokenId, Usdc,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{Amount, LedgerError, ReservationLedger, Resource},
    selfcross::{Conflict, SelfCrossBook},
};

/// A strategy's request to place an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceIntent {
    pub cloid: ClientOrderId,
    pub condition: ConditionId,
    pub token: TokenId,
    pub outcome: Outcome,
    pub side: Side,
    pub price: Price,
    pub size: Qty,
}

impl PlaceIntent {
    /// Collateral a BUY must lock, rounded against us.
    pub fn notional(&self) -> Usdc {
        self.price.notional(self.size, Rounding::AgainstUs)
    }

    /// The resource this order draws on. A BUY locks USDC; a SELL locks shares.
    pub fn resource(&self) -> Resource {
        match self.side {
            Side::Buy => Resource::Collateral,
            Side::Sell => Resource::Inventory(self.token.clone()),
        }
    }

    pub fn amount(&self) -> Amount {
        match self.side {
            Side::Buy => Amount::Collateral(self.notional()),
            Side::Sell => Amount::Shares(self.size),
        }
    }
}

/// Everything the gate reads. Borrowed, never owned, so the caller keeps the `&mut`.
pub struct GateContext<'a> {
    pub ledger: &'a ReservationLedger,
    pub selfcross: &'a SelfCrossBook,
    pub grid: Grid,
    pub limits: Limits,
    pub market: MarketStatus,
    pub feeds: FeedHealth,
    /// Resting notional we already have in this market.
    pub market_notional: Usdc,
    /// Resting notional across everything.
    pub global_notional: Usdc,
    pub open_orders_in_market: usize,
    /// Clock skew estimate, milliseconds. Large or untrusted values stop quoting.
    pub clock_skew_ms: i64,
    pub clock_skew_established: bool,
    pub kill_switch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub per_market_notional: Usdc,
    pub global_notional: Usdc,
    pub max_orders_per_market: usize,
    /// Minimum clearance required between our own bid and ask on the YES axis.
    /// At least one tick: equality crosses, and rounding can close a zero gap.
    pub self_cross_guard: Decimal,
    pub max_clock_skew_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketStatus {
    pub accepting_orders: bool,
    pub resolving: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedHealth {
    pub market_data_usable: bool,
    pub user_channel_usable: bool,
}

/// Why an order was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateReject {
    KillSwitch,
    MarketNotAcceptingOrders,
    MarketResolving,
    FeedUnusable { which: &'static str },
    ClockUntrusted { skew_ms: i64, established: bool },
    PriceNotOnTick { price: Decimal, tick: Decimal },
    SizeBelowMinimum { size: Decimal, minimum: Decimal },
    SizeNotOnLot { size: Decimal, lot: Decimal },
    /// Covers the direct cross *and* the YES/NO mint and merge cases, because all
    /// three are one comparison on the YES axis.
    SelfCross(Box<Conflict>),
    PerMarketNotionalCap { would_be: Decimal, cap: Decimal },
    GlobalNotionalCap { would_be: Decimal, cap: Decimal },
    TooManyOrdersInMarket { open: usize, cap: usize },
    InsufficientCollateral { wanted: Decimal, free: Decimal },
    InsufficientInventory { wanted: Decimal, free: Decimal },
}

impl GateReject {
    /// Whether the refusal reflects a transient condition that may clear on its own,
    /// as opposed to a malformed order that will always be refused.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::FeedUnusable { .. }
                | Self::ClockUntrusted { .. }
                | Self::InsufficientCollateral { .. }
                | Self::InsufficientInventory { .. }
                | Self::PerMarketNotionalCap { .. }
                | Self::GlobalNotionalCap { .. }
                | Self::TooManyOrdersInMarket { .. }
                | Self::SelfCross(_)
        )
    }
}

/// An approved order, carrying the exact resource it must reserve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    pub resource: Resource,
    pub amount: Amount,
}

/// Decides whether an order may be placed.
///
/// Pure. The caller must invoke [`ReservationLedger::acquire`] with the returned
/// resource under the same borrow, with no `.await` in between.
pub fn check(intent: &PlaceIntent, ctx: &GateContext<'_>) -> Result<Approved, GateReject> {
    // --- 1. global state ---
    if ctx.kill_switch {
        return Err(GateReject::KillSwitch);
    }
    if ctx.market.resolving {
        return Err(GateReject::MarketResolving);
    }
    if !ctx.market.accepting_orders {
        return Err(GateReject::MarketNotAcceptingOrders);
    }
    if !ctx.feeds.market_data_usable {
        return Err(GateReject::FeedUnusable {
            which: "market-data",
        });
    }
    if !ctx.feeds.user_channel_usable {
        // Without the user channel we would not learn about our own fills, so every
        // risk number would go stale the moment we traded.
        return Err(GateReject::FeedUnusable {
            which: "user-channel",
        });
    }
    if !ctx.clock_skew_established || ctx.clock_skew_ms.abs() > ctx.limits.max_clock_skew_ms {
        // Without a trustworthy clock we can reason about neither order expiry nor
        // event staleness.
        return Err(GateReject::ClockUntrusted {
            skew_ms: ctx.clock_skew_ms,
            established: ctx.clock_skew_established,
        });
    }

    // --- 2. pure validation ---
    // `Price` already guarantees the open interval (0,1) by construction; what it
    // cannot know is which market's grid it will be sent to.
    if !(intent.price.get() % ctx.grid.tick.get()).is_zero() {
        return Err(GateReject::PriceNotOnTick {
            price: intent.price.get(),
            tick: ctx.grid.tick.get(),
        });
    }
    if intent.size < ctx.grid.min_size {
        return Err(GateReject::SizeBelowMinimum {
            size: intent.size.get(),
            minimum: ctx.grid.min_size.get(),
        });
    }
    if !(intent.size.get() % ctx.grid.lot).is_zero() {
        return Err(GateReject::SizeNotOnLot {
            size: intent.size.get(),
            lot: ctx.grid.lot,
        });
    }

    // --- 3. self-cross ---
    if let Some(conflict) = ctx.selfcross.would_cross(
        &intent.condition,
        intent.outcome,
        intent.side,
        intent.price,
        ctx.limits.self_cross_guard,
    ) {
        return Err(GateReject::SelfCross(Box::new(conflict)));
    }

    // --- 4. caps ---
    if ctx.open_orders_in_market >= ctx.limits.max_orders_per_market {
        return Err(GateReject::TooManyOrdersInMarket {
            open: ctx.open_orders_in_market,
            cap: ctx.limits.max_orders_per_market,
        });
    }
    let notional = intent.notional();
    let market_would_be = ctx.market_notional + notional;
    if market_would_be > ctx.limits.per_market_notional {
        return Err(GateReject::PerMarketNotionalCap {
            would_be: market_would_be.get(),
            cap: ctx.limits.per_market_notional.get(),
        });
    }
    let global_would_be = ctx.global_notional + notional;
    if global_would_be > ctx.limits.global_notional {
        return Err(GateReject::GlobalNotionalCap {
            would_be: global_would_be.get(),
            cap: ctx.limits.global_notional.get(),
        });
    }

    // --- 5. resources, last, because they change most often ---
    let resource = intent.resource();
    let amount = intent.amount();
    if let Err(LedgerError::Insufficient { wanted, free, .. }) =
        ctx.ledger.can_acquire(&resource, amount)
    {
        return Err(match intent.side {
            Side::Buy => GateReject::InsufficientCollateral { wanted, free },
            Side::Sell => GateReject::InsufficientInventory { wanted, free },
        });
    }

    Ok(Approved { resource, amount })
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

    fn condition() -> ConditionId {
        ConditionId::new("0xabc")
    }

    fn intent(side: Side, outcome: Outcome, raw_price: Decimal, size: Decimal) -> PlaceIntent {
        PlaceIntent {
            cloid: ClientOrderId {
                process_nonce: 1,
                counter: 1,
            },
            condition: condition(),
            token: TokenId::new("token-yes"),
            outcome,
            side,
            price: price(raw_price),
            size: qty(size),
        }
    }

    fn limits() -> Limits {
        Limits {
            per_market_notional: Usdc::exact(dec!(250)),
            global_notional: Usdc::exact(dec!(500)),
            max_orders_per_market: 12,
            self_cross_guard: dec!(0.01),
            max_clock_skew_ms: 5_000,
        }
    }

    struct Fixture {
        ledger: ReservationLedger,
        selfcross: SelfCrossBook,
    }

    impl Fixture {
        fn new() -> Self {
            let mut ledger = ReservationLedger::new();
            ledger.set_balance(Usdc::exact(dec!(1000)));
            Self {
                ledger,
                selfcross: SelfCrossBook::new(),
            }
        }

        fn context(&self) -> GateContext<'_> {
            GateContext {
                ledger: &self.ledger,
                selfcross: &self.selfcross,
                grid: Grid::new(tick(), dec!(0.01), qty(dec!(5))).unwrap(),
                limits: limits(),
                market: MarketStatus {
                    accepting_orders: true,
                    resolving: false,
                },
                feeds: FeedHealth {
                    market_data_usable: true,
                    user_channel_usable: true,
                },
                market_notional: Usdc::ZERO,
                global_notional: Usdc::ZERO,
                open_orders_in_market: 0,
                clock_skew_ms: 120,
                clock_skew_established: true,
                kill_switch: false,
            }
        }
    }

    #[test]
    fn a_well_formed_buy_is_approved_and_names_its_resource() {
        let fixture = Fixture::new();
        let approved = check(
            &intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100)),
            &fixture.context(),
        )
        .unwrap();

        assert_eq!(approved.resource, Resource::Collateral);
        assert_eq!(
            approved.amount,
            Amount::Collateral(Usdc::exact(dec!(81)))
        );
    }

    #[test]
    fn a_sell_without_inventory_is_refused() {
        // The hard constraint: no shorting.
        let fixture = Fixture::new();
        let result = check(
            &intent(Side::Sell, Outcome::Yes, dec!(0.81), dec!(100)),
            &fixture.context(),
        );

        assert!(matches!(
            result,
            Err(GateReject::InsufficientInventory { free, .. }) if free.is_zero()
        ));
    }

    #[test]
    fn a_sell_is_approved_once_the_inventory_is_settled() {
        let mut fixture = Fixture::new();
        fixture
            .ledger
            .set_confirmed_chain(&TokenId::new("token-yes"), qty(dec!(200)));
        // Our own accounting must agree too -- sellable is the minimum of both.
        fixture.ledger.promote_to_mined(&TokenId::new("token-yes"), qty(dec!(0)));
        let settle = pm_core::Side::Buy;
        let _ = settle;

        // Simulate a mined buy so fill_inferred catches up with the chain.
        let reservation = fixture
            .ledger
            .acquire(
                ClientOrderId { process_nonce: 1, counter: 99 },
                Resource::Collateral,
                Amount::Collateral(Usdc::exact(dec!(1))),
            )
            .unwrap();
        fixture
            .ledger
            .settle_fill(&crate::ledger::FillSettlement {
                reservation,
                token: TokenId::new("token-yes"),
                side: Side::Buy,
                qty: qty(dec!(200)),
                cash: Usdc::exact(dec!(1)),
                reserved_release: Usdc::exact(dec!(1)),
                stage: crate::ledger::FillStage::Mined,
            })
            .unwrap();

        let approved = check(
            &intent(Side::Sell, Outcome::Yes, dec!(0.81), dec!(100)),
            &fixture.context(),
        )
        .unwrap();
        assert_eq!(approved.amount, Amount::Shares(qty(dec!(100))));
    }

    #[test]
    fn the_mint_self_cross_is_refused_by_the_gate() {
        // The strategy's own opening posture is what creates this hazard, so the gate
        // is the thing that keeps it safe.
        let mut fixture = Fixture::new();
        fixture.selfcross.insert(
            ClientOrderId { process_nonce: 1, counter: 7 },
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.62)),
        );

        let result = check(
            &intent(Side::Buy, Outcome::No, dec!(0.39), dec!(100)),
            &fixture.context(),
        );

        match result {
            Err(GateReject::SelfCross(conflict)) => {
                assert_eq!(conflict.kind, pm_core::CrossKind::Mint);
            }
            other => panic!("expected a mint self-cross rejection, got {other:?}"),
        }
    }

    #[test]
    fn the_guard_rejects_a_merely_touching_pair() {
        let mut fixture = Fixture::new();
        fixture.selfcross.insert(
            ClientOrderId { process_nonce: 1, counter: 7 },
            condition(),
            Outcome::Yes,
            Side::Buy,
            price(dec!(0.60)),
        );

        // 0.60 + 0.39 = 0.99: one tick of clearance, which the guard requires us to keep.
        assert!(matches!(
            check(
                &intent(Side::Buy, Outcome::No, dec!(0.39), dec!(100)),
                &fixture.context()
            ),
            Err(GateReject::SelfCross(_))
        ));

        // Two ticks of clearance is fine.
        assert!(
            check(
                &intent(Side::Buy, Outcome::No, dec!(0.38), dec!(100)),
                &fixture.context()
            )
            .is_ok()
        );
    }

    #[test]
    fn orders_off_the_venue_grid_are_refused() {
        let fixture = Fixture::new();
        let ctx = fixture.context();

        // Below the venue's 5-share minimum.
        assert!(matches!(
            check(&intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(4)), &ctx),
            Err(GateReject::SizeBelowMinimum { .. })
        ));
        // Not a multiple of the 0.01 share lot.
        assert!(matches!(
            check(
                &intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(10.005)),
                &ctx
            ),
            Err(GateReject::SizeNotOnLot { .. })
        ));
    }

    #[test]
    fn a_price_off_the_markets_tick_is_refused() {
        let fixture = Fixture::new();
        let mut order = intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100));
        // Construct a finer-grid price than this market accepts.
        order.price = Price::new(dec!(0.815), Tick::new(dec!(0.001)).unwrap()).unwrap();

        assert!(matches!(
            check(&order, &fixture.context()),
            Err(GateReject::PriceNotOnTick { .. })
        ));
    }

    #[test]
    fn global_state_is_checked_before_anything_else() {
        // A malformed order under a kill switch must report the kill switch, so the
        // operator sees the real reason rather than a downstream symptom.
        let fixture = Fixture::new();
        let mut ctx = fixture.context();
        ctx.kill_switch = true;

        let bad = intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(1));
        assert_eq!(check(&bad, &ctx), Err(GateReject::KillSwitch));
    }

    #[test]
    fn quoting_stops_when_a_feed_or_the_clock_is_untrustworthy() {
        let fixture = Fixture::new();
        let order = intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100));

        let mut ctx = fixture.context();
        ctx.feeds.user_channel_usable = false;
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::FeedUnusable { which: "user-channel" })
        ));

        let mut ctx = fixture.context();
        ctx.clock_skew_ms = 60_000;
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::ClockUntrusted { .. })
        ));

        // An unestablished skew is just as disqualifying as a large one.
        let mut ctx = fixture.context();
        ctx.clock_skew_established = false;
        ctx.clock_skew_ms = 0;
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::ClockUntrusted { established: false, .. })
        ));
    }

    #[test]
    fn a_resolving_market_is_refused_even_while_it_still_accepts_orders() {
        let fixture = Fixture::new();
        let mut ctx = fixture.context();
        ctx.market.resolving = true;

        assert_eq!(
            check(&intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100)), &ctx),
            Err(GateReject::MarketResolving)
        );
    }

    #[test]
    fn notional_caps_bound_exposure_per_market_and_globally() {
        let fixture = Fixture::new();
        let order = intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100)); // $81

        let mut ctx = fixture.context();
        ctx.market_notional = Usdc::exact(dec!(200));
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::PerMarketNotionalCap { .. })
        ));

        let mut ctx = fixture.context();
        ctx.global_notional = Usdc::exact(dec!(450));
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::GlobalNotionalCap { .. })
        ));

        let mut ctx = fixture.context();
        ctx.open_orders_in_market = 12;
        assert!(matches!(
            check(&order, &ctx),
            Err(GateReject::TooManyOrdersInMarket { .. })
        ));
    }

    #[test]
    fn approval_matches_exactly_what_the_ledger_will_be_asked_to_reserve() {
        // The gate and the acquire must agree, or the "check then commit under one
        // borrow" guarantee is worthless.
        let mut fixture = Fixture::new();
        let order = intent(Side::Buy, Outcome::Yes, dec!(0.81), dec!(100));
        let approved = check(&order, &fixture.context()).unwrap();

        let id = fixture
            .ledger
            .acquire(order.cloid, approved.resource.clone(), approved.amount)
            .expect("an approved order must always be acquirable");

        assert_eq!(
            fixture.ledger.reservation(id).unwrap().outstanding,
            approved.amount
        );
        assert_eq!(fixture.ledger.collateral().free(), dec!(919));
    }

    #[test]
    fn transient_refusals_are_distinguished_from_permanent_ones() {
        // The caller retries the first kind and fixes the second.
        assert!(
            GateReject::InsufficientCollateral {
                wanted: dec!(1),
                free: dec!(0)
            }
            .is_transient()
        );
        assert!(
            !GateReject::SizeBelowMinimum {
                size: dec!(1),
                minimum: dec!(5)
            }
            .is_transient()
        );
        assert!(!GateReject::KillSwitch.is_transient());
    }
}
