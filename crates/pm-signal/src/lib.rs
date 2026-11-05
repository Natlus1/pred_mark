//! Signals.
//!
//! Two different jobs, deliberately kept apart:
//!
//! * [`flow`] -- the per-market view, from signed trade flow and book changes at
//!   several horizons. Magnitude raises the expected one-sided fill rate; sign says
//!   which leg to shrink. Neither is a reason to chase the price.
//! * [`fair_value`] -- the cross-market view. Its genuinely tradeable output is the
//!   *basket edge*, not a per-market mispricing; see the module docs for why
//!   normalisation carries no relative-value information.
//! * [`coherence`] -- nesting relations within a threshold family. A different
//!   inconsistency from sum-to-one: `over 110.5` is contained in `over 108.5`, so its
//!   probability can never be higher, and a violation is a riskless two-buy trade.
//! * [`queue`] -- where our resting order sits in the queue at its price, inferred from
//!   trades and level changes. Shared by the simulator and the live engine, because an
//!   inference the simulator makes and the engine cannot see is a simulator measuring
//!   something nobody acts on.

pub mod coherence;
pub mod fair_value;
pub mod flow;
pub mod queue;

pub use coherence::{
    Coherence, CoherenceArb, CoherenceProblem, Direction, ThresholdQuote, analyse,
};
pub use fair_value::{
    BasketEdge, BasketSide, FairValue, FairValueProblem, MarkQuality, OutcomeQuote, basket_edge,
};
pub use flow::{DEFAULT_HALF_LIVES, FlowTracker, TimeDecayedSum};
pub use queue::{CancelAttribution, QueueSlot};
