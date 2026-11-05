//! Behavioural tests for the paper venue.
//!
//! These are the tests that decide whether a dry run means anything. They target the
//! properties that are easiest to fake and most costly to get wrong: queue position,
//! adverse selection, the no-shorting rule, and self-crossing.

use pm_core::{
    ConditionId, FeeSchedule, Grid, Outcome, Price, Qty, Side, Tick, TokenId, Usdc,
};
use pm_md::{BookSnapshot, OrderBook, WireSide};
use pm_venue::{
    ExecutionVenue,
    types::{CancelOutcome, ImmediateOutcome, OpenOrdersFilter, PlaceRequest, TimeInForce},
};
use pm_venue_paper::{
    CancelAttribution, PaperConfig, PaperMarket, PaperVenue, SimAlarm, venue::sim_cloid,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

fn tick() -> Tick {
    Tick::new(dec!(0.01)).unwrap()
}

fn price(raw: Decimal) -> Price {
    Price::new(raw, tick()).unwrap()
}

fn qty(raw: Decimal) -> Qty {
    Qty::new(raw).unwrap()
}

fn yes() -> TokenId {
    TokenId::new("token-yes")
}

fn no() -> TokenId {
    TokenId::new("token-no")
}

fn market() -> PaperMarket {
    PaperMarket {
        condition: ConditionId::new("0xabc"),
        yes: yes(),
        no: no(),
        grid: Grid::new(tick(), dec!(0.01), qty(dec!(5))).unwrap(),
        // The live politics schedule: takers only, so resting liquidity is free.
        fees: FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25)),
    }
}

fn book(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> OrderBook {
    let render = |levels: &[(&str, &str)]| {
        levels
            .iter()
            .map(|(p, s)| format!(r#"{{"price":"{p}","size":"{s}"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    };
    let payload = format!(
        r#"{{"asset_id":"t","market":"m","bids":[{}],"asks":[{}],"timestamp":"1"}}"#,
        render(bids),
        render(asks)
    );
    OrderBook::from_snapshot(serde_json::from_str::<BookSnapshot>(&payload).unwrap())
}

/// A venue seeded with the real Michigan touch: 1833 shares resting at 0.81.
fn fresh_venue() -> PaperVenue {
    let venue = PaperVenue::new(
        vec![market()],
        Usdc::exact(dec!(1000)),
        PaperConfig {
            // Conservative: we advance only by trading, which is the right default for
            // deciding whether a strategy is viable.
            cancel_attribution: CancelAttribution::AllBehind,
            touch_improvement_factor: Decimal::from(2),
        },
    );
    venue.set_book(yes(), book(&[("0.81", "1833")], &[("0.82", "11561")]));
    venue
}

fn resting_buy(counter: u64, raw_price: Decimal, size: Decimal) -> PlaceRequest {
    PlaceRequest {
        client_order_id: sim_cloid(counter),
        condition: ConditionId::new("0xabc"),
        token: yes(),
        outcome: Outcome::Yes,
        side: Side::Buy,
        price: price(raw_price),
        size: qty(size),
        tif: TimeInForce::Gtc,
        post_only: true,
    }
}

#[tokio::test]
async fn a_passive_order_joins_the_back_of_the_queue_and_does_not_fill_for_free() {
    // The headline honesty property. Resting at the touch behind 1833 shares must not
    // produce a fill just because time passed.
    let venue = fresh_venue();
    let ack = venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    assert_eq!(ack.immediate, ImmediateOutcome::Resting);
    assert!(venue.drain_fills().is_empty());

    // A modest print at our price is absorbed entirely by the queue ahead.
    venue.on_trade(&yes(), dec!(0.81), dec!(500), Side::Sell);
    assert!(
        venue.drain_fills().is_empty(),
        "500 shares cannot reach us behind 1833"
    );
    assert_eq!(venue.open_order_count(), 1);
}

#[tokio::test]
async fn we_fill_only_once_the_whole_queue_ahead_has_traded() {
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    venue.on_trade(&yes(), dec!(0.81), dec!(1833), Side::Sell);
    assert!(venue.drain_fills().is_empty(), "exactly consumed the queue");

    venue.on_trade(&yes(), dec!(0.81), dec!(40), Side::Sell);
    let fills = venue.drain_fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].size.get(), dec!(40));
    assert_eq!(fills[0].side, Side::Buy);
}

#[tokio::test]
async fn a_print_through_our_price_fills_us_completely() {
    // Adverse selection, modelled honestly: we fill in full exactly when the market is
    // running through our level, which is when we least want to.
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    venue.on_trade(&yes(), dec!(0.78), dec!(5000), Side::Sell);

    let fills = venue.drain_fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].size.get(), dec!(100), "traded through, so fully consumed");
    assert_eq!(venue.open_order_count(), 0);
}

#[tokio::test]
async fn a_print_on_the_wrong_side_cannot_fill_us() {
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    // A buyer lifting offers cannot possibly hit our bid.
    venue.on_trade(&yes(), dec!(0.82), dec!(50_000), Side::Buy);

    assert!(venue.drain_fills().is_empty());
}

#[tokio::test]
async fn resting_fills_are_free_but_crossing_the_spread_is_not() {
    // The fee asymmetry that shapes the whole strategy: makers pay nothing, so passive
    // quoting is free and only the opportunistic lift costs.
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();
    venue.on_trade(&yes(), dec!(0.81), dec!(1933), Side::Sell);
    let maker_fill = venue.drain_fills().remove(0);
    assert_eq!(maker_fill.fee, Usdc::ZERO, "makers pay nothing");

    // Lifting the 0.82 offer is a taker fill and does pay.
    let crossing_venue = fresh_venue();
    let mut taker = resting_buy(2, dec!(0.82), dec!(100));
    taker.tif = TimeInForce::Fak;
    let ack = crossing_venue.place(taker).await.unwrap();

    assert!(matches!(
        ack.immediate,
        ImmediateOutcome::FilledCompletely { .. }
    ));
    let fill = crossing_venue.drain_fills().remove(0);
    // 0.04 * min(0.82, 0.18) * 100
    assert_eq!(fill.fee.get(), dec!(0.72));
}

#[tokio::test]
async fn selling_without_inventory_is_refused_exactly_as_the_live_venue_would() {
    // The no-shorting rule, enforced by the venue rather than assumed by the strategy.
    let venue = fresh_venue();
    let mut sell = resting_buy(1, dec!(0.85), dec!(100));
    sell.side = Side::Sell;

    let error = venue.place(sell).await.unwrap_err();
    assert_eq!(
        error.kind,
        pm_venue::types::VenueErrorKind::InsufficientBalance
    );

    // And it is surfaced as a ledger disagreement, because the OMS gate should have
    // caught it before it ever reached the venue.
    let alarms = venue.drain_alarms();
    assert!(matches!(alarms[0], SimAlarm::LedgerDisagreement { .. }));
}

#[tokio::test]
async fn selling_is_allowed_once_the_tokens_are_actually_held() {
    let venue = fresh_venue();
    venue.credit_tokens(&yes(), qty(dec!(500)));

    let mut sell = resting_buy(1, dec!(0.85), dec!(100));
    sell.side = Side::Sell;

    assert!(venue.place(sell).await.is_ok());
    assert!(venue.drain_alarms().is_empty());
}

#[tokio::test]
async fn two_of_our_own_bids_summing_above_one_mint_against_us() {
    // Polymarket has no self-trade prevention and funds a mint from our own collateral.
    // The paper venue reproduces that rather than refusing it, so a hole in the
    // pre-trade gate shows up here instead of on the real book.
    let venue = fresh_venue();
    venue.set_book(no(), book(&[("0.17", "500")], &[("0.19", "500")]));

    venue.place(resting_buy(1, dec!(0.62), dec!(100))).await.unwrap();

    let mut bid_no = resting_buy(2, dec!(0.39), dec!(100));
    bid_no.token = no();
    bid_no.outcome = Outcome::No;
    venue.place(bid_no).await.unwrap();

    let alarms = venue.drain_alarms();
    match alarms.first() {
        Some(SimAlarm::SelfCrossExecuted { kind, size, loss }) => {
            assert_eq!(*kind, pm_core::CrossKind::Mint);
            assert_eq!(size.get(), dec!(100));
            // 0.62 + 0.39 = 1.01, so a cent a share for a dollar's worth of set.
            assert_eq!(loss.get(), dec!(1));
        }
        other => panic!("expected a mint self-cross, got {other:?}"),
    }

    // And the position really did appear: we now hold both legs.
    assert_eq!(venue.token_balance(&yes()).get(), dec!(100));
    assert_eq!(venue.token_balance(&no()).get(), dec!(100));
}

#[tokio::test]
async fn a_safely_spread_two_sided_quote_does_not_self_cross() {
    // The strategy's own risk-neutral opening posture must be permitted.
    let venue = fresh_venue();
    venue.set_book(no(), book(&[("0.17", "500")], &[("0.19", "500")]));

    venue.place(resting_buy(1, dec!(0.79), dec!(100))).await.unwrap();
    let mut bid_no = resting_buy(2, dec!(0.17), dec!(100));
    bid_no.token = no();
    bid_no.outcome = Outcome::No;
    venue.place(bid_no).await.unwrap();

    assert!(
        venue.drain_alarms().is_empty(),
        "0.79 + 0.17 = 0.96 leaves a real spread"
    );
    assert_eq!(venue.open_order_count(), 2);
}

#[tokio::test]
async fn collateral_is_locked_while_resting_and_released_on_cancel() {
    let venue = fresh_venue();
    let ack = venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    assert_eq!(venue.free_usdc(), dec!(919), "81 locked by the resting bid");
    assert_eq!(venue.account_usdc().get(), dec!(1000), "nothing settled");

    let cancel = venue.cancel(ack.order_id.clone()).await.unwrap();
    assert!(matches!(
        cancel.results[0].1,
        CancelOutcome::Cancelled { .. }
    ));
    assert_eq!(venue.free_usdc(), dec!(1000));
}

#[tokio::test]
async fn cancelling_a_filled_order_reports_not_found_rather_than_an_error() {
    // "Gone" is not "cancelled", and the venue does not say which. The OMS must treat
    // this as uncertainty, so the venue must report it faithfully.
    let venue = fresh_venue();
    let ack = venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();
    venue.on_trade(&yes(), dec!(0.70), dec!(5000), Side::Sell);
    assert_eq!(venue.drain_fills().len(), 1);

    let cancel = venue.cancel(ack.order_id).await.unwrap();
    assert_eq!(cancel.results[0].1, CancelOutcome::NotFound);
}

#[tokio::test]
async fn a_fill_or_kill_that_cannot_fill_completely_does_not_fill_at_all() {
    let venue = fresh_venue();
    // A thin offer: only 50 shares available at 0.82.
    venue.set_book(yes(), book(&[("0.81", "1833")], &[("0.82", "50")]));

    let mut fok = resting_buy(1, dec!(0.82), dec!(100));
    fok.tif = TimeInForce::Fok;

    let ack = venue.place(fok).await.unwrap();

    assert_eq!(ack.immediate, ImmediateOutcome::Unfilled);
    assert!(venue.drain_fills().is_empty(), "all or nothing");
    assert_eq!(venue.free_usdc(), dec!(1000), "nothing was locked");

    // The same order as fill-and-kill takes what it can and abandons the rest.
    let fak_venue = fresh_venue();
    fak_venue.set_book(yes(), book(&[("0.81", "1833")], &[("0.82", "50")]));
    let mut fak = resting_buy(2, dec!(0.82), dec!(100));
    fak.tif = TimeInForce::Fak;

    let ack = fak_venue.place(fak).await.unwrap();

    assert!(matches!(
        ack.immediate,
        ImmediateOutcome::FilledCompletely { filled, .. } if filled.get() == dec!(50)
    ));
    assert_eq!(fak_venue.open_order_count(), 0, "the remainder is not rested");
}

#[tokio::test]
async fn venue_side_validation_rejects_orders_the_gate_should_have_caught() {
    let venue = fresh_venue();

    // Below the 5-share minimum.
    let error = venue
        .place(resting_buy(1, dec!(0.81), dec!(1)))
        .await
        .unwrap_err();
    assert_eq!(error.kind, pm_venue::types::VenueErrorKind::Validation);
    assert!(
        error.determinacy.safe_to_release(),
        "a validation failure provably never reached the engine"
    );
}

#[tokio::test]
async fn open_orders_and_positions_reflect_the_simulated_state() {
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();
    venue.place(resting_buy(2, dec!(0.80), dec!(50))).await.unwrap();

    let open = venue.open_orders(OpenOrdersFilter::default()).await.unwrap();
    assert_eq!(open.len(), 2);
    assert!(open.iter().all(|o| o.remaining.get() > Decimal::ZERO));

    // Fill one and the position appears.
    venue.on_trade(&yes(), dec!(0.70), dec!(10_000), Side::Sell);
    venue.drain_fills();

    let positions = venue.positions().await.unwrap();
    assert!(positions.iter().any(|p| p.token == yes()));
}

#[tokio::test]
async fn cancel_all_clears_every_resting_order() {
    let venue = fresh_venue();
    for counter in 1..=3 {
        venue
            .place(resting_buy(counter, dec!(0.81), dec!(10)))
            .await
            .unwrap();
    }
    assert_eq!(venue.open_order_count(), 3);

    venue.cancel_all().await.unwrap();

    assert_eq!(venue.open_order_count(), 0);
    assert_eq!(venue.free_usdc(), dec!(1000));
}

#[tokio::test]
async fn cancellations_do_not_advance_us_under_the_conservative_policy() {
    // The configurable bias. Under AllBehind we advance only by trading, which is the
    // honest floor on fill expectations.
    let venue = fresh_venue();
    venue.place(resting_buy(1, dec!(0.81), dec!(100))).await.unwrap();

    // The level collapses from 1933 to 100 with no trade print at all.
    venue.on_level_change(&yes(), WireSide::Buy, dec!(0.81), dec!(100), Decimal::ZERO);

    assert!(
        venue.drain_fills().is_empty(),
        "pure cancellation must never fill us"
    );
    assert_eq!(venue.open_order_count(), 1);
}

#[tokio::test]
async fn a_quote_improving_the_touch_needs_extra_volume_before_it_fills() {
    // Our quote was never visible to real takers, so observed volume understates what
    // we would have received. Rather than guess, demand a multiple of our size.
    let venue = fresh_venue();
    // Needs a wide book: in a one-tick market there is no price that improves the bid
    // without crossing the offer, so the counterfactual case cannot arise at all.
    venue.set_book(yes(), book(&[("0.70", "500")], &[("0.90", "500")]));
    venue.place(resting_buy(1, dec!(0.75), dec!(100))).await.unwrap();
    assert_eq!(venue.open_order_count(), 1, "must rest, not cross");

    // A print through our level, but carrying only our own size in observed volume.
    venue.on_trade(&yes(), dec!(0.60), dec!(100), Side::Sell);
    assert!(
        venue.drain_fills().is_empty(),
        "a counterfactual quote must clear the volume bar first"
    );
    assert_eq!(
        venue.open_order_count(),
        1,
        "and declining the fill must not silently consume the order"
    );

    venue.on_trade(&yes(), dec!(0.60), dec!(500), Side::Sell);
    assert_eq!(venue.drain_fills().len(), 1);
}
