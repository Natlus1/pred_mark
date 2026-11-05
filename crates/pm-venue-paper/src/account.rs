//! The simulated account.
//!
//! **Deliberately independent of the order manager's reservation ledger.**
//!
//! This is the most important design decision in the paper venue. `SimAccount` tracks
//! balances from scratch and rejects an unfundable order with the *same* error the live
//! venue would return. If the OMS gate approved something this account refuses, that is
//! a ledger bug -- and dry run exists precisely to find it. Sharing state between the
//! two would hide exactly the class of bug the exercise is meant to catch, and the
//! disagreement would instead surface the first time real money was on the book.

use std::collections::BTreeMap;

use pm_core::{Qty, Side, TokenId, Usdc};
use pm_venue::types::{VenueError, VenueErrorKind};
use rust_decimal::Decimal;

/// Balances as the simulated venue sees them.
#[derive(Debug, Clone, Default)]
pub struct SimAccount {
    usdc: Usdc,
    tokens: BTreeMap<TokenId, Qty>,
    /// Locked by resting buys.
    locked_usdc: Usdc,
    /// Locked by resting sells.
    locked_tokens: BTreeMap<TokenId, Qty>,
}

impl SimAccount {
    pub fn with_usdc(usdc: Usdc) -> Self {
        Self {
            usdc,
            ..Default::default()
        }
    }

    pub fn usdc(&self) -> Usdc {
        self.usdc
    }

    pub fn free_usdc(&self) -> Decimal {
        self.usdc.get() - self.locked_usdc.get()
    }

    pub fn tokens(&self, token: &TokenId) -> Qty {
        self.tokens.get(token).copied().unwrap_or(Qty::ZERO)
    }

    pub fn free_tokens(&self, token: &TokenId) -> Decimal {
        self.tokens(token).get()
            - self
                .locked_tokens
                .get(token)
                .copied()
                .unwrap_or(Qty::ZERO)
                .get()
    }

    pub fn credit_tokens(&mut self, token: &TokenId, qty: Qty) {
        *self.tokens.entry(token.clone()).or_insert(Qty::ZERO) += qty;
    }

    pub fn credit_usdc(&mut self, amount: Usdc) {
        self.usdc += amount;
    }

    /// Locks the resources a resting order needs.
    ///
    /// Returns the live venue's own error kinds, so a bug in the OMS ledger surfaces
    /// here as the same failure it would cause in production.
    pub fn lock(
        &mut self,
        side: Side,
        token: &TokenId,
        notional: Usdc,
        size: Qty,
    ) -> Result<(), VenueError> {
        match side {
            Side::Buy => {
                if notional.get() > self.free_usdc() {
                    return Err(VenueError::definitely_not_applied(
                        VenueErrorKind::InsufficientBalance,
                        format!(
                            "need {} USDC, {} free",
                            notional.get(),
                            self.free_usdc()
                        ),
                    ));
                }
                self.locked_usdc += notional;
            }
            Side::Sell => {
                // The no-shorting rule, enforced by the venue rather than assumed.
                if size.get() > self.free_tokens(token) {
                    return Err(VenueError::definitely_not_applied(
                        VenueErrorKind::InsufficientBalance,
                        format!(
                            "need {} of {token}, {} free",
                            size.get(),
                            self.free_tokens(token)
                        ),
                    ));
                }
                *self
                    .locked_tokens
                    .entry(token.clone())
                    .or_insert(Qty::ZERO) += size;
            }
        }
        Ok(())
    }

    /// Releases a lock, as on cancellation or after a fill.
    pub fn unlock(&mut self, side: Side, token: &TokenId, notional: Usdc, size: Qty) {
        match side {
            Side::Buy => {
                self.locked_usdc = Usdc::from_decimal(
                    (self.locked_usdc.get() - notional.get()).max(Decimal::ZERO),
                    pm_core::Rounding::ForUs,
                );
            }
            Side::Sell => {
                let entry = self
                    .locked_tokens
                    .entry(token.clone())
                    .or_insert(Qty::ZERO);
                *entry = entry.saturating_sub(size);
            }
        }
    }

    /// Settles a fill: moves cash and tokens for real.
    pub fn settle(
        &mut self,
        side: Side,
        token: &TokenId,
        price: Decimal,
        size: Qty,
        fee: Usdc,
    ) {
        let gross = Usdc::from_decimal(price * size.get(), pm_core::Rounding::AgainstUs);
        match side {
            Side::Buy => {
                self.usdc -= gross + fee;
                self.credit_tokens(token, size);
            }
            Side::Sell => {
                self.usdc += gross - fee;
                let entry = self.tokens.entry(token.clone()).or_insert(Qty::ZERO);
                *entry = entry.saturating_sub(size);
            }
        }
    }

    /// Mints a complete set: `$size` becomes `size` of each token.
    ///
    /// Reached in simulation when two of *our own* buy orders cross -- the engine funds
    /// both from our collateral rather than refusing the self-trade.
    pub fn mint(&mut self, yes: &TokenId, no: &TokenId, size: Qty) {
        self.usdc -= Usdc::from_decimal(size.get(), pm_core::Rounding::AgainstUs);
        self.credit_tokens(yes, size);
        self.credit_tokens(no, size);
    }

    /// Merges a complete set back into collateral.
    pub fn merge(&mut self, yes: &TokenId, no: &TokenId, size: Qty) {
        for token in [yes, no] {
            let entry = self.tokens.entry(token.clone()).or_insert(Qty::ZERO);
            *entry = entry.saturating_sub(size);
        }
        self.usdc += Usdc::from_decimal(size.get(), pm_core::Rounding::ForUs);
    }

    pub fn positions(&self) -> impl Iterator<Item = (&TokenId, Qty)> {
        self.tokens
            .iter()
            .filter(|(_, qty)| !qty.is_zero())
            .map(|(token, qty)| (token, *qty))
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn token() -> TokenId {
        TokenId::new("yes")
    }

    fn qty(raw: Decimal) -> Qty {
        Qty::new(raw).unwrap()
    }

    #[test]
    fn a_sell_without_tokens_is_refused_the_way_the_live_venue_would() {
        // If the OMS gate ever approves this, dry run must surface it as a failure
        // rather than quietly simulating a short.
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));

        let error = account
            .lock(Side::Sell, &token(), Usdc::ZERO, qty(dec!(10)))
            .unwrap_err();

        assert_eq!(error.kind, VenueErrorKind::InsufficientBalance);
        assert!(error.determinacy.safe_to_release());
    }

    #[test]
    fn locks_reduce_free_balance_without_moving_it() {
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));
        account
            .lock(Side::Buy, &token(), Usdc::exact(dec!(400)), qty(dec!(500)))
            .unwrap();

        assert_eq!(account.free_usdc(), dec!(600));
        assert_eq!(account.usdc().get(), dec!(1000), "nothing has settled yet");

        // A second order can only use what is left.
        assert!(
            account
                .lock(Side::Buy, &token(), Usdc::exact(dec!(700)), qty(dec!(1)))
                .is_err()
        );
        assert!(
            account
                .lock(Side::Buy, &token(), Usdc::exact(dec!(600)), qty(dec!(1)))
                .is_ok()
        );
    }

    #[test]
    fn settling_a_buy_moves_cash_and_credits_tokens() {
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));
        account.settle(
            Side::Buy,
            &token(),
            dec!(0.81),
            qty(dec!(100)),
            Usdc::exact(dec!(0.76)),
        );

        assert_eq!(account.usdc().get(), dec!(918.24)); // 1000 - 81 - 0.76
        assert_eq!(account.tokens(&token()).get(), dec!(100));
    }

    #[test]
    fn settling_a_sell_returns_cash_net_of_fees() {
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(0)));
        account.credit_tokens(&token(), qty(dec!(100)));

        account.settle(
            Side::Sell,
            &token(),
            dec!(0.81),
            qty(dec!(100)),
            Usdc::exact(dec!(0.76)),
        );

        assert_eq!(account.usdc().get(), dec!(80.24)); // 81 - 0.76
        assert_eq!(account.tokens(&token()), Qty::ZERO);
    }

    #[test]
    fn unlocking_after_a_cancel_restores_free_balance() {
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));
        account
            .lock(Side::Buy, &token(), Usdc::exact(dec!(400)), qty(dec!(500)))
            .unwrap();
        account.unlock(Side::Buy, &token(), Usdc::exact(dec!(400)), qty(dec!(500)));

        assert_eq!(account.free_usdc(), dec!(1000));
    }

    #[test]
    fn minting_a_complete_set_costs_a_dollar_and_yields_both_legs() {
        // What the engine does when two of our own buys cross.
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));
        let no = TokenId::new("no");

        account.mint(&token(), &no, qty(dec!(100)));

        assert_eq!(account.usdc().get(), dec!(900));
        assert_eq!(account.tokens(&token()).get(), dec!(100));
        assert_eq!(account.tokens(&no).get(), dec!(100));
    }

    #[test]
    fn merging_is_the_exact_inverse_of_minting() {
        let mut account = SimAccount::with_usdc(Usdc::exact(dec!(1000)));
        let no = TokenId::new("no");

        account.mint(&token(), &no, qty(dec!(100)));
        account.merge(&token(), &no, qty(dec!(100)));

        assert_eq!(account.usdc().get(), dec!(1000));
        assert_eq!(account.tokens(&token()), Qty::ZERO);
        assert_eq!(account.positions().count(), 0);
    }
}
