//! Domain primitives for the Polymarket market maker.
//!
//! This crate has no I/O, no networking and no async runtime. Everything in it is a
//! pure function of plain data, which is what lets the payoff algebra and the risk
//! math be property-tested exhaustively without a venue, a socket, or a clock.
//!
//! # The model in one paragraph
//!
//! A Polymarket event contains N mutually exclusive binary markets, one per outcome,
//! each owning a YES and a NO token. Every token is a 0/1 payoff vector over the
//! resolution state space, so a portfolio of 2N tokens plus cash is a single vector
//! `Pi` in `R^|Omega|`. Being risk-neutral means `Pi` is constant across states. See
//! [`payoff`] for the algebra and the collapse that makes it cheap.
//!
//! # Rules this crate exists to enforce
//!
//! * Money is exact. No `f64` reaches a price, a size, or a risk comparison
//!   ([`money`]).
//! * Rounding direction is always named at the call site; there is no "nearest".
//! * Ordering is canonical. Nothing in a decision path iterates a `HashMap`, so an
//!   identical input always produces a byte-identical decision.
//! * A failed request's [`Determinacy`] decides whether it may be retried and whether
//!   its reservation may be released ([`determinacy`]).
//!
//! [`Determinacy`]: determinacy::Determinacy

pub mod clock;
pub mod date;
pub mod determinacy;
pub mod ids;
pub mod money;
pub mod payoff;
pub mod space;
pub mod synthetic;
pub mod text;

pub use clock::{Clock, LogicalInstant, SkewEstimate, SystemClock, TestClock, VenueTime};
pub use date::Date;
pub use text::{
    blank_numbers, contract_numbers, extract_numbers, same_contract_numbers, same_numbers,
};
pub use determinacy::{AlarmCode, Determinacy, Severity};
pub use ids::{
    ClientOrderId, ClientOrderIdSource, ConditionId, EventId, MarketIndex, OrderHash, Outcome,
    Side, StateIndex, TokenId, TradeId,
};
pub use money::{
    FeeSchedule, Grid, Liquidity, MoneyError, PassiveSide, Price, Qty, Rounding, Tick, Usdc,
};
pub use payoff::{Action, PayoffError, PayoffVector, Position};
pub use space::{MarketResolution, NegRiskGroup, OutcomeSpace, SpaceError};
pub use synthetic::{CrossKind, Synthetic, SyntheticSide, crosses, from_synthetic, to_synthetic};
