//! Quoting.
//!
//! [`band`] decides where inside the reward band it is worth resting; [`quote`] decides
//! what we want resting there; [`differ`] decides how to get there from what is already
//! resting, without throwing away queue position we do not have to.

pub mod band;
pub mod differ;
pub mod fit;
pub mod quote;

pub use band::{
    BandChoice, BandInput, BandRefusal, DEFAULT_FILL_EXPONENT, FillCurve, best_half_spread,
    candidates, expected_value,
};
pub use fit::{FitRefusal, RungObservation, RungOutcome, fit_fill_curve};

pub use differ::{
    CancelAction, CancelPreference, CancelReason, DiffContext, DifferParams, LiveQuote,
    PlaceAction, PlaceReason, QuotePlan, Sequencing, diff, end_state, end_state_crosses,
};
pub use quote::{
    DesiredQuote, MarketInput, MarketRewards, QuoteDirective, QuoteParams, QuoteSet, QuoteSkip,
    SkewMode, complete_set_is_below_par, quote_market,
};
