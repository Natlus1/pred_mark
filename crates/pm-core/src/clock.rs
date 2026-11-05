//! Time.
//!
//! Two distinct notions, kept apart because conflating them is a live-money bug:
//!
//! * [`LogicalInstant`] -- monotonic, process-local. The ordering authority. Used for
//!   durations, timeouts, dwell timers and queue ordering. Immune to NTP steps.
//! * [`VenueTime`] -- our best estimate of the *venue's* wall clock, i.e. local wall
//!   time minus the rolling local-minus-server skew. Anything sent to the venue or
//!   compared against a venue timestamp must use this. A GTD expiry computed in local
//!   wall time can outlive our belief about it.
//!
//! The skew estimate comes from the latency monitor already in the skeleton, which is
//! hereby promoted from telemetry to a risk control.
//!
//! This module is deliberately async-free so the band machine and every other
//! time-dependent decision stays unit-testable without a runtime. Sleeping and
//! tickers belong to the task layer, not here.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A monotonic instant, in nanoseconds since an arbitrary process-local origin.
///
/// Deliberately not `std::time::Instant`: that cannot be constructed from a number,
/// which makes deterministic replay and table-driven tests impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct LogicalInstant(u64);

impl LogicalInstant {
    pub const ORIGIN: Self = Self(0);

    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Time elapsed since `earlier`. Saturates at zero rather than panicking: a
    /// reordered event should widen a measurement, not take down the process.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    pub fn saturating_add(self, delta: Duration) -> Self {
        Self(self.0.saturating_add(delta.as_nanos().min(u64::MAX as u128) as u64))
    }

    pub fn saturating_sub(self, delta: Duration) -> Self {
        Self(self.0.saturating_sub(delta.as_nanos().min(u64::MAX as u128) as u64))
    }
}

/// Wall-clock time as the venue sees it, in milliseconds since the Unix epoch.
///
/// Polymarket's WebSocket stamps events with a millisecond string, and GTD expiries are
/// expressed in the same units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct VenueTime(i64);

impl VenueTime {
    pub const fn from_millis(millis: i64) -> Self {
        Self(millis)
    }

    pub const fn as_millis(self) -> i64 {
        self.0
    }

    pub fn saturating_add(self, delta: Duration) -> Self {
        Self(self.0.saturating_add(delta.as_millis().min(i64::MAX as u128) as i64))
    }

    pub fn saturating_sub(self, delta: Duration) -> Self {
        Self(self.0.saturating_sub(delta.as_millis().min(i64::MAX as u128) as i64))
    }

    /// Parses the venue's millisecond-timestamp-as-string wire format.
    pub fn parse(raw: &str) -> Option<Self> {
        raw.trim().parse::<i64>().ok().map(Self)
    }
}

impl fmt::Display for VenueTime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// A shared, atomically-updated estimate of `local_wall - venue_wall`, in milliseconds.
///
/// Positive means our clock runs ahead of the venue's. The latency monitor writes it;
/// every consumer of [`Clock::venue_wall`] reads it.
#[derive(Debug, Clone, Default)]
pub struct SkewEstimate(Arc<AtomicI64>);

impl SkewEstimate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_millis(&self, local_minus_venue: i64) {
        self.0.store(local_minus_venue, Ordering::Relaxed);
    }

    pub fn millis(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Time source.
///
/// Injected everywhere rather than calling `SystemTime::now()` inline, so that replay is
/// deterministic and the band machine's hysteresis can be tested without sleeping.
pub trait Clock: Send + Sync + 'static {
    /// Monotonic logical time. The ordering authority.
    fn now(&self) -> LogicalInstant;

    /// Best estimate of the venue's wall clock. Use for anything the venue will read,
    /// and for staleness comparisons against venue-stamped events.
    fn venue_wall(&self) -> VenueTime;

    /// Current skew estimate in milliseconds, for the gate's sanity check. A skew we
    /// cannot trust means we cannot reason about GTD expiry or staleness at all.
    fn skew_millis(&self) -> i64 {
        0
    }
}

/// Production clock: monotonic time from `Instant`, venue time from the system clock
/// corrected by the rolling skew estimate.
pub struct SystemClock {
    origin_instant: std::time::Instant,
    skew: SkewEstimate,
}

impl SystemClock {
    pub fn new(skew: SkewEstimate) -> Self {
        Self {
            origin_instant: std::time::Instant::now(),
            skew,
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> LogicalInstant {
        LogicalInstant(self.origin_instant.elapsed().as_nanos().min(u64::MAX as u128) as u64)
    }

    fn venue_wall(&self) -> VenueTime {
        let local_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        VenueTime(local_millis - self.skew.millis())
    }

    fn skew_millis(&self) -> i64 {
        self.skew.millis()
    }
}

/// Manually-advanced clock for tests and deterministic replay.
///
/// Uses atomics rather than a mutex so it satisfies `Clock: Send + Sync` without
/// forcing callers to handle lock poisoning in a test helper.
#[derive(Debug, Default)]
pub struct TestClock {
    nanos: AtomicI64,
    venue_millis: AtomicI64,
    skew_millis: AtomicI64,
}

impl TestClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts at a given venue wall time, so tests that assert on GTD expiry read
    /// sensibly.
    pub fn starting_at(venue: VenueTime) -> Self {
        Self {
            nanos: AtomicI64::new(0),
            venue_millis: AtomicI64::new(venue.as_millis()),
            skew_millis: AtomicI64::new(0),
        }
    }

    /// Advances both clocks by the same amount.
    pub fn advance(&self, delta: Duration) {
        self.nanos
            .fetch_add(delta.as_nanos().min(i64::MAX as u128) as i64, Ordering::Relaxed);
        self.venue_millis
            .fetch_add(delta.as_millis().min(i64::MAX as u128) as i64, Ordering::Relaxed);
    }

    /// Moves the venue clock without moving monotonic time, simulating an NTP step.
    /// A correct dwell timer must be completely unaffected by this.
    pub fn step_venue_clock(&self, delta_millis: i64) {
        self.venue_millis.fetch_add(delta_millis, Ordering::Relaxed);
    }

    pub fn set_skew_millis(&self, skew: i64) {
        self.skew_millis.store(skew, Ordering::Relaxed);
    }
}

impl Clock for TestClock {
    fn now(&self) -> LogicalInstant {
        LogicalInstant(self.nanos.load(Ordering::Relaxed).max(0) as u64)
    }

    fn venue_wall(&self) -> VenueTime {
        VenueTime(self.venue_millis.load(Ordering::Relaxed))
    }

    fn skew_millis(&self) -> i64 {
        self.skew_millis.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_time_saturates_instead_of_panicking_on_reordering() {
        let early = LogicalInstant::from_nanos(100);
        let late = LogicalInstant::from_nanos(500);

        assert_eq!(
            late.saturating_duration_since(early),
            Duration::from_nanos(400)
        );
        // A reordered pair must not panic.
        assert_eq!(
            early.saturating_duration_since(late),
            Duration::from_nanos(0)
        );
    }

    #[test]
    fn venue_time_parses_the_wire_format() {
        assert_eq!(
            VenueTime::parse("1757908892351"),
            Some(VenueTime::from_millis(1_757_908_892_351))
        );
        assert_eq!(VenueTime::parse("not-a-number"), None);
    }

    #[test]
    fn venue_wall_is_corrected_by_the_skew_estimate() {
        let skew = SkewEstimate::new();
        let clock = SystemClock::new(skew.clone());

        let uncorrected = clock.venue_wall();
        // Pretend our clock is 5 seconds ahead of the venue's.
        skew.set_millis(5_000);
        let corrected = clock.venue_wall();

        let delta = uncorrected.as_millis() - corrected.as_millis();
        assert!(
            (4_900..=5_100).contains(&delta),
            "expected ~5000ms correction, got {delta}ms"
        );
    }

    #[test]
    fn a_wall_clock_step_does_not_disturb_monotonic_time() {
        // This is the property that keeps an NTP correction from expiring a dwell timer.
        let clock = TestClock::starting_at(VenueTime::from_millis(1_000_000));
        clock.advance(Duration::from_secs(10));
        let before = clock.now();

        clock.step_venue_clock(-3_600_000); // the wall clock jumps an hour backwards

        assert_eq!(clock.now(), before, "monotonic time must be unaffected");
        assert_eq!(clock.venue_wall().as_millis(), 1_000_000 + 10_000 - 3_600_000);
    }

    #[test]
    fn test_clock_advances_both_scales_together() {
        let clock = TestClock::starting_at(VenueTime::from_millis(0));
        clock.advance(Duration::from_millis(1_500));

        assert_eq!(clock.now().as_nanos(), 1_500_000_000);
        assert_eq!(clock.venue_wall().as_millis(), 1_500);
    }
}
