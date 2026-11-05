//! The order-lifecycle invariants, exercised end to end through [`Session`].
//!
//! These are the traps the plumbing exists to avoid, and each of them is a bug that
//! would be silent in production: an orphaned fill, collateral released for an order
//! that actually filled, a cancel that is refused and still matches.

use pm_core::{
    AlarmCode, ConditionId, Determinacy, Grid, OrderHash, Outcome, Price, Qty, Side, Tick,
    TokenId, TradeId, Usdc,
};
use pm_engine::{AdmitContext, AdmitError, Dispatch, Session};
use pm_oms::gate::{FeedHealth, Limits, MarketStatus};
use pm_venue::{ImmediateOutcome, PlaceAck, TradeStatus, VenueTrade};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

fn tick() -> Tick {
    Tick::new(dec!(0.01)).unwrap()
}

fn qty(raw: Decimal) -> Qty {
    Qty::new(raw).unwrap()
}

fn price(raw: Decimal) -> Price {
    Price::new(raw, tick()).unwrap()
}

fn condition() -> ConditionId {
    ConditionId::new("0xcond")
}

fn yes() -> TokenId {
    TokenId::new("yes")
}

fn context() -> AdmitContext {
    AdmitContext {
        grid: Grid::new(tick(), dec!(0.01), qty(dec!(5))).unwrap(),
        limits: Limits {
            per_market_notional: Usdc::exact(dec!(250)),
            global_notional: Usdc::exact(dec!(1000)),
            max_orders_per_market: 12,
            self_cross_guard: dec!(0.01),
            max_clock_skew_ms: 1000,
        },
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
        clock_skew_ms: 0,
        clock_skew_established: true,
        kill_switch: false,
    }
}

/// The quote the engine would have produced: a 50-share YES bid.
fn want(raw_price: Decimal, size: Decimal) -> pm_strategy::DesiredQuote {
    pm_strategy::DesiredQuote {
        market: pm_core::MarketIndex(0),
        token: yes(),
        outcome: Outcome::Yes,
        side: Side::Buy,
        price: price(raw_price),
        size: qty(size),
        reduce_only: false,
        level: 0,
    }
}

/// Admits one 50-share YES bid at 0.48 and drives it to resting.
fn resting_order(session: &mut Session) -> (pm_core::ClientOrderId, OrderHash) {
    let (cloid, dispatches) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect("the gate admits a funded, in-limit order");
    assert_eq!(dispatches, vec![Dispatch::Sign(cloid)]);

    let hash = OrderHash::new("0xhash");
    let dispatches = session.on_signed(cloid, hash.clone());
    assert_eq!(dispatches, vec![Dispatch::Submit(cloid)]);

    session.on_place_ack(&PlaceAck {
        client_order_id: cloid,
        order_id: hash.clone(),
        immediate: ImmediateOutcome::Resting,
        venue_time: None,
    });
    (cloid, hash)
}

fn fill(hash: &OrderHash, id: &str, size: Decimal, cumulative: Option<Decimal>) -> VenueTrade {
    VenueTrade {
        trade_id: TradeId::new(id),
        order_id: hash.clone(),
        token: yes(),
        side: Side::Buy,
        price: price(dec!(0.48)),
        size: qty(size),
        fee: Usdc::ZERO,
        status: TradeStatus::Matched,
        cumulative_filled: cumulative.map(qty),
        venue_time: None,
    }
}

#[test]
fn the_hash_is_bound_before_the_order_is_ever_submitted() {
    // The single most important ordering in the plumbing. `fsm::apply` emits BindHash
    // ahead of Submit so that a fill arriving before the place-acknowledgement can
    // still be correlated; executing effects to completion before returning any
    // dispatch is what makes that true of the driver too.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, _) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect("admitted");

    let hash = OrderHash::new("0xhash");
    let dispatches = session.on_signed(cloid, hash.clone());

    // By the time the caller is told to submit, the record already carries the hash.
    assert_eq!(
        session.order(cloid).expect("a record").hash.as_ref(),
        Some(&hash)
    );
    assert_eq!(dispatches, vec![Dispatch::Submit(cloid)]);
}

#[test]
fn a_fill_arriving_before_the_place_ack_is_still_correlated() {
    // The orphan case the binding order exists to prevent. The venue's user channel
    // can beat its own REST response.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, dispatches) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect("admitted");
    assert_eq!(dispatches, vec![Dispatch::Sign(cloid)]);

    let hash = OrderHash::new("0xhash");
    session.on_signed(cloid, hash.clone());

    // No place-ack yet, and a fill lands.
    session.on_fill(&fill(&hash, "t1", dec!(20), Some(dec!(20))));

    assert_eq!(session.order(cloid).expect("a record").filled, qty(dec!(20)));
    assert!(
        !session
            .drain_alarms()
            .contains(&AlarmCode::UnexplainedFill),
        "a correlated fill must not raise an orphan alarm"
    );
}

#[test]
fn a_fill_for_an_unknown_hash_is_reported_rather_than_discarded() {
    // Money moved. Something owns it, and not knowing what is a reconciliation
    // problem, never a reason to forget.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    session.on_fill(&fill(&OrderHash::new("0xstranger"), "t1", dec!(10), None));

    assert!(session.drain_alarms().contains(&AlarmCode::UnexplainedFill));
}

#[test]
fn a_redelivered_fill_is_applied_only_once() {
    // A WebSocket reconnect re-delivers trades. Applying one twice would double-count
    // the position and under-report the collateral.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, hash) = resting_order(&mut session);

    session.on_fill(&fill(&hash, "t1", dec!(20), Some(dec!(20))));
    session.on_fill(&fill(&hash, "t1", dec!(20), Some(dec!(20))));

    assert_eq!(
        session.order(cloid).expect("a record").filled,
        qty(dec!(20)),
        "the trade id dedupes a re-delivery"
    );
}

#[test]
fn a_cancel_request_does_not_remove_the_order_from_the_self_cross_book() {
    // The window this book exists to close: a cancel can be refused and the order can
    // still match. Removing on the *request* would let a replacement quote mint
    // against an order that is still live.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, _) = resting_order(&mut session);
    assert!(session.selfcross().contains(cloid));

    session.request_cancel(cloid);
    assert!(
        session.selfcross().contains(cloid),
        "still live until the venue says otherwise"
    );

    session.on_cancel_ack(cloid, qty(dec!(50)));
    assert!(
        !session.selfcross().contains(cloid),
        "and gone only on the terminal transition"
    );
}

#[test]
fn a_cancel_that_came_back_not_found_does_not_release_collateral_as_if_cancelled() {
    // `NotFound` means filled, expired *or* cancelled, and the venue does not say
    // which. Treating it as a cancel releases collateral for an order that may have
    // filled -- so it must go to reconciliation instead.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, _) = resting_order(&mut session);

    session.request_cancel(cloid);
    let dispatches = session.on_cancel_not_found(cloid);

    assert!(
        dispatches.contains(&Dispatch::Reconcile(cloid)),
        "an ambiguous disappearance is reconciled, not assumed: {dispatches:?}"
    );
}

#[test]
fn collateral_is_reserved_on_admission_and_released_when_the_order_dies() {
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let free_before = session.ledger().collateral().free();

    let (cloid, _) = resting_order(&mut session);
    let reserved = free_before - session.ledger().collateral().free();
    assert_eq!(reserved, dec!(24), "50 shares at 0.48");

    session.request_cancel(cloid);
    session.on_cancel_ack(cloid, qty(dec!(50)));
    assert_eq!(
        session.ledger().collateral().free(),
        free_before,
        "a fully cancelled order gives everything back"
    );
}

#[test]
fn an_order_that_cannot_be_funded_is_refused_by_the_gate_not_by_the_ledger() {
    // The division of labour that makes `acquire` succeed by construction. If the
    // ledger were the thing saying no, the gate would have approved something that did
    // not exist, and that is a correctness fault rather than a refusal.
    let mut session = Session::new(1, Usdc::exact(dec!(10)));
    let error = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect_err("ten dollars cannot fund twenty-four");

    assert!(
        matches!(error, AdmitError::Rejected(_)),
        "expected a gate rejection, got {error:?}"
    );
    assert!(!session.is_latched(), "an ordinary refusal must not latch");
}

#[test]
fn the_kill_switch_refuses_everything_without_touching_the_ledger() {
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let free_before = session.ledger().collateral().free();
    let ctx = AdmitContext {
        kill_switch: true,
        ..context()
    };

    assert!(
        session
            .admit(
                condition(),
                &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
                &ctx,
            )
            .is_err()
    );
    assert_eq!(session.ledger().collateral().free(), free_before);
    assert_eq!(session.open_order_count(), 0);
}

#[test]
fn a_place_error_releases_the_reservation_it_was_holding() {
    // An order the venue never accepted must not keep collateral locked. A definite
    // failure is the easy case; the indefinite one goes to reconciliation instead.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let free_before = session.ledger().collateral().free();

    let (cloid, _) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect("admitted");
    session.on_signed(cloid, OrderHash::new("0xhash"));
    session.on_place_error(cloid, Determinacy::DefinitelyNotApplied, "rejected");

    assert_eq!(
        session.ledger().collateral().free(),
        free_before,
        "a definitely-rejected order holds nothing"
    );
}

#[test]
fn an_indefinite_place_error_keeps_the_reservation_and_asks_for_reconciliation() {
    // The dangerous direction. "We do not know whether the venue has it" must not
    // release collateral, because the order may be resting and may fill.
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let (cloid, _) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &context(),
        )
        .expect("admitted");
    session.on_signed(cloid, OrderHash::new("0xhash"));

    let free_before = session.ledger().collateral().free();
    let dispatches = session.on_place_error(cloid, Determinacy::Indeterminate, "timeout");

    assert_eq!(
        session.ledger().collateral().free(),
        free_before,
        "an unknown outcome keeps the money locked"
    );
    assert!(
        dispatches.contains(&Dispatch::Reconcile(cloid)),
        "{dispatches:?}"
    );
}

#[test]
fn an_event_for_an_id_we_never_issued_is_named_rather_than_ignored() {
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    let stranger = pm_core::ClientOrderId {
        process_nonce: 99,
        counter: 7,
    };
    assert!(session.request_cancel(stranger).is_empty());
    assert!(session.drain_alarms().contains(&AlarmCode::UnknownOrder));
}

#[test]
fn alarms_are_drained_so_one_fault_is_not_read_as_a_recurring_one() {
    let mut session = Session::new(1, Usdc::exact(dec!(1000)));
    session.on_fill(&fill(&OrderHash::new("0xstranger"), "t1", dec!(10), None));

    assert_eq!(session.drain_alarms().len(), 1);
    assert!(session.drain_alarms().is_empty(), "drained, not read");
}

// ---------------------------------------------------------------------------
// The exposure caps, which the run loop previously fed zeroes and so disabled.
// ---------------------------------------------------------------------------

/// The context as the run loop now builds it: every exposure figure read back out of
/// the session rather than asserted as zero.
fn measured_context(session: &Session, market: pm_core::MarketIndex) -> AdmitContext {
    AdmitContext {
        market_notional: session.market_notional(market),
        global_notional: session.global_notional(),
        open_orders_in_market: session.open_orders_in_market(market),
        kill_switch: session.is_latched(),
        ..context()
    }
}

/// Admits one order and drives it to resting.
fn rest_one(session: &mut Session, tag: &str) -> Option<pm_core::ClientOrderId> {
    let ctx = measured_context(session, pm_core::MarketIndex(0));
    let (cloid, _) = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &ctx,
        )
        .ok()?;
    let hash = OrderHash::new(tag);
    session.on_signed(cloid, hash.clone());
    session.on_place_ack(&PlaceAck {
        client_order_id: cloid,
        order_id: hash,
        immediate: ImmediateOutcome::Resting,
        venue_time: None,
    });
    Some(cloid)
}

/// Fills a market with resting orders until roughly `target` of notional is out.
fn rest_notional(session: &mut Session, target: Decimal) -> usize {
    let mut placed = 0;
    // 50 shares at 0.48 is $24 of notional per order.
    while session.global_notional().get() < target {
        if rest_one(session, &format!("0xh{placed}")).is_none() {
            break;
        }
        placed += 1;
        if placed > 100 {
            break;
        }
    }
    placed
}

#[test]
fn resting_notional_is_derived_from_the_orders_rather_than_counted_alongside_them() {
    // A separately maintained counter that disagrees with the book is how a position
    // limit stops limiting anything.
    let mut session = Session::new(1, Usdc::exact(dec!(10_000)));
    assert_eq!(session.global_notional(), Usdc::ZERO);

    let cloid = rest_one(&mut session, "0xone").expect("admitted");
    assert_eq!(session.global_notional().get(), dec!(24), "50 at 0.48");
    assert_eq!(session.market_notional(pm_core::MarketIndex(0)).get(), dec!(24));
    assert_eq!(session.open_orders_in_market(pm_core::MarketIndex(0)), 1);

    // A different market sees none of it.
    assert_eq!(session.market_notional(pm_core::MarketIndex(1)), Usdc::ZERO);
    assert_eq!(session.open_orders_in_market(pm_core::MarketIndex(1)), 0);

    // And it leaves when the order does.
    session.request_cancel(cloid);
    session.on_cancel_ack(cloid, qty(dec!(50)));
    assert_eq!(session.global_notional(), Usdc::ZERO);
    assert_eq!(session.open_orders_in_market(pm_core::MarketIndex(0)), 0);
}

#[test]
fn the_per_market_notional_cap_actually_binds() {
    // The cap in `context()` is $250. Previously the loop passed a market notional of
    // zero, so every order compared `0 + 24` against the cap and nothing ever bound.
    let mut session = Session::new(1, Usdc::exact(dec!(10_000)));
    rest_notional(&mut session, dec!(250));

    let ctx = measured_context(&session, pm_core::MarketIndex(0));
    let error = session
        .admit(
            condition(),
            &want(dec!(0.48), dec!(50)),
            pm_core::LogicalInstant::ORIGIN,
            &ctx,
        )
        .expect_err("the per-market cap must refuse this");
    assert!(
        matches!(
            error,
            AdmitError::Rejected(pm_oms::gate::GateReject::PerMarketNotionalCap { .. })
        ),
        "expected the per-market cap, got {error:?}"
    );
    assert!(session.global_notional().get() <= dec!(250));
}

#[test]
fn a_latched_session_refuses_every_new_order() {
    // The kill switch, which was hard-coded to `false`. A latched session means a
    // correctness fault nobody has explained yet.
    let mut session = Session::new(1, Usdc::exact(dec!(10_000)));
    let ctx = AdmitContext {
        kill_switch: true,
        ..context()
    };
    assert!(matches!(
        session.admit(condition(), &want(dec!(0.48), dec!(50)), pm_core::LogicalInstant::ORIGIN, &ctx),
        Err(AdmitError::Rejected(pm_oms::gate::GateReject::KillSwitch))
    ));
    assert_eq!(session.global_notional(), Usdc::ZERO, "and nothing was reserved");
}

#[test]
fn an_unmeasured_clock_refuses_orders_rather_than_assuming_zero_skew() {
    // Not knowing the skew and knowing it to be nil are different claims, and only one
    // of them is safe to sign a timestamped order against.
    let mut session = Session::new(1, Usdc::exact(dec!(10_000)));
    let ctx = AdmitContext {
        clock_skew_established: false,
        ..context()
    };
    assert!(matches!(
        session.admit(condition(), &want(dec!(0.48), dec!(50)), pm_core::LogicalInstant::ORIGIN, &ctx),
        Err(AdmitError::Rejected(pm_oms::gate::GateReject::ClockUntrusted { .. }))
    ));
}

#[test]
fn the_order_count_cap_is_per_market_and_not_book_wide() {
    // The loop passed a *global* count against a per-market cap, which quietly turned
    // "twelve per market" into "twelve in total".
    let mut session = Session::new(1, Usdc::exact(dec!(10_000)));
    let roomy = AdmitContext {
        limits: Limits {
            per_market_notional: Usdc::exact(dec!(100_000)),
            global_notional: Usdc::exact(dec!(100_000)),
            max_orders_per_market: 3,
            ..context().limits
        },
        ..context()
    };
    for index in 0..3 {
        let (cloid, _) = session
            .admit(condition(), &want(dec!(0.48), dec!(50)), pm_core::LogicalInstant::ORIGIN, &roomy)
            .expect("under the cap");
        session.on_signed(cloid, OrderHash::new(format!("0xo{index}")));
    }
    assert_eq!(session.open_orders_in_market(pm_core::MarketIndex(0)), 3);

    // A fourth in the *same* market is refused...
    let ctx = AdmitContext {
        open_orders_in_market: session.open_orders_in_market(pm_core::MarketIndex(0)),
        ..roomy.clone()
    };
    assert!(matches!(
        session.admit(condition(), &want(dec!(0.48), dec!(50)), pm_core::LogicalInstant::ORIGIN, &ctx),
        Err(AdmitError::Rejected(pm_oms::gate::GateReject::TooManyOrdersInMarket { .. }))
    ));

    // ...while a different market still has its own allowance.
    let elsewhere = AdmitContext {
        open_orders_in_market: session.open_orders_in_market(pm_core::MarketIndex(7)),
        ..roomy
    };
    assert_eq!(elsewhere.open_orders_in_market, 0);
}
