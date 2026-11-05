//! The reservation ledger.
//!
//! Two resource pools behind one acquire/release protocol:
//!
//! * **collateral** -- USDC, locked by resting BUY orders;
//! * **inventory** -- ERC-1155 conditional tokens, locked by resting SELL orders.
//!
//! Its whole job is to make one thing impossible: **selling a token we do not own.**
//! Polymarket has no shorting, and an oversell is not a rejected order -- it is a
//! rejected order *plus* a book we are no longer quoting correctly plus a position we
//! no longer understand.
//!
//! # Why `min` of two position sources
//!
//! ```text
//! free_sellable = min(confirmed_chain, fill_inferred) - reserved_sells - overdraft
//! ```
//!
//! The two sources err in *opposite* directions, which is what makes the minimum the
//! right answer rather than merely a cautious one:
//!
//! * `confirmed_chain` is too **low** immediately after a buy, because settlement lags
//!   the fill;
//! * `fill_inferred` is too **high** after an external transfer, a reversed trade, or
//!   an on-chain operation we did not model.
//!
//! Taking the lower bound means neither error can authorise an oversell. The cost is
//! some idle inventory for a few seconds after a buy, which is cheap.
//!
//! # The three-tier position model
//!
//! Polymarket's trade lifecycle is `MATCHED -> MINED -> CONFIRMED`, and it can go to
//! `FAILED` instead, which *reverses* a fill. Treating `MATCHED` as final is the
//! classic way to oversell. So:
//!
//! * a **BUY** credits `pending_matched` at `MATCHED` and only reaches `fill_inferred`
//!   at `MINED`;
//! * a **SELL** debits `fill_inferred` at `MATCHED`, immediately.
//!
//! Deliberately asymmetric: in each direction we move first on whichever update
//! *reduces* what we believe we can sell.
//!
//! # Overdraft rather than clamping
//!
//! When reality turns out worse than our books -- an adopted orphan order we cannot
//! fund, a reversed fill whose shares are already sold -- the shortfall is recorded as
//! an explicit `overdraft` that drives `free()` negative. Clamping at zero would hide a
//! real shortfall behind a number that looks merely tight.

use std::collections::BTreeMap;

use pm_core::{ClientOrderId, Qty, TokenId, Usdc};
use rust_decimal::Decimal;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum LedgerError {
    /// Acquiring more than is free.
    ///
    /// Reaching this after the pre-trade gate has approved an order is a **bug**, not a
    /// race: the gate's check and this call happen under one `&mut` borrow with no
    /// await between them. Callers treat it as a fatal invariant breach.
    #[error("insufficient {resource}: wanted {wanted}, free {free}")]
    Insufficient {
        resource: Resource,
        wanted: Decimal,
        free: Decimal,
    },
    #[error("no such reservation: {0:?}")]
    UnknownReservation(ReservationId),
    #[error("reversing a fill of {wanted} but only {available} remains unsold")]
    ReversalUnfunded { wanted: Decimal, available: Decimal },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationId(pub u64);

/// Which pool a reservation draws on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Resource {
    /// A BUY: locks USDC.
    Collateral,
    /// A SELL: locks shares of one token.
    Inventory(TokenId),
}

impl std::fmt::Display for Resource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Collateral => formatter.write_str("collateral"),
            Self::Inventory(token) => write!(formatter, "inventory({token})"),
        }
    }
}

/// How much of a resource a reservation holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Amount {
    Collateral(Usdc),
    Shares(Qty),
}

impl Amount {
    pub fn as_decimal(self) -> Decimal {
        match self {
            Self::Collateral(value) => value.get(),
            Self::Shares(value) => value.get(),
        }
    }

    pub fn is_zero(self) -> bool {
        self.as_decimal().is_zero()
    }
}

/// Where a reservation sits in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationState {
    /// Taken, but the venue has not confirmed the order is resting.
    Inflight,
    /// The venue has confirmed the order is on the book.
    Open,
    /// Fully released.
    Released,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reservation {
    pub id: ReservationId,
    pub owner: ClientOrderId,
    pub resource: Resource,
    /// Still held. Release sets this toward zero; releasing twice is a no-op, which is
    /// how double-release becomes impossible rather than merely unlikely.
    pub outstanding: Amount,
    pub original: Amount,
    pub state: ReservationState,
}

/// Result of a release. Reports what was actually freed, which may be less than asked
/// if the reservation had already been partly or wholly released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseReceipt {
    pub released: Decimal,
    pub still_outstanding: Decimal,
    /// True when this call did nothing because the reservation was already released.
    pub was_noop: bool,
}

// ---------------------------------------------------------------------------
// Pools
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollateralPool {
    /// Venue-reported balance. Authoritative for the ceiling.
    pub balance: Usdc,
    /// Held by orders the venue has confirmed are resting.
    pub reserved_open: Usdc,
    /// Held by orders in flight or in an unknown state.
    pub reserved_inflight: Usdc,
    /// Unfunded obligations. Drives `free()` negative instead of hiding a shortfall.
    pub overdraft: Usdc,
}

impl CollateralPool {
    pub fn free(&self) -> Decimal {
        self.balance.get()
            - self.reserved_open.get()
            - self.reserved_inflight.get()
            - self.overdraft.get()
    }

    pub fn total_reserved(&self) -> Decimal {
        self.reserved_open.get() + self.reserved_inflight.get()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InventoryPool {
    /// On-chain settled balance. Lags a buy; authoritative downward.
    pub confirmed_chain: Qty,
    /// Our own accounting, counting only fills that have reached `MINED`.
    pub fill_inferred: Qty,
    /// Buy fills at `MATCHED` that have not yet mined. Counted for nothing that could
    /// authorise a sell.
    pub pending_matched: Qty,
    pub reserved_open_sell: Qty,
    pub reserved_inflight_sell: Qty,
    pub overdraft: Qty,
}

impl InventoryPool {
    /// Shares we may commit to a new SELL order.
    pub fn free_sellable(&self) -> Decimal {
        self.confirmed_chain
            .get()
            .min(self.fill_inferred.get())
            - self.reserved_open_sell.get()
            - self.reserved_inflight_sell.get()
            - self.overdraft.get()
    }

    /// Everything we believe we hold, including not-yet-mined buys. For risk and
    /// payoff computation -- **never** for authorising a sell.
    pub fn economic_position(&self) -> Decimal {
        self.fill_inferred.get() + self.pending_matched.get()
    }

    pub fn total_reserved(&self) -> Decimal {
        self.reserved_open_sell.get() + self.reserved_inflight_sell.get()
    }
}

/// Stage of a fill in the venue's trade lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillStage {
    /// Matched but not yet on chain. May still fail.
    Matched,
    /// Mined. Treated as real for sell authorisation.
    Mined,
}

/// A fill to settle against a reservation.
#[derive(Debug, Clone, PartialEq)]
pub struct FillSettlement {
    pub reservation: ReservationId,
    pub token: TokenId,
    pub side: pm_core::Side,
    pub qty: Qty,
    /// Cash actually exchanged, net of fees.
    pub cash: Usdc,
    /// Collateral originally reserved for this slice, to be released.
    pub reserved_release: Usdc,
    pub stage: FillStage,
}

// ---------------------------------------------------------------------------
// Ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct ReservationLedger {
    collateral: CollateralPool,
    inventory: BTreeMap<TokenId, InventoryPool>,
    reservations: BTreeMap<ReservationId, Reservation>,
    next_id: u64,
}

impl ReservationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn collateral(&self) -> &CollateralPool {
        &self.collateral
    }

    pub fn inventory(&self, token: &TokenId) -> InventoryPool {
        self.inventory.get(token).cloned().unwrap_or_default()
    }

    pub fn reservation(&self, id: ReservationId) -> Option<&Reservation> {
        self.reservations.get(&id)
    }

    /// Live reservations in canonical order.
    pub fn reservations(&self) -> impl Iterator<Item = &Reservation> {
        self.reservations
            .values()
            .filter(|r| r.state != ReservationState::Released)
    }

    pub fn set_balance(&mut self, balance: Usdc) {
        self.collateral.balance = balance;
    }

    /// Records the on-chain settled balance for a token.
    ///
    /// Note this does **not** overwrite `fill_inferred`. The protective effect comes
    /// entirely from `free_sellable` taking the minimum of the two sources, and doing
    /// it non-destructively matters: a transient bad read from the Data API would
    /// otherwise permanently destroy our own accounting, and a later correct read
    /// could never restore it. With `min`, a chain reading that dips and recovers
    /// simply suspends and then restores our ability to sell.
    ///
    /// Returns a [`Shortfall`] when the new reading leaves resting sell orders
    /// unbacked -- the caller must then cancel sells, best-priced first, because those
    /// are the ones about to fill.
    pub fn set_confirmed_chain(&mut self, token: &TokenId, qty: Qty) -> Option<Shortfall> {
        let pool = self.inventory.entry(token.clone()).or_default();
        let previous = pool.confirmed_chain;
        pool.confirmed_chain = qty;

        let free = pool.free_sellable();
        (free < Decimal::ZERO).then(|| Shortfall {
            token: token.clone(),
            missing: -free,
            previous_chain: previous.get(),
            new_chain: qty.get(),
        })
    }

    /// Whether `amount` of `resource` could be acquired right now. Pure read.
    pub fn can_acquire(&self, resource: &Resource, amount: Amount) -> Result<(), LedgerError> {
        let wanted = amount.as_decimal();
        let free = match resource {
            Resource::Collateral => self.collateral.free(),
            Resource::Inventory(token) => self.inventory(token).free_sellable(),
        };
        if wanted > free {
            return Err(LedgerError::Insufficient {
                resource: resource.clone(),
                wanted,
                free,
            });
        }
        Ok(())
    }

    /// Takes a reservation.
    ///
    /// Must be called under the same `&mut` borrow as the gate's
    /// [`Self::can_acquire`] check, with no `.await` between them. That is what closes
    /// the window in which two orders could both see the same free inventory.
    pub fn acquire(
        &mut self,
        owner: ClientOrderId,
        resource: Resource,
        amount: Amount,
    ) -> Result<ReservationId, LedgerError> {
        self.can_acquire(&resource, amount)?;

        self.next_id += 1;
        let id = ReservationId(self.next_id);

        match (&resource, amount) {
            (Resource::Collateral, Amount::Collateral(value)) => {
                self.collateral.reserved_inflight += value;
            }
            (Resource::Inventory(token), Amount::Shares(value)) => {
                self.inventory
                    .entry(token.clone())
                    .or_default()
                    .reserved_inflight_sell += value;
            }
            // A mismatched pair is a programming error; refuse rather than corrupt a pool.
            _ => {
                return Err(LedgerError::Insufficient {
                    resource,
                    wanted: amount.as_decimal(),
                    free: Decimal::ZERO,
                });
            }
        }

        self.reservations.insert(
            id,
            Reservation {
                id,
                owner,
                resource,
                outstanding: amount,
                original: amount,
                state: ReservationState::Inflight,
            },
        );
        Ok(id)
    }

    /// Moves a reservation from in-flight to open once the venue confirms the order is
    /// resting. Pure bookkeeping -- both subtract from `free` -- but it lets the
    /// reconciler diff `reserved_open` directly against the venue's open orders.
    pub fn mark_open(&mut self, id: ReservationId) {
        let Some(reservation) = self.reservations.get_mut(&id) else {
            return;
        };
        if reservation.state != ReservationState::Inflight {
            return;
        }
        reservation.state = ReservationState::Open;
        let outstanding = reservation.outstanding;
        match (&reservation.resource, outstanding) {
            (Resource::Collateral, Amount::Collateral(value)) => {
                self.collateral.reserved_inflight -= value;
                self.collateral.reserved_open += value;
            }
            (Resource::Inventory(token), Amount::Shares(value)) => {
                let pool = self.inventory.entry(token.clone()).or_default();
                pool.reserved_inflight_sell = pool.reserved_inflight_sell.saturating_sub(value);
                pool.reserved_open_sell += value;
            }
            _ => {}
        }
    }

    /// Releases up to `amount`. Idempotent: releasing an already-released reservation,
    /// or releasing more than remains, frees only what is outstanding.
    pub fn release(&mut self, id: ReservationId, amount: Decimal) -> ReleaseReceipt {
        let Some(reservation) = self.reservations.get_mut(&id) else {
            return ReleaseReceipt {
                released: Decimal::ZERO,
                still_outstanding: Decimal::ZERO,
                was_noop: true,
            };
        };

        let outstanding = reservation.outstanding.as_decimal();
        if outstanding.is_zero() {
            return ReleaseReceipt {
                released: Decimal::ZERO,
                still_outstanding: Decimal::ZERO,
                was_noop: true,
            };
        }

        let freeing = amount.max(Decimal::ZERO).min(outstanding);
        let remaining = outstanding - freeing;
        let open = reservation.state == ReservationState::Open;

        reservation.outstanding = match reservation.outstanding {
            Amount::Collateral(_) => Amount::Collateral(Usdc::from_decimal(
                remaining,
                pm_core::Rounding::ForUs,
            )),
            Amount::Shares(_) => Amount::Shares(Qty::clamped(remaining)),
        };
        if remaining.is_zero() {
            reservation.state = ReservationState::Released;
        }

        let resource = reservation.resource.clone();
        match resource {
            Resource::Collateral => {
                let value = Usdc::from_decimal(freeing, pm_core::Rounding::ForUs);
                if open {
                    self.collateral.reserved_open -= value;
                } else {
                    self.collateral.reserved_inflight -= value;
                }
            }
            Resource::Inventory(token) => {
                let value = Qty::clamped(freeing);
                let pool = self.inventory.entry(token).or_default();
                if open {
                    pool.reserved_open_sell = pool.reserved_open_sell.saturating_sub(value);
                } else {
                    pool.reserved_inflight_sell =
                        pool.reserved_inflight_sell.saturating_sub(value);
                }
            }
        }

        ReleaseReceipt {
            released: freeing,
            still_outstanding: remaining,
            was_noop: false,
        }
    }

    /// Releases everything still outstanding. Used on every terminal transition.
    pub fn release_all(&mut self, id: ReservationId) -> ReleaseReceipt {
        let outstanding = self
            .reservations
            .get(&id)
            .map(|r| r.outstanding.as_decimal())
            .unwrap_or(Decimal::ZERO);
        self.release(id, outstanding)
    }

    /// Converts part of a reservation into a realised position change.
    ///
    /// Atomic across both pools: a BUY fill releases collateral *and* credits inventory
    /// in one call, so no observer can see the intermediate state.
    pub fn settle_fill(&mut self, fill: &FillSettlement) -> Result<(), LedgerError> {
        match fill.side {
            pm_core::Side::Buy => {
                self.release(fill.reservation, fill.reserved_release.get());
                self.collateral.balance -= fill.cash;

                let pool = self.inventory.entry(fill.token.clone()).or_default();
                match fill.stage {
                    // Not yet real for sell purposes: a matched trade can still fail.
                    FillStage::Matched => pool.pending_matched += fill.qty,
                    FillStage::Mined => pool.fill_inferred += fill.qty,
                }
            }
            pm_core::Side::Sell => {
                self.release(fill.reservation, fill.qty.get());
                self.collateral.balance += fill.cash;

                let pool = self.inventory.entry(fill.token.clone()).or_default();
                // Debited at MATCHED, without waiting: we move first on whichever
                // update reduces what we believe we can sell.
                pool.fill_inferred = pool.fill_inferred.saturating_sub(fill.qty);
                pool.confirmed_chain = pool.confirmed_chain.saturating_sub(fill.qty);
            }
        }
        Ok(())
    }

    /// Promotes a buy fill from `MATCHED` to `MINED`, making it sellable.
    pub fn promote_to_mined(&mut self, token: &TokenId, qty: Qty) {
        let pool = self.inventory.entry(token.clone()).or_default();
        let moving = qty.min(pool.pending_matched);
        pool.pending_matched = pool.pending_matched.saturating_sub(moving);
        pool.fill_inferred += moving;
    }

    /// Reverses a fill the venue has marked `FAILED`.
    ///
    /// Returns [`LedgerError::ReversalUnfunded`] when the shares are already gone --
    /// a genuine shortfall that the caller must escalate, not swallow.
    pub fn reverse_fill(&mut self, fill: &FillSettlement) -> Result<(), LedgerError> {
        match fill.side {
            pm_core::Side::Buy => {
                let pool = self.inventory.entry(fill.token.clone()).or_default();
                let from_pending = fill.qty.min(pool.pending_matched);
                pool.pending_matched = pool.pending_matched.saturating_sub(from_pending);
                let rest = fill.qty.saturating_sub(from_pending);

                if !rest.is_zero() {
                    let available = pool.fill_inferred;
                    if available < rest {
                        // We already sold shares that are now being taken back.
                        let missing = rest.saturating_sub(available);
                        pool.fill_inferred = Qty::ZERO;
                        pool.overdraft += missing;
                        self.collateral.balance += fill.cash;
                        return Err(LedgerError::ReversalUnfunded {
                            wanted: rest.get(),
                            available: available.get(),
                        });
                    }
                    pool.fill_inferred = pool.fill_inferred.saturating_sub(rest);
                }
                self.collateral.balance += fill.cash;
            }
            pm_core::Side::Sell => {
                let pool = self.inventory.entry(fill.token.clone()).or_default();
                pool.fill_inferred += fill.qty;
                pool.confirmed_chain += fill.qty;
                self.collateral.balance -= fill.cash;
            }
        }
        Ok(())
    }

    /// Records an unfunded obligation, driving `free()` negative.
    pub fn record_overdraft(&mut self, resource: &Resource, amount: Decimal) {
        match resource {
            Resource::Collateral => {
                self.collateral.overdraft +=
                    Usdc::from_decimal(amount, pm_core::Rounding::AgainstUs);
            }
            Resource::Inventory(token) => {
                self.inventory.entry(token.clone()).or_default().overdraft +=
                    Qty::clamped(amount);
            }
        }
    }

    /// Cross-checks pool totals against the sum of live reservations.
    ///
    /// Pool totals are a derived cache; the reservations are the truth. A mismatch
    /// means the ledger has lost track of a resource and is a fatal correctness fault,
    /// not something to patch up and continue from.
    pub fn audit(&self) -> Vec<Discrepancy> {
        let mut issues = Vec::new();

        let expected_collateral: Decimal = self
            .reservations()
            .filter(|r| matches!(r.resource, Resource::Collateral))
            .map(|r| r.outstanding.as_decimal())
            .sum();
        if expected_collateral != self.collateral.total_reserved() {
            issues.push(Discrepancy::CollateralMismatch {
                from_reservations: expected_collateral,
                from_pool: self.collateral.total_reserved(),
            });
        }

        let mut expected_inventory: BTreeMap<TokenId, Decimal> = BTreeMap::new();
        for reservation in self.reservations() {
            if let Resource::Inventory(token) = &reservation.resource {
                *expected_inventory.entry(token.clone()).or_default() +=
                    reservation.outstanding.as_decimal();
            }
        }
        for (token, pool) in &self.inventory {
            let expected = expected_inventory.remove(token).unwrap_or(Decimal::ZERO);
            if expected != pool.total_reserved() {
                issues.push(Discrepancy::InventoryMismatch {
                    token: token.clone(),
                    from_reservations: expected,
                    from_pool: pool.total_reserved(),
                });
            }
            if pool.free_sellable() < Decimal::ZERO && pool.overdraft.is_zero() {
                issues.push(Discrepancy::NegativeSellableWithoutOverdraft {
                    token: token.clone(),
                    free: pool.free_sellable(),
                });
            }
        }
        for (token, expected) in expected_inventory {
            issues.push(Discrepancy::InventoryMismatch {
                token,
                from_reservations: expected,
                from_pool: Decimal::ZERO,
            });
        }

        issues
    }
}

/// An inventory shortfall discovered by reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortfall {
    pub token: TokenId,
    /// How much resting sell size is now unbacked.
    pub missing: Decimal,
    pub previous_chain: Decimal,
    pub new_chain: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discrepancy {
    CollateralMismatch {
        from_reservations: Decimal,
        from_pool: Decimal,
    },
    InventoryMismatch {
        token: TokenId,
        from_reservations: Decimal,
        from_pool: Decimal,
    },
    /// The headline invariant, violated.
    NegativeSellableWithoutOverdraft {
        token: TokenId,
        free: Decimal,
    },
}

#[cfg(test)]
mod tests {
    use pm_core::Side;
    use proptest::prelude::*;
    use rust_decimal_macros::dec;

    use super::*;

    fn cloid(counter: u64) -> ClientOrderId {
        ClientOrderId {
            process_nonce: 1,
            counter,
        }
    }

    fn token() -> TokenId {
        TokenId::new("token-yes")
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    fn usdc(raw: Decimal) -> Usdc {
        Usdc::exact(raw)
    }

    /// A ledger holding `shares` that have fully settled.
    fn with_settled_shares(shares: Decimal) -> ReservationLedger {
        let mut ledger = ReservationLedger::new();
        ledger.set_balance(usdc(dec!(1000)));
        let pool = ledger.inventory.entry(token()).or_default();
        pool.confirmed_chain = qty(shares);
        pool.fill_inferred = qty(shares);
        ledger
    }

    // -----------------------------------------------------------------------
    // The no-oversell property
    // -----------------------------------------------------------------------

    #[test]
    fn a_sell_cannot_exceed_settled_inventory() {
        let mut ledger = with_settled_shares(dec!(100));

        assert!(
            ledger
                .acquire(
                    cloid(1),
                    Resource::Inventory(token()),
                    Amount::Shares(qty(dec!(100)))
                )
                .is_ok()
        );
        // Every share is now committed.
        assert_eq!(ledger.inventory(&token()).free_sellable(), Decimal::ZERO);
        assert!(matches!(
            ledger.acquire(
                cloid(2),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(1)))
            ),
            Err(LedgerError::Insufficient { .. })
        ));
    }

    #[test]
    fn sellable_is_the_minimum_of_the_two_position_sources() {
        // The sources err in opposite directions, so the lower bound is the only one
        // that cannot authorise an oversell.
        let mut ledger = ReservationLedger::new();
        let pool = ledger.inventory.entry(token()).or_default();

        // Just bought: our own accounting is ahead of the chain.
        pool.fill_inferred = qty(dec!(100));
        pool.confirmed_chain = qty(dec!(40));
        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(40));

        // Chain ahead of our accounting: still the minimum, so a chain-high reading
        // alone never increases what we may sell.
        let pool = ledger.inventory.entry(token()).or_default();
        pool.fill_inferred = qty(dec!(40));
        pool.confirmed_chain = qty(dec!(100));
        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(40));
    }

    #[test]
    fn a_matched_buy_is_not_sellable_until_it_mines() {
        // Treating MATCHED as final is the classic oversell.
        let mut ledger = ReservationLedger::new();
        ledger.set_balance(usdc(dec!(1000)));
        let reservation = ledger
            .acquire(
                cloid(1),
                Resource::Collateral,
                Amount::Collateral(usdc(dec!(81))),
            )
            .unwrap();

        ledger
            .settle_fill(&FillSettlement {
                reservation,
                token: token(),
                side: Side::Buy,
                qty: qty(dec!(100)),
                cash: usdc(dec!(81)),
                reserved_release: usdc(dec!(81)),
                stage: FillStage::Matched,
            })
            .unwrap();

        let pool = ledger.inventory(&token());
        assert_eq!(pool.pending_matched.get(), dec!(100));
        assert_eq!(
            pool.free_sellable(),
            Decimal::ZERO,
            "a matched-but-unmined buy must not authorise a sell"
        );
        // But it counts for risk: economically we are long.
        assert_eq!(pool.economic_position(), dec!(100));

        ledger.promote_to_mined(&token(), qty(dec!(100)));
        let pool = ledger.inventory(&token());
        assert_eq!(pool.pending_matched, Qty::ZERO);
        // Still gated on the chain confirming.
        assert_eq!(pool.free_sellable(), Decimal::ZERO);
        ledger.set_confirmed_chain(&token(), qty(dec!(100)));
        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(100));
    }

    #[test]
    fn a_sell_debits_our_accounting_immediately_at_matched() {
        // Asymmetric on purpose: we move first on whichever update *reduces* what we
        // believe we can sell.
        let mut ledger = with_settled_shares(dec!(100));
        let reservation = ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(60))),
            )
            .unwrap();

        ledger
            .settle_fill(&FillSettlement {
                reservation,
                token: token(),
                side: Side::Sell,
                qty: qty(dec!(60)),
                cash: usdc(dec!(48)),
                reserved_release: Usdc::ZERO,
                stage: FillStage::Matched,
            })
            .unwrap();

        let pool = ledger.inventory(&token());
        assert_eq!(pool.fill_inferred.get(), dec!(40));
        assert_eq!(pool.free_sellable(), dec!(40));
        assert_eq!(ledger.collateral().balance.get(), dec!(1048));
    }

    // -----------------------------------------------------------------------
    // Release semantics
    // -----------------------------------------------------------------------

    #[test]
    fn releasing_twice_frees_nothing_the_second_time() {
        // Double-release must be impossible rather than merely unlikely.
        let mut ledger = with_settled_shares(dec!(100));
        let reservation = ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(50))),
            )
            .unwrap();

        let first = ledger.release_all(reservation);
        assert_eq!(first.released, dec!(50));
        assert!(!first.was_noop);

        let second = ledger.release_all(reservation);
        assert_eq!(second.released, Decimal::ZERO);
        assert!(second.was_noop);

        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(100));
    }

    #[test]
    fn releasing_more_than_outstanding_frees_only_what_is_held() {
        let mut ledger = with_settled_shares(dec!(100));
        let reservation = ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(30))),
            )
            .unwrap();

        let receipt = ledger.release(reservation, dec!(999));
        assert_eq!(receipt.released, dec!(30));
        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(100));
    }

    #[test]
    fn releasing_an_unknown_reservation_is_a_harmless_noop() {
        let mut ledger = ReservationLedger::new();
        let receipt = ledger.release(ReservationId(42), dec!(10));
        assert!(receipt.was_noop);
    }

    #[test]
    fn marking_open_moves_the_reservation_between_buckets_without_changing_free() {
        let mut ledger = ReservationLedger::new();
        ledger.set_balance(usdc(dec!(1000)));
        let reservation = ledger
            .acquire(
                cloid(1),
                Resource::Collateral,
                Amount::Collateral(usdc(dec!(200))),
            )
            .unwrap();

        let free_before = ledger.collateral().free();
        assert_eq!(ledger.collateral().reserved_inflight.get(), dec!(200));

        ledger.mark_open(reservation);

        assert_eq!(ledger.collateral().reserved_inflight, Usdc::ZERO);
        assert_eq!(ledger.collateral().reserved_open.get(), dec!(200));
        assert_eq!(ledger.collateral().free(), free_before);
    }

    // -----------------------------------------------------------------------
    // Shortfalls
    // -----------------------------------------------------------------------

    #[test]
    fn the_chain_wins_downward_and_reports_an_unbacked_sell() {
        let mut ledger = with_settled_shares(dec!(100));
        ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(90))),
            )
            .unwrap();

        // Reconciliation finds the chain holds only 50 -- perhaps an external transfer.
        let shortfall = ledger.set_confirmed_chain(&token(), qty(dec!(50))).unwrap();

        assert_eq!(shortfall.missing, dec!(40), "90 reserved against 50 held");
        assert_eq!(shortfall.new_chain, dec!(50));
        assert!(
            ledger.inventory(&token()).free_sellable() < Decimal::ZERO,
            "the shortfall must be visible, not clamped away"
        );

        // Our own accounting is left intact: the protection comes from `min`, so a
        // later correct reading restores the token rather than stranding it.
        assert_eq!(ledger.inventory(&token()).fill_inferred.get(), dec!(100));
        assert!(ledger.set_confirmed_chain(&token(), qty(dec!(100))).is_none());
        assert_eq!(ledger.inventory(&token()).free_sellable(), dec!(10));
    }

    #[test]
    fn a_reversal_of_already_sold_shares_records_an_overdraft_and_errors() {
        let mut ledger = with_settled_shares(dec!(0));
        ledger.set_balance(usdc(dec!(100)));
        let pool = ledger.inventory.entry(token()).or_default();
        pool.pending_matched = qty(dec!(10));

        // The venue reverses a buy of 50 but only 10 is still pending and none settled.
        let result = ledger.reverse_fill(&FillSettlement {
            reservation: ReservationId(1),
            token: token(),
            side: Side::Buy,
            qty: qty(dec!(50)),
            cash: usdc(dec!(40)),
            reserved_release: Usdc::ZERO,
            stage: FillStage::Matched,
        });

        assert!(matches!(result, Err(LedgerError::ReversalUnfunded { .. })));
        assert_eq!(
            ledger.inventory(&token()).overdraft.get(),
            dec!(40),
            "the shortfall is recorded, not hidden"
        );
    }

    #[test]
    fn an_overdraft_drives_free_negative_rather_than_clamping_at_zero() {
        let mut ledger = ReservationLedger::new();
        ledger.set_balance(usdc(dec!(100)));
        ledger.record_overdraft(&Resource::Collateral, dec!(150));

        assert_eq!(ledger.collateral().free(), dec!(-50));
        assert!(matches!(
            ledger.acquire(
                cloid(1),
                Resource::Collateral,
                Amount::Collateral(usdc(dec!(1)))
            ),
            Err(LedgerError::Insufficient { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // Audit
    // -----------------------------------------------------------------------

    #[test]
    fn audit_is_clean_through_a_normal_lifecycle() {
        let mut ledger = with_settled_shares(dec!(100));
        let a = ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(40))),
            )
            .unwrap();
        let b = ledger
            .acquire(
                cloid(2),
                Resource::Collateral,
                Amount::Collateral(usdc(dec!(300))),
            )
            .unwrap();
        ledger.mark_open(a);
        ledger.mark_open(b);
        assert!(ledger.audit().is_empty());

        ledger.release_all(a);
        assert!(ledger.audit().is_empty());
    }

    #[test]
    fn audit_detects_a_pool_that_has_drifted_from_its_reservations() {
        let mut ledger = with_settled_shares(dec!(100));
        ledger
            .acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(dec!(40))),
            )
            .unwrap();

        // Corrupt the derived cache behind the ledger's back.
        ledger
            .inventory
            .entry(token())
            .or_default()
            .reserved_inflight_sell = qty(dec!(10));

        let issues = ledger.audit();
        assert!(
            issues.iter().any(|issue| matches!(
                issue,
                Discrepancy::InventoryMismatch { from_reservations, from_pool, .. }
                    if *from_reservations == dec!(40) && *from_pool == dec!(10)
            )),
            "got {issues:?}"
        );
    }

    // -----------------------------------------------------------------------
    // The headline property
    // -----------------------------------------------------------------------

    /// Operations a fuzzer can apply to the ledger.
    #[derive(Debug, Clone)]
    enum Op {
        AcquireSell(u32),
        ReleaseLast,
        SettleSell(u32),
        BuyMatched(u32),
        PromoteMined(u32),
        SetChain(u32),
    }

    fn arbitrary_ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                (1u32..60).prop_map(Op::AcquireSell),
                Just(Op::ReleaseLast),
                (1u32..60).prop_map(Op::SettleSell),
                (1u32..60).prop_map(Op::BuyMatched),
                (1u32..60).prop_map(Op::PromoteMined),
                (0u32..120).prop_map(Op::SetChain),
            ],
            0..40,
        )
    }

    proptest! {
        /// The headline safety property of the whole order manager.
        ///
        /// Two claims, kept apart because they are genuinely different:
        ///
        /// 1. **The ledger never *authorises* an oversell.** Immediately after any
        ///    successful `acquire`, free sellable inventory is non-negative. This is
        ///    the property that matters, because `acquire` is the only operation that
        ///    commits us to anything.
        /// 2. Free inventory only ever goes negative as the *result of external news* --
        ///    a chain reading that reveals we hold less than we thought, or a reversed
        ///    fill recorded as an overdraft. Reconciliation **revealing** a shortfall is
        ///    not the same failure as the ledger **creating** one, and conflating them
        ///    would make the property either vacuous or untrue.
        #[test]
        fn acquire_never_authorises_an_oversell(ops in arbitrary_ops()) {
            let mut ledger = with_settled_shares(dec!(50));
            let mut live: Vec<ReservationId> = Vec::new();
            let mut counter = 0u64;
            let mut external_shortfall = false;

            for op in ops {
                match op {
                    Op::AcquireSell(amount) => {
                        counter += 1;
                        let wanted = Amount::Shares(qty(Decimal::from(amount)));
                        // The gate's contract: check, then acquire, no await between.
                        if ledger.can_acquire(&Resource::Inventory(token()), wanted).is_ok()
                            && let Ok(id) = ledger.acquire(
                                cloid(counter),
                                Resource::Inventory(token()),
                                wanted,
                            )
                        {
                            live.push(id);

                            // Claim 1: an acquire that succeeded must leave us solvent.
                            prop_assert!(
                                ledger.inventory(&token()).free_sellable() >= Decimal::ZERO,
                                "acquire authorised an oversell: {:?}",
                                ledger.inventory(&token())
                            );
                        }
                    }
                    Op::ReleaseLast => {
                        if let Some(id) = live.pop() {
                            ledger.release_all(id);
                        }
                    }
                    Op::SettleSell(amount) => {
                        if let Some(id) = live.first().copied() {
                            let available = ledger
                                .reservation(id)
                                .map(|r| r.outstanding.as_decimal())
                                .unwrap_or(Decimal::ZERO);
                            let size = Decimal::from(amount).min(available);
                            if size > Decimal::ZERO {
                                let _ = ledger.settle_fill(&FillSettlement {
                                    reservation: id,
                                    token: token(),
                                    side: Side::Sell,
                                    qty: qty(size),
                                    cash: usdc(size),
                                    reserved_release: Usdc::ZERO,
                                    stage: FillStage::Matched,
                                });
                            }
                        }
                    }
                    Op::BuyMatched(amount) => {
                        let pool = ledger.inventory.entry(token()).or_default();
                        pool.pending_matched += qty(Decimal::from(amount));
                    }
                    Op::PromoteMined(amount) => {
                        ledger.promote_to_mined(&token(), qty(Decimal::from(amount)));
                    }
                    Op::SetChain(amount) => {
                        if ledger
                            .set_confirmed_chain(&token(), qty(Decimal::from(amount)))
                            .is_some()
                        {
                            external_shortfall = true;
                        }
                    }
                }

                // Claim 2: negative free is always attributable to external news.
                let pool = ledger.inventory(&token());
                if pool.free_sellable() < Decimal::ZERO {
                    prop_assert!(
                        external_shortfall || !pool.overdraft.is_zero(),
                        "sellable went negative with no external cause: {pool:?}"
                    );
                }
            }
        }

        /// A chain reading that dips and recovers must restore our ability to sell.
        ///
        /// Guards against a transient bad read from the Data API permanently disabling
        /// the token, which is what a destructive clamp of `fill_inferred` would cause.
        #[test]
        fn a_transient_chain_dip_does_not_permanently_disable_a_token(
            dip in 0u32..40,
            reserved in 1u32..40,
        ) {
            let mut ledger = with_settled_shares(dec!(50));
            ledger.acquire(
                cloid(1),
                Resource::Inventory(token()),
                Amount::Shares(qty(Decimal::from(reserved))),
            ).unwrap();

            let healthy = ledger.inventory(&token()).free_sellable();

            ledger.set_confirmed_chain(&token(), qty(Decimal::from(dip)));
            ledger.set_confirmed_chain(&token(), qty(dec!(50)));

            prop_assert_eq!(
                ledger.inventory(&token()).free_sellable(),
                healthy,
                "the token must be fully usable again once the chain reading recovers"
            );
        }

        /// Pool totals are a derived cache; the reservations are the truth. They must
        /// never disagree through any sequence of acquires and releases.
        #[test]
        fn pool_totals_always_match_the_sum_of_reservations(
            amounts in prop::collection::vec(1u32..40, 0..25),
            releases in prop::collection::vec(any::<bool>(), 0..25),
        ) {
            let mut ledger = with_settled_shares(dec!(1000));
            let mut live = Vec::new();

            for (index, amount) in amounts.iter().enumerate() {
                let wanted = Amount::Shares(qty(Decimal::from(*amount)));
                if let Ok(id) = ledger.acquire(
                    cloid(index as u64),
                    Resource::Inventory(token()),
                    wanted,
                ) {
                    live.push(id);
                }
                if releases.get(index).copied().unwrap_or(false)
                    && let Some(id) = live.pop()
                {
                    ledger.release_all(id);
                }
            }

            let issues = ledger.audit();
            prop_assert!(
                issues.iter().all(|issue| !matches!(
                    issue,
                    Discrepancy::InventoryMismatch { .. }
                        | Discrepancy::CollateralMismatch { .. }
                )),
                "pool drifted from reservations: {issues:?}"
            );
        }
    }
}
