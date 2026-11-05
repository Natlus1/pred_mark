//! The risk engine.
//!
//! Pure functions of plain data: no clock in the measures, no I/O anywhere, so every
//! number here can be brute-force validated against ground truth.
//!
//! What remains is the **band machine**: the escalation ladder from quoting normally,
//! through reduce-only and passive unwinding, to a latched halt. It is what the engine
//! consults before every quote.
//!
//! The scenario and terminal-risk measures that used to sit beside it were built for
//! the flattening planner and went with it. They assumed the resolution state space is
//! small and fully enumerable -- which it is -- so if a planner is ever needed again,
//! that is the shape to rebuild.

pub mod bands;

pub use bands::{Band, BandMachine, BandReason, BandState, HardFault};
