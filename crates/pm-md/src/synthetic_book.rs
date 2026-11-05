//! The combined book: every way to trade one outcome's exposure, on one price axis.
//!
//! Because `BUY NO @ q` is `SELL YES @ (1 - q)`, a market's two tokens are one
//! instrument viewed from two sides. Mapping both onto the YES axis gives:
//!
//! ```text
//! bid(YES_i) <- bid_YES_i  and  1 - ask_NO_i     ways to SELL YES exposure
//! ask(YES_i) <- ask_YES_i  and  1 - bid_NO_i     ways to BUY  YES exposure
//! ```
//!
//! # These are the same orders, not extra liquidity
//!
//! Verified against the live venue: fetching both books for a market and reflecting the
//! NO side onto the YES axis produces **byte-identical** level maps -- 56 levels each,
//! zero differences on either side. Polymarket runs a single unified book per condition
//! and presents it in two token views.
//!
//! So levels at the same price from the direct and mirrored views are **coalesced, not
//! summed**. Summing would report double the real depth, and the liquidation walk would
//! then promise an exit the book cannot actually provide -- which is precisely the error
//! that turns a risk model into a liability.
//!
//! # What the routes are actually for
//!
//! Since the mirror adds no depth, [`Route`] is not about finding more liquidity. It is
//! about **which token to express an order in**, and that choice is load-bearing under
//! the no-shorting rule:
//!
//! * [`Route::Direct`] -- trade the YES token. Selling requires YES inventory.
//! * [`Route::MirrorMerge`] -- *buy* NO instead. Same book, same price, but it locks
//!   collateral rather than requiring inventory, so it is available when `Direct`
//!   selling is not. Pairing it off later costs gas.
//! * [`Route::MirrorSplit`] -- split collateral into YES+NO, then sell the NO leg. How
//!   to show an ask while owning nothing. Costs gas.
//! * [`Route::ComplementBasket`] -- neg-risk only: buy YES on every *other* outcome to
//!   synthesise a NO. This one **is** genuinely separate liquidity, from other markets'
//!   books, so it adds to depth rather than coalescing. `N-1` legs and `N-1` fees makes
//!   it usually dominated, but occasionally it is the only size available.
//!
//! The planner reads this book; it never reads a raw single-token book.

use std::{cmp::Ordering, collections::BTreeMap};

use pm_core::{Liquidity, MarketIndex, Price, Qty, Rounding, Tick, Usdc};
use rust_decimal::Decimal;

use crate::book::OrderBook;

/// How a unit of YES exposure is actually reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Route {
    /// Trade the YES token directly.
    Direct,
    /// Trade the NO token. Which on-chain leg this implies depends on the side:
    /// buying NO to offset a YES holding implies a later merge.
    MirrorMerge,
    /// Split collateral, then trade the NO leg.
    MirrorSplit,
    /// Buy the complement basket across a neg-risk group.
    ComplementBasket,
}

impl Route {
    /// Whether reaching this level requires an on-chain transaction, and therefore gas.
    pub fn needs_onchain_leg(self) -> bool {
        matches!(self, Self::MirrorMerge | Self::MirrorSplit)
    }

    /// Whether this route can be used without already holding inventory.
    ///
    /// The distinction that matters for the no-shorting constraint: `Direct` selling
    /// needs the YES token in hand, whereas `MirrorMerge` is a *buy* of the NO token
    /// and so needs only collateral.
    pub fn sells_without_inventory(self) -> bool {
        matches!(self, Self::MirrorMerge | Self::ComplementBasket)
    }
}

/// The set of routes that can reach a given level.
///
/// A set rather than a single route because the direct and mirrored views are the *same*
/// resting orders: a level is typically reachable both ways, and which one to use is a
/// decision about inventory and gas, not about price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct RouteSet(u8);

impl RouteSet {
    pub const EMPTY: Self = Self(0);

    const fn bit(route: Route) -> u8 {
        match route {
            Route::Direct => 1,
            Route::MirrorMerge => 2,
            Route::MirrorSplit => 4,
            Route::ComplementBasket => 8,
        }
    }

    pub const fn single(route: Route) -> Self {
        Self(Self::bit(route))
    }

    pub fn insert(&mut self, route: Route) {
        self.0 |= Self::bit(route);
    }

    pub const fn contains(self, route: Route) -> bool {
        self.0 & Self::bit(route) != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Route> {
        [
            Route::Direct,
            Route::MirrorMerge,
            Route::MirrorSplit,
            Route::ComplementBasket,
        ]
        .into_iter()
        .filter(move |route| self.contains(*route))
    }

    /// The route to use absent other constraints: `Direct`, because it needs no
    /// on-chain leg and therefore no gas.
    pub fn preferred(self) -> Option<Route> {
        self.iter().next()
    }

    /// Whether reaching this level *necessarily* costs gas, i.e. every available route
    /// needs an on-chain leg. If any route avoids it, this is false.
    pub fn requires_onchain_leg(self) -> bool {
        !self.is_empty() && self.iter().all(Route::needs_onchain_leg)
    }

    /// Whether some route reaches this level without pre-existing inventory.
    ///
    /// The no-shorting escape hatch: selling YES exposure by *buying* NO locks
    /// collateral instead of requiring shares.
    pub fn can_trade_without_inventory(self) -> bool {
        self.iter().any(Route::sells_without_inventory)
    }
}

/// One level of the combined book, priced on the YES axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntheticLevel {
    pub yes_price: Decimal,
    /// Real, non-double-counted size at this price.
    pub size: Decimal,
    /// Every route that reaches it.
    pub routes: RouteSet,
}

impl SyntheticLevel {
    pub fn route(&self) -> Option<Route> {
        self.routes.preferred()
    }
}

/// Every way to trade one outcome's exposure, aggregated and sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticBook {
    pub market: MarketIndex,
    /// Ways to *sell* YES exposure, best (highest) first.
    bids: Vec<SyntheticLevel>,
    /// Ways to *buy* YES exposure, best (lowest) first.
    asks: Vec<SyntheticLevel>,
}

impl SyntheticBook {
    /// Builds the combined book from a market's two raw books.
    ///
    /// `depth` bounds how many levels are taken from each source, which bounds the
    /// liquidation walk's cost without changing its answer for any realistic size.
    pub fn build(
        market: MarketIndex,
        yes_book: Option<&OrderBook>,
        no_book: Option<&OrderBook>,
        depth: usize,
    ) -> Self {
        let mut bids = Coalescer::default();
        let mut asks = Coalescer::default();

        if let Some(yes) = yes_book {
            for level in yes.top_bids(depth) {
                bids.add_shared(level.price, level.size, Route::Direct);
            }
            for level in yes.top_asks(depth) {
                asks.add_shared(level.price, level.size, Route::Direct);
            }
        }

        if let Some(no) = no_book {
            // An ask on NO at q is a bid on YES at 1-q: someone willing to sell us NO
            // lets us shed YES exposure. Same resting orders as the direct view, so
            // `add_shared` coalesces rather than accumulating.
            for level in no.top_asks(depth) {
                bids.add_shared(Decimal::ONE - level.price, level.size, Route::MirrorMerge);
            }
            for level in no.top_bids(depth) {
                asks.add_shared(Decimal::ONE - level.price, level.size, Route::MirrorSplit);
            }
        }

        Self {
            market,
            bids: bids.into_sorted(SortDirection::Descending),
            asks: asks.into_sorted(SortDirection::Ascending),
        }
    }

    /// Adds depth reachable by buying the complement basket across a neg-risk group.
    ///
    /// Kept separate from [`Self::build`] for two reasons: it needs the *other* markets'
    /// books, and it is only valid in an exhaustive group -- outside one the basket does
    /// not reproduce the NO payoff.
    ///
    /// Unlike the mirrored view, this really is distinct liquidity sitting on other
    /// markets' books, so it **adds** to the size at its price rather than coalescing.
    pub fn add_complement_basket(&mut self, yes_price: Decimal, size: Decimal) {
        if size <= Decimal::ZERO || yes_price <= Decimal::ZERO || yes_price >= Decimal::ONE {
            return;
        }

        if let Some(existing) = self
            .bids
            .iter_mut()
            .find(|level| level.yes_price == yes_price)
        {
            existing.size += size;
            existing.routes.insert(Route::ComplementBasket);
        } else {
            self.bids.push(SyntheticLevel {
                yes_price,
                size,
                routes: RouteSet::single(Route::ComplementBasket),
            });
        }
        sort_levels(&mut self.bids, SortDirection::Descending);
    }

    pub fn best_bid(&self) -> Option<SyntheticLevel> {
        self.bids.first().copied()
    }

    pub fn best_ask(&self) -> Option<SyntheticLevel> {
        self.asks.first().copied()
    }

    pub fn bids(&self) -> &[SyntheticLevel] {
        &self.bids
    }

    pub fn asks(&self) -> &[SyntheticLevel] {
        &self.asks
    }

    pub fn spread(&self) -> Option<Decimal> {
        Some(self.best_ask()?.yes_price - self.best_bid()?.yes_price)
    }

    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_bid()?.yes_price + self.best_ask()?.yes_price) / Decimal::TWO)
    }

    /// The size-weighted touch price.
    ///
    /// ```text
    /// microprice = (bid_px · ask_sz + ask_px · bid_sz) / (bid_sz + ask_sz)
    /// ```
    ///
    /// Each price is weighted by the size on the **opposite** side, so the result leans
    /// toward whichever side is thinner — which is the side about to be taken out. A
    /// book showing 500 bid against 5 offered is not fairly valued at the midpoint: the
    /// offer is one small order away from disappearing.
    ///
    /// Computed on the **combined** book rather than the raw YES one, because the
    /// mirrored NO liquidity is real size resting against the same outcome. Pricing off
    /// half the book would weight by half the evidence.
    ///
    /// Falls back to [`Self::mid`] when both touches are sizeless, which is the honest
    /// answer: with no size there is no imbalance to lean on.
    pub fn microprice(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let total = bid.size + ask.size;
        if total <= Decimal::ZERO {
            return self.mid();
        }
        Some((bid.yes_price * ask.size + ask.yes_price * bid.size) / total)
    }

    /// Whether the combined book is crossed.
    ///
    /// Across YES and NO this is not merely a data glitch: `bid_YES + bid_NO > 1` is a
    /// genuine mintable arbitrage, and `ask_YES + ask_NO < 1` a mergeable one. The
    /// scanner looks for exactly this.
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => bid.yes_price >= ask.yes_price,
            _ => false,
        }
    }

    /// Walks the book to trade `size` of YES exposure, reporting what it actually costs.
    ///
    /// This is the liquidation-cost primitive. It reports partial reachability rather
    /// than inventing a price for size the book cannot absorb -- an unbounded exit is
    /// qualitatively different from an expensive one and must not be rounded into a
    /// large number, because a large number would drag the risk score into the band
    /// that market-orders into the very book that by construction cannot take it.
    pub fn walk(&self, side: WalkSide, size: Qty, fees: pm_core::FeeSchedule) -> Walk {
        let levels = match side {
            WalkSide::SellYes => &self.bids,
            WalkSide::BuyYes => &self.asks,
        };

        let reference = self.mid();
        let mut remaining = size.get();
        let mut filled = Decimal::ZERO;
        let mut gross = Decimal::ZERO;
        let mut fee_total = Usdc::ZERO;
        let mut used = Vec::new();
        let mut needs_onchain = false;

        for level in levels {
            if remaining <= Decimal::ZERO {
                break;
            }
            let take = remaining.min(level.size);
            if take <= Decimal::ZERO {
                continue;
            }

            gross += take * level.yes_price;
            filled += take;
            remaining -= take;
            // Only counts when *every* route to this level needs a transaction; if any
            // route avoids it, the walk can be executed without gas.
            needs_onchain |= level.routes.requires_onchain_leg();

            // Walking the book means crossing the spread, so every level here is a
            // taker fill. On a taker-only schedule this is the only place fees arise.
            if let Ok(price) = Price::new(level.yes_price, Tick::new(Decimal::new(1, 6)).unwrap())
                && let Ok(qty) = Qty::new(take)
            {
                fee_total += fees.charge(Liquidity::Taker, price, qty);
            }

            used.push(SyntheticLevel {
                yes_price: level.yes_price,
                size: take,
                routes: level.routes,
            });
        }

        // Slippage against the midpoint, which is the honest measure of what crossing
        // costs over and above the theoretical fair value.
        let slippage = match reference {
            Some(mid) if filled > Decimal::ZERO => {
                let signed = match side {
                    // Selling below mid is a cost.
                    WalkSide::SellYes => filled * mid - gross,
                    // Buying above mid is a cost.
                    WalkSide::BuyYes => gross - filled * mid,
                };
                Usdc::from_decimal(signed.max(Decimal::ZERO), Rounding::AgainstUs)
            }
            _ => Usdc::ZERO,
        };

        Walk {
            requested: size,
            filled: Qty::clamped(filled),
            gross: Usdc::from_decimal(gross, Rounding::AgainstUs),
            slippage,
            fees: fee_total,
            levels: used,
            needs_onchain_leg: needs_onchain,
        }
    }
}

/// Which direction of YES exposure a walk trades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkSide {
    /// Shed YES exposure: hits bids.
    SellYes,
    /// Acquire YES exposure: lifts asks.
    BuyYes,
}

/// The result of walking the combined book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walk {
    pub requested: Qty,
    /// How much the book could actually absorb. Less than `requested` means the exit
    /// is **unbounded**, not merely expensive.
    pub filled: Qty,
    /// Total cash exchanged, before fees.
    pub gross: Usdc,
    /// Cost relative to the midpoint. The economically meaningful number.
    pub slippage: Usdc,
    pub fees: Usdc,
    pub levels: Vec<SyntheticLevel>,
    /// Whether any level used requires an on-chain transaction, and therefore gas.
    pub needs_onchain_leg: bool,
}

impl Walk {
    /// Whether the book absorbed everything asked of it.
    pub fn is_complete(&self) -> bool {
        self.filled >= self.requested
    }

    /// Fraction of the requested size the book could reach, in `[0, 1]`.
    pub fn reachable_fraction(&self) -> Decimal {
        if self.requested.is_zero() {
            return Decimal::ONE;
        }
        (self.filled.get() / self.requested.get()).min(Decimal::ONE)
    }

    /// Total cost of crossing: slippage plus fees. Excludes gas, which the planner adds
    /// per on-chain leg because it is a fixed charge rather than a per-share one.
    pub fn crossing_cost(&self) -> Usdc {
        self.slippage + self.fees
    }

    /// Volume-weighted average price actually achieved.
    pub fn average_price(&self) -> Option<Decimal> {
        (!self.filled.is_zero()).then(|| self.gross.get() / self.filled.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDirection {
    /// Bids: best is highest.
    Descending,
    /// Asks: best is lowest.
    Ascending,
}

/// Accumulates levels by price, keeping shared and basket liquidity distinct.
#[derive(Debug, Default)]
struct Coalescer {
    /// `price -> (shared_size, basket_size, routes)`. A `BTreeMap` so the output is a
    /// deterministic function of the input, never of hash order.
    levels: BTreeMap<Decimal, (Decimal, Decimal, RouteSet)>,
}

impl Coalescer {
    /// Records liquidity from the unified book, reached via `route`.
    ///
    /// Takes the **maximum**, not the sum: the direct and mirrored views are the same
    /// resting orders presented twice, so adding them would report double the real
    /// depth. `max` also degrades correctly if the two views ever disagree, which would
    /// mean one of them is momentarily stale.
    fn add_shared(&mut self, price: Decimal, size: Decimal, route: Route) {
        if size <= Decimal::ZERO || price <= Decimal::ZERO || price >= Decimal::ONE {
            return;
        }
        let entry = self
            .levels
            .entry(price)
            .or_insert((Decimal::ZERO, Decimal::ZERO, RouteSet::EMPTY));
        entry.0 = entry.0.max(size);
        entry.2.insert(route);
    }

    fn into_sorted(self, direction: SortDirection) -> Vec<SyntheticLevel> {
        let mut levels: Vec<_> = self
            .levels
            .into_iter()
            .map(|(yes_price, (shared, basket, routes))| SyntheticLevel {
                yes_price,
                size: shared + basket,
                routes,
            })
            .filter(|level| level.size > Decimal::ZERO)
            .collect();
        sort_levels(&mut levels, direction);
        levels
    }
}

/// Sorts levels best-first.
///
/// Price is the only ordering key; since levels are coalesced there is at most one
/// entry per price, so no tiebreak is needed and the result is unambiguous.
fn sort_levels(levels: &mut [SyntheticLevel], direction: SortDirection) {
    levels.sort_by(|a, b| {
        let ordering = a
            .yes_price
            .partial_cmp(&b.yes_price)
            .unwrap_or(Ordering::Equal);
        match direction {
            SortDirection::Ascending => ordering,
            SortDirection::Descending => ordering.reverse(),
        }
    });
}

#[cfg(test)]
mod tests {
    use pm_core::FeeSchedule;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::book::BookSnapshot;

    fn book(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> OrderBook {
        let render = |levels: &[(&str, &str)]| {
            levels
                .iter()
                .map(|(price, size)| format!(r#"{{"price":"{price}","size":"{size}"}}"#))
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

    fn market() -> MarketIndex {
        MarketIndex(0)
    }

    /// Builds the YES/NO pair the way the venue really presents them: one unified book
    /// mirrored into both token views. Verified against live data -- the reflected NO
    /// book is byte-identical to the YES book.
    fn mirrored(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> (OrderBook, OrderBook) {
        let complement = |price: &str| {
            (Decimal::ONE - price.parse::<Decimal>().unwrap()).normalize().to_string()
        };
        // A YES bid at p is a NO ask at 1-p; a YES ask at p is a NO bid at 1-p.
        let no_asks: Vec<(String, String)> = bids
            .iter()
            .map(|(p, s)| (complement(p), (*s).to_owned()))
            .collect();
        let no_bids: Vec<(String, String)> = asks
            .iter()
            .map(|(p, s)| (complement(p), (*s).to_owned()))
            .collect();
        fn borrow(v: &[(String, String)]) -> Vec<(&str, &str)> {
            v.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect()
        }
        (
            book(bids, asks),
            book(&borrow(&no_bids), &borrow(&no_asks)),
        )
    }

    #[test]
    fn mirrored_liquidity_is_coalesced_not_double_counted() {
        // THE correctness property of this module. The venue presents one book twice;
        // summing the views would report double the real depth and the liquidation walk
        // would promise an exit the book cannot provide.
        let (yes, no) = mirrored(&[("0.81", "1833.62")], &[("0.82", "11561.41")]);
        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);

        assert_eq!(combined.bids().len(), 1, "one price, one level");
        let bid = combined.best_bid().unwrap();
        assert_eq!(bid.yes_price, dec!(0.81));
        assert_eq!(
            bid.size,
            dec!(1833.62),
            "size must be the real depth, not twice it"
        );

        // But both routes are recorded, because both genuinely reach it.
        assert!(bid.routes.contains(Route::Direct));
        assert!(bid.routes.contains(Route::MirrorMerge));
        assert_eq!(bid.route(), Some(Route::Direct));
    }

    #[test]
    fn a_mirrored_market_has_the_same_depth_as_its_direct_book() {
        // Follows from the above: on this venue the combined book is the direct book
        // with route annotations, never deeper.
        let (yes, no) = mirrored(
            &[("0.81", "100"), ("0.80", "200")],
            &[("0.82", "150"), ("0.83", "250")],
        );
        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);

        let direct_bid_depth: Decimal = yes.top_bids(10).map(|l| l.size).sum();
        let combined_bid_depth: Decimal = combined.bids().iter().map(|l| l.size).sum();
        assert_eq!(combined_bid_depth, direct_bid_depth);
        assert_eq!(combined.spread(), yes.spread());
    }

    #[test]
    fn the_mirror_is_what_makes_selling_possible_without_inventory() {
        // The real value of the route set: shedding YES exposure by *buying* NO locks
        // collateral instead of requiring shares, which is the only way to show that
        // side at all before any fill has happened.
        let (yes, no) = mirrored(&[("0.81", "100")], &[("0.82", "100")]);
        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);

        let bid = combined.best_bid().unwrap();
        assert!(
            bid.routes.can_trade_without_inventory(),
            "MirrorMerge must be available as the no-shorting escape hatch"
        );
        // And it does not *force* gas, because Direct is also available.
        assert!(!bid.routes.requires_onchain_leg());
    }

    #[test]
    fn where_the_views_disagree_the_larger_is_taken_not_the_sum() {
        // Should not happen on this venue, but if one view is momentarily stale, `max`
        // degrades correctly where `sum` would fabricate depth.
        let yes = book(&[("0.80", "100")], &[("0.84", "10")]);
        let no = book(&[("0.16", "10")], &[("0.20", "60")]); // NO ask 0.20 -> YES bid 0.80 x 60

        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        let bid = combined.best_bid().unwrap();

        assert_eq!(bid.yes_price, dec!(0.80));
        assert_eq!(bid.size, dec!(100), "max(100, 60), never 160");
    }

    #[test]
    fn a_missing_no_book_degrades_to_the_direct_book() {
        let yes = book(&[("0.80", "100")], &[("0.84", "100")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);

        let bid = combined.best_bid().unwrap();
        assert_eq!(bid.route(), Some(Route::Direct));
        assert_eq!(bid.yes_price, dec!(0.80));
        assert_eq!(combined.bids().len(), 1);
        // Without the NO view there is no inventory-free way to sell.
        assert!(!bid.routes.can_trade_without_inventory());
    }

    #[test]
    fn an_entirely_absent_market_yields_an_empty_book_not_a_panic() {
        let combined = SyntheticBook::build(market(), None, None, 10);
        assert!(combined.best_bid().is_none());
        assert!(combined.best_ask().is_none());
        assert!(combined.mid().is_none());
        assert!(!combined.is_crossed());
    }

    #[test]
    fn a_crossed_combined_book_is_a_real_mint_arbitrage() {
        // bid_YES 0.62 + bid_NO 0.39 = 1.01 > 1: both buyers can be filled by minting
        // a complete set, and someone is paying a cent for the privilege.
        let yes = book(&[("0.62", "100")], &[("0.99", "1")]);
        let no = book(&[("0.39", "100")], &[("0.99", "1")]);

        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        assert!(combined.is_crossed());
        assert_eq!(combined.best_bid().unwrap().yes_price, dec!(0.62));
        assert_eq!(combined.best_ask().unwrap().yes_price, dec!(0.61)); // 1 - 0.39
    }

    #[test]
    fn levels_are_ordered_best_first_with_one_entry_per_price() {
        let (yes, no) = mirrored(
            &[("0.80", "10"), ("0.78", "10"), ("0.79", "10")],
            &[("0.84", "10"), ("0.83", "10")],
        );
        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);

        let bid_prices: Vec<_> = combined.bids().iter().map(|l| l.yes_price).collect();
        assert_eq!(bid_prices, vec![dec!(0.80), dec!(0.79), dec!(0.78)]);

        let ask_prices: Vec<_> = combined.asks().iter().map(|l| l.yes_price).collect();
        assert_eq!(ask_prices, vec![dec!(0.83), dec!(0.84)]);

        // Coalescing means at most one entry per price, so the ordering is total
        // without needing a tiebreak at all.
        let mut deduped = bid_prices.clone();
        deduped.dedup();
        assert_eq!(deduped, bid_prices);
    }

    #[test]
    fn identical_inputs_produce_an_identical_book() {
        // Determinism: a plan must be a byte-identical function of its inputs.
        let (yes, no) = mirrored(&[("0.81", "10"), ("0.80", "20")], &[("0.82", "30")]);
        let a = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        let b = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        assert_eq!(a, b);
    }

    #[test]
    fn the_route_set_prefers_direct_and_reports_gas_honestly() {
        let mut routes = RouteSet::single(Route::MirrorMerge);
        assert!(routes.requires_onchain_leg(), "only a gas route is available");
        assert!(routes.can_trade_without_inventory());

        routes.insert(Route::Direct);
        assert_eq!(routes.preferred(), Some(Route::Direct));
        assert!(
            !routes.requires_onchain_leg(),
            "a gas-free route exists, so gas is not required"
        );
        assert_eq!(routes.iter().count(), 2);

        assert!(RouteSet::EMPTY.is_empty());
        assert!(!RouteSet::EMPTY.requires_onchain_leg());
    }

    #[test]
    fn walking_consumes_levels_best_first_and_reports_slippage() {
        let yes = book(&[("0.80", "100"), ("0.78", "100")], &[("0.84", "100")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);
        // mid = (0.80 + 0.84) / 2 = 0.82

        let walk = combined.walk(
            WalkSide::SellYes,
            Qty::new(dec!(150)).unwrap(),
            FeeSchedule::ZERO,
        );

        assert!(walk.is_complete());
        assert_eq!(walk.filled.get(), dec!(150));
        // 100 @ 0.80 + 50 @ 0.78 = 80 + 39
        assert_eq!(walk.gross.get(), dec!(119));
        // Against a mid of 0.82 the fair proceeds would be 123, so slippage is 4.
        assert_eq!(walk.slippage.get(), dec!(4));
        assert_eq!(walk.levels.len(), 2);
        assert!(!walk.needs_onchain_leg);
    }

    #[test]
    fn an_exit_the_book_cannot_absorb_is_reported_as_partial_not_as_expensive() {
        // The distinction that keeps the risk engine from market-ordering into a book
        // that by construction cannot take the size.
        let yes = book(&[("0.80", "10")], &[("0.84", "10")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);

        let walk = combined.walk(
            WalkSide::SellYes,
            Qty::new(dec!(1000)).unwrap(),
            FeeSchedule::ZERO,
        );

        assert!(!walk.is_complete());
        assert_eq!(walk.filled.get(), dec!(10));
        assert_eq!(walk.reachable_fraction(), dec!(0.01));
    }

    #[test]
    fn walking_a_mirrored_level_flags_the_on_chain_leg_it_requires() {
        // Exiting via the NO book means buying NO and merging, which costs gas. The
        // planner needs to know before it compares routes.
        let yes = book(&[("0.50", "1")], &[("0.99", "1")]);
        let no = book(&[("0.01", "1")], &[("0.10", "100")]);

        let combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        let walk = combined.walk(
            WalkSide::SellYes,
            Qty::new(dec!(50)).unwrap(),
            FeeSchedule::ZERO,
        );

        // 1 - 0.10 = 0.90 beats the direct bid of 0.50 by a mile, and the only route
        // to it is through the NO book, so the walk must flag the gas cost.
        assert_eq!(walk.levels[0].route(), Some(Route::MirrorMerge));
        assert!(walk.needs_onchain_leg);
    }

    #[test]
    fn fees_are_charged_as_taker_because_walking_means_crossing() {
        let yes = book(&[("0.50", "100")], &[("0.52", "100")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);
        let fees = FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25));

        let walk = combined.walk(WalkSide::SellYes, Qty::new(dec!(100)).unwrap(), fees);

        // 0.04 * min(0.5, 0.5) * 100 = 2
        assert_eq!(walk.fees.get(), dec!(2));
        assert_eq!(walk.crossing_cost(), walk.slippage + walk.fees);
    }

    #[test]
    fn average_price_reflects_what_was_actually_paid() {
        let yes = book(&[("0.80", "100"), ("0.70", "100")], &[("0.90", "10")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);

        let walk = combined.walk(
            WalkSide::SellYes,
            Qty::new(dec!(200)).unwrap(),
            FeeSchedule::ZERO,
        );
        assert_eq!(walk.average_price(), Some(dec!(0.75)));
    }

    #[test]
    fn the_complement_basket_route_can_be_added_and_sorts_in_correctly() {
        let yes = book(&[("0.70", "10")], &[("0.90", "10")]);
        let mut combined = SyntheticBook::build(market(), Some(&yes), None, 10);

        combined.add_complement_basket(dec!(0.75), dec!(25));

        let best = combined.best_bid().unwrap();
        assert_eq!(best.yes_price, dec!(0.75));
        assert_eq!(best.route(), Some(Route::ComplementBasket));
        assert!(!best.routes.requires_onchain_leg());
        assert!(best.routes.can_trade_without_inventory());
    }

    #[test]
    fn basket_liquidity_adds_to_depth_because_it_is_genuinely_separate() {
        // Unlike the mirrored view, the complement basket sits on *other* markets'
        // books, so it is real additional size rather than the same orders again.
        let (yes, no) = mirrored(&[("0.80", "100")], &[("0.84", "100")]);
        let mut combined = SyntheticBook::build(market(), Some(&yes), Some(&no), 10);
        assert_eq!(combined.best_bid().unwrap().size, dec!(100));

        combined.add_complement_basket(dec!(0.80), dec!(40));

        let bid = combined.best_bid().unwrap();
        assert_eq!(bid.size, dec!(140), "basket size adds; mirrored size does not");
        assert!(bid.routes.contains(Route::Direct));
        assert!(bid.routes.contains(Route::ComplementBasket));
        assert_eq!(combined.bids().len(), 1);
    }

    #[test]
    fn routes_declare_whether_they_need_inventory_or_gas() {
        // The no-shorting constraint cares about the first; the economics gate the second.
        assert!(!Route::Direct.sells_without_inventory());
        assert!(Route::MirrorMerge.sells_without_inventory());

        assert!(!Route::Direct.needs_onchain_leg());
        assert!(Route::MirrorMerge.needs_onchain_leg());
        assert!(Route::MirrorSplit.needs_onchain_leg());
    }

    #[test]
    fn walking_zero_size_is_a_no_op() {
        let yes = book(&[("0.80", "100")], &[("0.84", "100")]);
        let combined = SyntheticBook::build(market(), Some(&yes), None, 10);

        let walk = combined.walk(WalkSide::SellYes, Qty::ZERO, FeeSchedule::ZERO);
        assert!(walk.is_complete());
        assert_eq!(walk.filled, Qty::ZERO);
        assert_eq!(walk.crossing_cost(), Usdc::ZERO);
        assert_eq!(walk.reachable_fraction(), Decimal::ONE);
    }
}
