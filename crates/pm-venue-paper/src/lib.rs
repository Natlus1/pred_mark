//! Paper venue: simulated execution against the real live book.
//!
//! This is what `--dry-run` runs. Its value depends entirely on being honest about the
//! things that are easy to fake: queue position, adverse selection, and whether the
//! account could actually have funded the order.

pub mod account;
pub mod venue;

pub use account::SimAccount;
// The queue model lives in `pm-signal` so the live engine can read it too.
pub use pm_signal::{CancelAttribution, QueueSlot};
pub use venue::{PaperConfig, PaperMarket, PaperVenue, SimAlarm};
