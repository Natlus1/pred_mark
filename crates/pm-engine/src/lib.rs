//! The runtime decision core.
//!
//! # What belongs here and what does not
//!
//! [`decide`] is a pure function: one market's state plus the portfolio's state in, a
//! [`Decision`] out. No clock, no socket, no ledger mutation, no `async`. Every
//! interesting assertion about what the bot *does* is therefore a unit test on this
//! function, and the orchestration around it — draining fills, applying FSM effects,
//! acquiring reservations, sending orders — stays mechanical enough to read in one go.
//!
//! That split is the point. The parts of this system that cannot be unit-tested are
//! the parts that talk to a venue, so nothing that makes a judgement is allowed to live
//! there.
//!
//! # The chain
//!
//! ```text
//! book -> fair value -> scoring mid -> band -> directive -> quote_market
//!      -> diff -> end_state_crosses -> plan
//! ```
//!
//! Each step can refuse, and a refusal is reported with its reason rather than
//! collapsing to an empty plan. A quiet engine and a broken one look identical from the
//! outside otherwise, and on a strategy whose normal state *is* quiet that distinction
//! is the only way to know it still works.
//!
//! # Fail-safe directions
//!
//! Every gate here errs toward doing nothing:
//!
//! * No trustworthy mark means no quote, never a default mark.
//! * Below the free-capital floor, risk-increasing legs are refused but risk-reducing
//!   ones still go through — a floor that trapped us inside a position would be worse
//!   than the drain it exists to prevent.
//! * A plan whose *end state* crosses our own quotes is discarded whole, not patched.

pub mod session;
pub mod state;

pub use session::{AdmitContext, AdmitError, Dispatch, OrderDetails, Session};

pub use state::{
    Decision, EngineParams, Idle, MarketState, PortfolioState, QuoteOutcome, decide, widen_for,
};
