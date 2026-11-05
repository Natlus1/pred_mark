//! Exact money types.
//!
//! Everything here is `rust_decimal::Decimal`. No `f64` may reach a price, a size, a
//! reservation, or a risk-limit comparison. The linear program in the flattening
//! planner is the single exception, and its output is snapped and then *recomputed*
//! in `Decimal` before it can become an order.
//!
//! The units are distinct newtypes so that multiplying a price by a price, or adding
//! a quantity to a dollar amount, is a compile error rather than a silent bug.

use std::{fmt, ops};

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// USDC has six decimal places on Polygon. Amounts are quantised to this before they
/// are ever compared to a venue-reported balance.
pub const USDC_SCALE: u32 = 6;

/// The smallest conditional-token unit the CTF contract will transfer or burn.
/// Merge and redeem sizes are floored to this; the residue is unmergeable dust.
pub const CTF_SCALE: u32 = 6;

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum MoneyError {
    #[error("price {0} is outside the open interval (0, 1)")]
    PriceOutOfBounds(Decimal),
    #[error("price {price} is not a multiple of tick {tick}")]
    PriceOffTick { price: Decimal, tick: Decimal },
    #[error("quantity {0} is negative")]
    NegativeQty(Decimal),
    #[error("tick {0} must be strictly positive")]
    InvalidTick(Decimal),
    #[error("lot {0} must be strictly positive")]
    InvalidLot(Decimal),
    /// Snapping pushed the price out of `(0, 1)`. Happens at the extremes: a bid of
    /// 0.005 snapped down to a 0.01 tick is zero, which is not a tradeable price.
    #[error("snapping {raw} to tick {tick} left no valid price")]
    SnapUnrepresentable { raw: Decimal, tick: Decimal },
}

// ---------------------------------------------------------------------------
// Price
// ---------------------------------------------------------------------------

/// A price in the open interval `(0, 1)`, already aligned to its market's tick.
///
/// Invalid prices are unrepresentable: the only constructors validate bounds and tick
/// alignment, so no code downstream of the pre-trade gate needs to re-check.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Price(Decimal);

impl Price {
    /// Constructs a price, requiring it to already sit on the tick grid.
    pub fn new(raw: Decimal, tick: Tick) -> Result<Self, MoneyError> {
        if raw <= Decimal::ZERO || raw >= Decimal::ONE {
            return Err(MoneyError::PriceOutOfBounds(raw));
        }
        if !(raw % tick.get()).is_zero() {
            return Err(MoneyError::PriceOffTick {
                price: raw,
                tick: tick.get(),
            });
        }
        Ok(Self(raw.normalize()))
    }

    /// Snaps a raw price onto the tick grid, rounding **toward the passive side**.
    ///
    /// Bids round down and asks round up, so snapping can never make a quote more
    /// aggressive than the strategy asked for. Rounding the other way would silently
    /// cross a spread the strategy deliberately left.
    pub fn snap(raw: Decimal, tick: Tick, side: PassiveSide) -> Result<Self, MoneyError> {
        let t = tick.get();
        let steps = raw / t;
        let snapped = match side {
            PassiveSide::Bid => steps.floor() * t,
            PassiveSide::Ask => steps.ceil() * t,
        };
        if snapped <= Decimal::ZERO || snapped >= Decimal::ONE {
            return Err(MoneyError::SnapUnrepresentable { raw, tick: t });
        }
        Self::new(snapped, tick)
    }

    /// `1 - p`, exact. This is the YES/NO reflection: a NO price of `q` is a YES price
    /// of `1 - q`, which is the whole basis of the synthetic combined book and of the
    /// self-cross gate.
    pub fn complement(self) -> Self {
        // Safe without re-validating: p in (0,1) implies 1-p in (0,1), and if p sits on
        // a tick that divides 1 then so does 1-p. Every Polymarket tick (0.1, 0.01,
        // 0.001) divides 1 exactly.
        Self((Decimal::ONE - self.0).normalize())
    }

    pub fn get(self) -> Decimal {
        self.0
    }

    /// Distance from `self` to `other`, always non-negative.
    pub fn distance(self, other: Self) -> Decimal {
        (self.0 - other.0).abs()
    }

    /// How many ticks separate two prices. Used by the quote differ's replace threshold.
    pub fn ticks_from(self, other: Self, tick: Tick) -> Decimal {
        (self.distance(other) / tick.get()).round_dp(0)
    }

    /// The notional value of `qty` shares at this price, rounded to USDC precision.
    ///
    /// `rounding` decides which way the half-cent goes, and callers must choose
    /// deliberately: a reservation rounds [`Rounding::AgainstUs`], a release rounds
    /// [`Rounding::ForUs`]. The residual accrues as unreserved slack, which is the safe
    /// direction.
    pub fn notional(self, qty: Qty, rounding: Rounding) -> Usdc {
        Usdc::from_decimal(self.0 * qty.get(), rounding)
    }
}

impl fmt::Debug for Price {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl fmt::Display for Price {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Which way a price should be snapped so the result is no more aggressive than asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassiveSide {
    /// Round down: a resting buy.
    Bid,
    /// Round up: a resting sell.
    Ask,
}

impl From<super::ids::Side> for PassiveSide {
    fn from(side: super::ids::Side) -> Self {
        match side {
            super::ids::Side::Buy => Self::Bid,
            super::ids::Side::Sell => Self::Ask,
        }
    }
}

// ---------------------------------------------------------------------------
// Tick, Qty, Grid
// ---------------------------------------------------------------------------

/// The minimum price increment of one market. Polymarket uses 0.01 for most markets
/// and 0.001 for those trading near 0 or 1.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Tick(Decimal);

impl Tick {
    pub fn new(raw: Decimal) -> Result<Self, MoneyError> {
        if raw <= Decimal::ZERO || raw >= Decimal::ONE {
            return Err(MoneyError::InvalidTick(raw));
        }
        Ok(Self(raw.normalize()))
    }

    pub fn get(self) -> Decimal {
        self.0
    }
}

impl fmt::Debug for Tick {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "tick({})", self.0)
    }
}

/// A share quantity. Non-negative by construction; direction lives in [`Side`], never
/// in the sign of a quantity.
///
/// [`Side`]: super::ids::Side
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Qty(Decimal);

impl Qty {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub fn new(raw: Decimal) -> Result<Self, MoneyError> {
        if raw.is_sign_negative() && !raw.is_zero() {
            return Err(MoneyError::NegativeQty(raw));
        }
        Ok(Self(raw.normalize()))
    }

    /// Clamps a possibly-negative value to zero. For arithmetic that cannot meaningfully
    /// go below zero (remaining size, free inventory) and where the negative branch is
    /// already handled by an explicit overdraft field.
    pub fn clamped(raw: Decimal) -> Self {
        Self(raw.max(Decimal::ZERO).normalize())
    }

    /// Floors to the CTF transfer unit. Merge and redeem sizes must pass through this;
    /// the discarded residue is unmergeable dust.
    pub fn floor_to_ctf_unit(self) -> Self {
        Self(self.0.round_dp_with_strategy(CTF_SCALE, RoundingStrategy::ToZero))
    }

    /// Floors to a market's size increment. Order sizes always round **down**, so we
    /// can never over-trade relative to what the strategy or planner intended.
    pub fn floor_to_lot(self, lot: Decimal) -> Self {
        if lot <= Decimal::ZERO {
            return self;
        }
        Self(((self.0 / lot).floor() * lot).normalize())
    }

    pub fn get(self) -> Decimal {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    pub fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    pub fn max(self, other: Self) -> Self {
        Self(self.0.max(other.0))
    }

    /// Saturating subtraction. Quantities cannot go negative, and every caller that
    /// cares about the shortfall tracks it explicitly as an overdraft instead.
    pub fn saturating_sub(self, other: Self) -> Self {
        Self((self.0 - other.0).max(Decimal::ZERO))
    }
}

impl ops::Add for Qty {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0 + rhs.0)
    }
}

impl ops::AddAssign for Qty {
    fn add_assign(&mut self, rhs: Self) {
        self.0 += rhs.0;
    }
}

impl fmt::Debug for Qty {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl fmt::Display for Qty {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// The price and size grid of one market, plus its order-size floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    pub tick: Tick,
    /// Size increment. Polymarket currently quantises shares to 0.01.
    pub lot: Decimal,
    /// Smallest order the venue will accept, in shares.
    pub min_size: Qty,
}

impl Grid {
    pub fn new(tick: Tick, lot: Decimal, min_size: Qty) -> Result<Self, MoneyError> {
        if lot <= Decimal::ZERO {
            return Err(MoneyError::InvalidLot(lot));
        }
        Ok(Self {
            tick,
            lot,
            min_size,
        })
    }

    /// Snaps a size onto the grid and reports whether it survives the venue minimum.
    ///
    /// Returns `None` when the snapped size is below `min_size`. Callers must treat
    /// that as "this leg cannot be sent" and accumulate it into the plan's irreducible
    /// residual -- *not* round it up, which would over-trade.
    pub fn snap_size(&self, qty: Qty) -> Option<Qty> {
        let snapped = qty.floor_to_lot(self.lot);
        (snapped >= self.min_size && !snapped.is_zero()).then_some(snapped)
    }
}

// ---------------------------------------------------------------------------
// Usdc
// ---------------------------------------------------------------------------

/// Which way to round when a value cannot be represented exactly.
///
/// There is no "nearest" option on purpose. Every rounding decision in this system has
/// a safe direction, and naming it at the call site is how that stays auditable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// Round so the result is larger / more expensive. Reservations, fees, costs.
    AgainstUs,
    /// Round so the result is smaller / cheaper. Releases, proceeds, benefits.
    ForUs,
}

/// A signed USDC amount at six decimal places.
///
/// Signed, unlike [`Qty`], because cash legitimately goes both ways: the `cash` term in
/// a payoff vector is negative after a buy.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Usdc(Decimal);

impl Usdc {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub fn from_decimal(raw: Decimal, rounding: Rounding) -> Self {
        let strategy = match rounding {
            Rounding::AgainstUs => RoundingStrategy::AwayFromZero,
            Rounding::ForUs => RoundingStrategy::ToZero,
        };
        Self(raw.round_dp_with_strategy(USDC_SCALE, strategy).normalize())
    }

    /// Exact construction for values already at or below USDC precision, such as a
    /// venue-reported balance. Panics in debug if precision would be lost, because a
    /// silent truncation of a balance is a reconciliation bug waiting to happen.
    pub fn exact(raw: Decimal) -> Self {
        debug_assert!(
            raw.round_dp_with_strategy(USDC_SCALE, RoundingStrategy::ToZero) == raw,
            "Usdc::exact lost precision on {raw}; use from_decimal with an explicit rounding"
        );
        Self(raw.normalize())
    }

    pub fn get(self) -> Decimal {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    pub fn abs(self) -> Self {
        Self(self.0.abs())
    }

    pub fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }

    pub fn max(self, other: Self) -> Self {
        Self(self.0.max(other.0))
    }
}

impl ops::Add for Usdc {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0 + rhs.0)
    }
}

impl ops::Sub for Usdc {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self(self.0 - rhs.0)
    }
}

impl ops::Neg for Usdc {
    type Output = Self;
    fn neg(self) -> Self {
        Self(-self.0)
    }
}

impl ops::AddAssign for Usdc {
    fn add_assign(&mut self, rhs: Self) {
        self.0 += rhs.0;
    }
}

impl ops::SubAssign for Usdc {
    fn sub_assign(&mut self, rhs: Self) {
        self.0 -= rhs.0;
    }
}

impl std::iter::Sum for Usdc {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::ZERO, |acc, value| acc + value)
    }
}

impl fmt::Debug for Usdc {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "${}", self.0)
    }
}

impl fmt::Display for Usdc {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:.*}", USDC_SCALE as usize, self.0)
    }
}

// ---------------------------------------------------------------------------
// Fees
// ---------------------------------------------------------------------------

/// Polymarket's per-market fee schedule, as published on the Gamma `feeSchedule` field.
///
/// Observed live shape (politics markets, Nov 2026):
///
/// ```json
/// { "exponent": 1, "rate": 0.04, "takerOnly": true, "rebateRate": 0.25 }
/// ```
///
/// The fee is symmetric about the midpoint and vanishes at the extremes:
///
/// ```text
/// fee = rate * min(p, 1 - p)^exponent * size
/// ```
///
/// Two properties matter enormously for this strategy:
///
/// * **`taker_only` means makers pay nothing.** Resting liquidity -- the primary mode
///   here -- is fee-free, and only the opportunistic marketable lift pays. The
///   flattening planner's economics gate therefore sees a genuinely large cost
///   difference between passive and aggressive unwinds, which is the correct incentive.
/// * The rate is **not** a constant in this codebase. It is read per market from the
///   venue and re-confirmed per fill, because Polymarket has changed it, and a maker
///   quoting against a stale fee assumption quotes straight through its own edge.
///
/// The exact exponent semantics are inferred from the published field rather than from
/// documentation, so [`FeeSchedule::charge`] must be validated against real fill data
/// before trading live. It is deliberately conservative in the meantime: see
/// [`FeeSchedule::charge`] on the rebate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeeSchedule {
    /// Whether fees apply at all (`feesEnabled`).
    pub enabled: bool,
    /// Base rate, e.g. `0.04`.
    pub rate: Decimal,
    /// Exponent applied to `min(p, 1-p)`. Currently 1 everywhere observed.
    pub exponent: u32,
    /// When true, only the aggressing side pays.
    pub taker_only: bool,
    /// Fraction of the fee returned as a rebate. Deliberately **not** netted off cost
    /// estimates -- see [`FeeSchedule::charge`].
    pub rebate_rate: Decimal,
}

impl FeeSchedule {
    /// A zero schedule, for markets with fees disabled and for tests.
    pub const ZERO: Self = Self {
        enabled: false,
        rate: Decimal::ZERO,
        exponent: 1,
        taker_only: true,
        rebate_rate: Decimal::ZERO,
    };

    pub fn new(rate: Decimal, exponent: u32, taker_only: bool, rebate_rate: Decimal) -> Self {
        Self {
            enabled: true,
            rate,
            exponent,
            taker_only,
            rebate_rate,
        }
    }

    /// Gross fee charged on a fill, always rounded against us.
    ///
    /// The rebate is **not** subtracted. Two reasons: it is paid on a separate schedule
    /// rather than netted at fill time, and every consumer of this function is deciding
    /// whether an action is worth its cost. Counting a rebate we have not received, in
    /// the denominator of an "is this trade economic" test, is how a planner talks
    /// itself into an unprofitable unwind. [`Self::expected_rebate`] is available
    /// separately for P&L attribution, where optimism is harmless.
    ///
    /// Rounding up matters disproportionately: fees shrink toward the extremes, and a
    /// market maker's tail inventory is exactly where prices sit near 0 or 1, so a model
    /// that rounds down systematically understates the cost of the exits that hurt most.
    pub fn charge(self, liquidity: Liquidity, price: Price, qty: Qty) -> Usdc {
        if !self.enabled || qty.is_zero() || self.rate.is_zero() {
            return Usdc::ZERO;
        }
        if self.taker_only && liquidity == Liquidity::Maker {
            return Usdc::ZERO;
        }

        let p = price.get();
        let distance_from_extreme = p.min(Decimal::ONE - p);
        let shaped = match self.exponent {
            0 => Decimal::ONE,
            1 => distance_from_extreme,
            n => {
                let mut acc = distance_from_extreme;
                for _ in 1..n {
                    acc *= distance_from_extreme;
                }
                acc
            }
        };

        Usdc::from_decimal(self.rate * shaped * qty.get(), Rounding::AgainstUs)
    }

    /// Rebate we expect to receive back on a charged fee. Rounded *for* us, i.e.
    /// pessimistically, for the same reason the charge is rounded against us.
    pub fn expected_rebate(self, fee: Usdc) -> Usdc {
        if !self.enabled || self.rebate_rate.is_zero() {
            return Usdc::ZERO;
        }
        Usdc::from_decimal(fee.get() * self.rebate_rate, Rounding::ForUs)
    }

    /// Whether resting liquidity is free on this market. Drives whether the quote engine
    /// needs a fee term in its edge calculation at all.
    pub fn makers_are_free(self) -> bool {
        !self.enabled || self.rate.is_zero() || self.taker_only
    }
}

/// Whether we provided or removed liquidity on a fill. Determines which fee rate applies
/// and, in the paper venue, which side of the queue model produced the fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liquidity {
    Maker,
    Taker,
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn tick() -> Tick {
        Tick::new(dec!(0.01)).unwrap()
    }

    #[test]
    fn prices_must_be_strictly_inside_zero_and_one() {
        assert!(Price::new(dec!(0), tick()).is_err());
        assert!(Price::new(dec!(1), tick()).is_err());
        assert!(Price::new(dec!(-0.5), tick()).is_err());
        assert!(Price::new(dec!(1.5), tick()).is_err());
        assert!(Price::new(dec!(0.81), tick()).is_ok());
    }

    #[test]
    fn prices_must_sit_on_the_tick_grid() {
        assert!(Price::new(dec!(0.815), tick()).is_err());
        let fine = Tick::new(dec!(0.001)).unwrap();
        assert!(Price::new(dec!(0.815), fine).is_ok());
    }

    #[test]
    fn snapping_never_makes_a_quote_more_aggressive() {
        // A bid rounds down, away from the ask.
        let bid = Price::snap(dec!(0.8149), tick(), PassiveSide::Bid).unwrap();
        assert_eq!(bid.get(), dec!(0.81));
        // An ask rounds up, away from the bid.
        let ask = Price::snap(dec!(0.8151), tick(), PassiveSide::Ask).unwrap();
        assert_eq!(ask.get(), dec!(0.82));
    }

    #[test]
    fn snapping_at_the_extremes_fails_rather_than_producing_an_untradeable_price() {
        assert!(matches!(
            Price::snap(dec!(0.005), tick(), PassiveSide::Bid),
            Err(MoneyError::SnapUnrepresentable { .. })
        ));
        assert!(matches!(
            Price::snap(dec!(0.995), tick(), PassiveSide::Ask),
            Err(MoneyError::SnapUnrepresentable { .. })
        ));
    }

    #[test]
    fn complement_is_exact_and_involutive() {
        let yes = Price::new(dec!(0.81), tick()).unwrap();
        let no = yes.complement();
        assert_eq!(no.get(), dec!(0.19));
        assert_eq!(no.complement(), yes);

        // The identity the whole synthetic-book model rests on.
        assert_eq!(yes.get() + no.get(), Decimal::ONE);
    }

    #[test]
    fn notional_rounds_in_the_direction_the_caller_names() {
        let price = Price::new(dec!(0.333), Tick::new(dec!(0.001)).unwrap()).unwrap();
        let qty = Qty::new(dec!(1.0000005)).unwrap();

        let reserved = price.notional(qty, Rounding::AgainstUs);
        let released = price.notional(qty, Rounding::ForUs);
        assert!(
            reserved >= released,
            "reserving must never under-reserve: {reserved} < {released}"
        );
    }

    #[test]
    fn sizes_floor_to_the_lot_and_respect_the_venue_minimum() {
        let grid = Grid::new(tick(), dec!(0.01), Qty::new(dec!(5)).unwrap()).unwrap();

        // Floors rather than rounds, so we never over-trade.
        assert_eq!(
            grid.snap_size(Qty::new(dec!(10.019)).unwrap()),
            Some(Qty::new(dec!(10.01)).unwrap())
        );
        // Below the venue minimum there is no legal order; the caller must not round up.
        assert_eq!(grid.snap_size(Qty::new(dec!(4.99)).unwrap()), None);
        assert_eq!(grid.snap_size(Qty::ZERO), None);
    }

    #[test]
    fn ticks_from_measures_quote_staleness_in_grid_units() {
        let a = Price::new(dec!(0.81), tick()).unwrap();
        let b = Price::new(dec!(0.85), tick()).unwrap();
        assert_eq!(a.ticks_from(b, tick()), dec!(4));
        assert_eq!(b.ticks_from(a, tick()), dec!(4));
    }

    /// The live politics schedule observed on Gamma in Nov 2026.
    fn live_schedule() -> FeeSchedule {
        FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25))
    }

    #[test]
    fn fees_are_symmetric_about_the_midpoint_and_vanish_at_the_extremes() {
        let fine = Tick::new(dec!(0.001)).unwrap();
        let qty = Qty::new(dec!(100)).unwrap();
        let fees = live_schedule();

        let at_mid = fees.charge(Liquidity::Taker, Price::new(dec!(0.5), fine).unwrap(), qty);
        let low = fees.charge(Liquidity::Taker, Price::new(dec!(0.01), fine).unwrap(), qty);
        let high = fees.charge(Liquidity::Taker, Price::new(dec!(0.99), fine).unwrap(), qty);

        // 0.04 * 0.5 * 100
        assert_eq!(at_mid.get(), dec!(2));
        assert_eq!(low, high, "the schedule is symmetric about 0.5");
        assert!(low < at_mid, "fees shrink toward the extremes");
        // 0.04 * 0.01 * 100
        assert_eq!(low.get(), dec!(0.04));
    }

    #[test]
    fn taker_only_schedules_make_resting_liquidity_free() {
        // The single most important fee property for this strategy: passive quoting --
        // the primary mode -- costs nothing, so only the opportunistic lift pays.
        let fees = live_schedule();
        let price = Price::new(dec!(0.5), tick()).unwrap();
        let qty = Qty::new(dec!(100)).unwrap();

        assert_eq!(fees.charge(Liquidity::Maker, price, qty), Usdc::ZERO);
        assert!(fees.charge(Liquidity::Taker, price, qty) > Usdc::ZERO);
        assert!(fees.makers_are_free());
    }

    #[test]
    fn a_two_sided_schedule_charges_makers_too() {
        let fees = FeeSchedule::new(dec!(0.04), 1, false, Decimal::ZERO);
        let price = Price::new(dec!(0.5), tick()).unwrap();
        let qty = Qty::new(dec!(100)).unwrap();

        assert_eq!(fees.charge(Liquidity::Maker, price, qty).get(), dec!(2));
        assert!(!fees.makers_are_free());
    }

    #[test]
    fn the_rebate_is_never_netted_off_a_cost_estimate() {
        // Counting an unreceived rebate inside an "is this trade economic" test is how
        // a planner talks itself into an unprofitable unwind.
        let fees = live_schedule();
        let price = Price::new(dec!(0.5), tick()).unwrap();
        let qty = Qty::new(dec!(100)).unwrap();

        let gross = fees.charge(Liquidity::Taker, price, qty);
        assert_eq!(gross.get(), dec!(2), "charge must be gross of any rebate");
        assert_eq!(fees.expected_rebate(gross).get(), dec!(0.5)); // 25% of 2
    }

    #[test]
    fn exponents_above_one_shrink_the_fee_faster_toward_the_extremes() {
        let fine = Tick::new(dec!(0.001)).unwrap();
        let qty = Qty::new(dec!(100)).unwrap();
        let price = Price::new(dec!(0.25), fine).unwrap();

        let linear = FeeSchedule::new(dec!(0.04), 1, false, Decimal::ZERO);
        let squared = FeeSchedule::new(dec!(0.04), 2, false, Decimal::ZERO);

        assert_eq!(linear.charge(Liquidity::Taker, price, qty).get(), dec!(1)); // .04*.25*100
        assert_eq!(squared.charge(Liquidity::Taker, price, qty).get(), dec!(0.25)); // .04*.0625*100
    }

    #[test]
    fn disabled_fees_cost_nothing() {
        let qty = Qty::new(dec!(100)).unwrap();
        let price = Price::new(dec!(0.5), tick()).unwrap();

        assert_eq!(
            FeeSchedule::ZERO.charge(Liquidity::Taker, price, qty),
            Usdc::ZERO
        );
        assert!(FeeSchedule::ZERO.makers_are_free());
    }

    #[test]
    fn quantities_cannot_be_negative() {
        assert!(Qty::new(dec!(-1)).is_err());
        assert_eq!(
            Qty::new(dec!(5)).unwrap().saturating_sub(Qty::new(dec!(8)).unwrap()),
            Qty::ZERO
        );
    }
}
