//! The risk band machine.
//!
//! Translates a scalar utilisation into a posture, with enough hysteresis that noise
//! cannot make the bot oscillate between quoting and unwinding.
//!
//! # The asymmetry
//!
//! Escalation and de-escalation are deliberately not mirror images:
//!
//! * **Escalation is immediate and may skip levels.** Green straight to Red is allowed.
//!   Dwell never delays it. Being trapped in a calm band while risk explodes is the one
//!   failure this machine must not have.
//! * **De-escalation requires the exit threshold held *continuously* for a dwell
//!   period**, and steps down one level at a time.
//! * Escalation reads the **instantaneous** utilisation, so a genuine spike is caught
//!   on its first sample. De-escalation reads a **smoothed** value, so one quiet tick
//!   cannot release the band.
//!
//! # Black halts; it does not liquidate
//!
//! This is the most consequential behavioural choice here. Every [`HardFault`] means
//! our view of the world is untrustworthy -- stale marks, a dead feed, a position
//! mismatch, a market resolving underneath us. Market-ordering out on untrustworthy
//! state turns a data outage into a realised loss.
//!
//! Red -- reached through the *score*, on data we still trust -- is the liquidating
//! band. Black cancels everything and stops, and only an operator can clear it.

use std::time::Duration;

use pm_core::{Clock, LogicalInstant};
use rust_decimal::Decimal;

/// Trading posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    /// Quote normally.
    Green,
    /// Stop adding risk and widen. Reduce-only quoting continues.
    Amber,
    /// Unwind passively, with limit orders. There is still time.
    Orange,
    /// Cross the spread -- but only where the planner proves it economic.
    Red,
    /// Cancel everything and halt. Latching.
    Black,
}

impl Band {
    /// Whether new risk-increasing orders are permitted.
    pub fn allows_new_risk(self) -> bool {
        self == Self::Green
    }

    /// Whether any order at all may be sent.
    pub fn allows_quoting(self) -> bool {
        self < Self::Black
    }

    /// Whether the band permits crossing the spread to reduce risk.
    pub fn allows_crossing(self) -> bool {
        self == Self::Red
    }

    /// The price we are willing to pay, per dollar of worst-case loss removed.
    ///
    /// Below 1.0 this is strictly value-accretive. Above 1.0 is reached only deep in
    /// Red, where the alternative is a hard limit breach whose own cost exceeds 1:1.
    /// **Black is zero: it does not trade at all.**
    pub fn risk_price(self, utilisation: Decimal) -> Decimal {
        match self {
            // Never pay to reduce risk while we are still comfortable; cancels and
            // payoff-neutral on-chain moves are free and suffice.
            Self::Green | Self::Amber => Decimal::ZERO,
            Self::Orange => {
                let over = (utilisation - Decimal::new(85, 2)).max(Decimal::ZERO);
                (Decimal::new(10, 2) + over * Decimal::from(2)).min(Decimal::new(30, 2))
            }
            Self::Red => {
                let over = (utilisation - Decimal::ONE).max(Decimal::ZERO);
                (over / Decimal::new(5, 1)).clamp(Decimal::ZERO, Decimal::new(15, 1))
            }
            Self::Black => Decimal::ZERO,
        }
    }

    fn enter_threshold(self) -> Option<Decimal> {
        match self {
            Self::Green => None,
            Self::Amber => Some(Decimal::new(60, 2)),
            Self::Orange => Some(Decimal::new(85, 2)),
            Self::Red => Some(Decimal::ONE),
            Self::Black => Some(Decimal::new(150, 2)),
        }
    }

    /// Utilisation below which we may step down out of this band.
    fn exit_threshold(self) -> Option<Decimal> {
        match self {
            Self::Green => None,
            Self::Amber => Some(Decimal::new(50, 2)),
            Self::Orange => Some(Decimal::new(75, 2)),
            Self::Red => Some(Decimal::new(90, 2)),
            // Black never exits on its own.
            Self::Black => None,
        }
    }

    fn dwell(self) -> Duration {
        match self {
            Self::Green => Duration::ZERO,
            Self::Amber => Duration::from_secs(15),
            Self::Orange => Duration::from_secs(30),
            Self::Red => Duration::from_secs(60),
            Self::Black => Duration::MAX,
        }
    }

    fn one_below(self) -> Self {
        match self {
            Self::Green | Self::Amber => Self::Green,
            Self::Orange => Self::Amber,
            Self::Red => Self::Orange,
            Self::Black => Self::Black,
        }
    }

    /// The band a given utilisation warrants, ignoring hysteresis.
    fn from_utilisation(utilisation: Decimal) -> Self {
        for band in [Self::Black, Self::Red, Self::Orange, Self::Amber] {
            if let Some(threshold) = band.enter_threshold()
                && utilisation >= threshold
            {
                return band;
            }
        }
        Self::Green
    }
}

/// A condition that forces Black regardless of utilisation.
///
/// Every one of these means we cannot trust our own view, which is precisely when
/// trading is most expensive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardFault {
    MarksStale,
    FeedDisconnected,
    PositionReconciliationMismatch,
    MarketResolvedMidSession,
    MarketVoided,
    OutcomeSpaceChanged,
    GasTokenExhausted,
    RepeatedOrderRejects,
    SolverFailure,
    LedgerInvariant,
    SelfCrossExecuted,
    ForeignOrdersDetected,
}

/// Why the machine is in its current band.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandReason {
    Utilisation(Decimal),
    Fault(HardFault),
    OperatorHold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandState {
    pub band: Band,
    pub reason: BandReason,
    pub entered_at: LogicalInstant,
}

/// Tracks the band over time.
pub struct BandMachine {
    band: Band,
    reason: BandReason,
    entered_at: LogicalInstant,
    /// When the exit threshold was first held continuously. Reset by any sample at or
    /// above it, which is what makes the dwell a *continuous* requirement.
    below_since: Option<LogicalInstant>,
    /// Highest utilisation seen within the trailing smoothing window, and when it was
    /// seen. De-escalation reads this rather than the instantaneous value, so one quiet
    /// sample cannot release a band.
    ///
    /// Deliberately a *time*-windowed maximum rather than a per-sample decay: a decay
    /// applied once per call makes the machine's behaviour depend on how often it
    /// happens to be polled, which would differ between tests, a quiet market, and a
    /// busy one.
    peak: Decimal,
    peak_at: LogicalInstant,
    smoothing_window: Duration,
    latched: bool,
}

impl BandMachine {
    pub fn new(clock: &dyn Clock) -> Self {
        Self {
            band: Band::Green,
            reason: BandReason::Utilisation(Decimal::ZERO),
            entered_at: clock.now(),
            below_since: None,
            peak: Decimal::ZERO,
            peak_at: clock.now(),
            smoothing_window: Duration::from_secs(10),
            latched: false,
        }
    }

    pub fn band(&self) -> Band {
        self.band
    }

    pub fn state(&self) -> BandState {
        BandState {
            band: self.band,
            reason: self.reason.clone(),
            entered_at: self.entered_at,
        }
    }

    pub fn is_latched(&self) -> bool {
        self.latched
    }

    /// Advances the machine.
    ///
    /// `faults` are checked before utilisation: a hard fault forces Black whatever the
    /// score says, because the score is computed from data we have just decided not to
    /// trust.
    pub fn step(
        &mut self,
        utilisation: Decimal,
        faults: &[HardFault],
        now: LogicalInstant,
    ) -> Band {
        if let Some(fault) = faults.first() {
            self.latched = true;
            self.transition(Band::Black, BandReason::Fault(fault.clone()), now);
            return self.band;
        }
        if self.latched {
            // Only an operator clears Black. Auto-recovering from a correctness failure
            // with real money on the book is not acceptable.
            return self.band;
        }

        // Escalation reads the raw value so a genuine spike is caught immediately.
        let warranted = Band::from_utilisation(utilisation);
        if warranted > self.band {
            if warranted == Band::Black {
                self.latched = true;
            }
            self.below_since = None;
            self.peak = utilisation;
            self.peak_at = now;
            self.transition(warranted, BandReason::Utilisation(utilisation), now);
            return self.band;
        }

        // De-escalation reads the trailing-window maximum, so one calm sample is not
        // enough to release a band.
        if utilisation >= self.peak
            || now.saturating_duration_since(self.peak_at) > self.smoothing_window
        {
            self.peak = utilisation;
            self.peak_at = now;
        }

        let Some(exit) = self.band.exit_threshold() else {
            return self.band;
        };

        if self.peak >= exit {
            // Any sample at or above the exit threshold restarts the clock.
            self.below_since = None;
            return self.band;
        }

        let since = *self.below_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.band.dwell() {
            // One level at a time, never a jump back to Green.
            let next = self.band.one_below();
            self.below_since = None;
            self.peak = utilisation;
            self.peak_at = now;
            self.transition(next, BandReason::Utilisation(utilisation), now);
        }
        self.band
    }

    /// Clears a latched Black. Requires an explicit operator action.
    pub fn clear_latch(&mut self, now: LogicalInstant) {
        self.latched = false;
        self.below_since = None;
        self.peak = Decimal::ZERO;
        self.peak_at = now;
        self.transition(Band::Green, BandReason::OperatorHold, now);
    }

    fn transition(&mut self, band: Band, reason: BandReason, now: LogicalInstant) {
        if self.band != band {
            self.entered_at = now;
        }
        self.band = band;
        self.reason = reason;
    }
}

#[cfg(test)]
mod tests {
    use pm_core::TestClock;
    use rust_decimal_macros::dec;

    use super::*;

    struct Harness {
        clock: TestClock,
        machine: BandMachine,
    }

    impl Harness {
        fn new() -> Self {
            let clock = TestClock::new();
            let machine = BandMachine::new(&clock);
            Self { clock, machine }
        }

        fn tick(&mut self, utilisation: Decimal, advance: Duration) -> Band {
            self.clock.advance(advance);
            self.machine
                .step(utilisation, &[], self.clock.now())
        }

        /// Holds a utilisation for a duration, polling once a second.
        ///
        /// Closer to production than a single large jump, and it matters: the dwell
        /// clock cannot start until the smoothing window has expired, so a step-down
        /// genuinely requires the level to persist across several observations.
        fn hold(&mut self, utilisation: Decimal, duration: Duration) -> Band {
            let mut band = self.machine.band();
            for _ in 0..duration.as_secs() {
                band = self.tick(utilisation, Duration::from_secs(1));
            }
            band
        }

        fn fault(&mut self, fault: HardFault) -> Band {
            self.clock.advance(Duration::from_secs(1));
            self.machine
                .step(dec!(0), &[fault], self.clock.now())
        }
    }

    #[test]
    fn escalation_is_immediate_and_may_skip_levels() {
        // The one failure this machine must not have: being trapped in a calm band
        // while risk explodes.
        let mut harness = Harness::new();
        assert_eq!(harness.machine.band(), Band::Green);

        assert_eq!(
            harness.tick(dec!(1.2), Duration::from_millis(1)),
            Band::Red,
            "Green straight to Red on the first breaching sample"
        );
    }

    #[test]
    fn de_escalation_requires_the_threshold_held_continuously() {
        let mut harness = Harness::new();
        harness.tick(dec!(0.9), Duration::from_secs(1));
        assert_eq!(harness.machine.band(), Band::Orange);

        // Below the 0.75 exit, but not yet for the 30s dwell.
        harness.tick(dec!(0.70), Duration::from_secs(10));
        assert_eq!(harness.machine.band(), Band::Orange);

        // One sample back above resets the clock entirely.
        harness.tick(dec!(0.80), Duration::from_secs(1));
        harness.tick(dec!(0.70), Duration::from_secs(25));
        assert_eq!(
            harness.machine.band(),
            Band::Orange,
            "the clock restarted, so 25s is not enough"
        );

        harness.tick(dec!(0.70), Duration::from_secs(31));
        assert_eq!(harness.machine.band(), Band::Amber);
    }

    #[test]
    fn de_escalation_steps_down_one_level_at_a_time() {
        let mut harness = Harness::new();
        harness.tick(dec!(1.1), Duration::from_secs(1));
        assert_eq!(harness.machine.band(), Band::Red);

        // Utilisation collapses to nothing, but we still walk back down one level at a
        // time rather than jumping straight to Green.
        assert_eq!(
            harness.hold(dec!(0.0), Duration::from_secs(40)),
            Band::Red,
            "40s is short of Red's 60s dwell"
        );
        assert_eq!(
            harness.hold(dec!(0.0), Duration::from_secs(35)),
            Band::Orange,
            "Red -> Orange, and no further in one dwell period"
        );
        assert_eq!(
            harness.hold(dec!(0.0), Duration::from_secs(32)),
            Band::Amber,
            "Orange -> Amber"
        );
        assert_eq!(
            harness.hold(dec!(0.0), Duration::from_secs(17)),
            Band::Green,
            "Amber -> Green"
        );
    }

    #[test]
    fn a_single_quiet_sample_cannot_release_a_band() {
        // Escalation reads the instantaneous value; de-escalation reads a smoothed one.
        let mut harness = Harness::new();
        harness.tick(dec!(0.95), Duration::from_secs(1));
        assert_eq!(harness.machine.band(), Band::Orange);

        // A single zero, then straight back up.
        harness.tick(dec!(0.0), Duration::from_secs(31));
        assert_eq!(
            harness.machine.band(),
            Band::Orange,
            "the smoothed value still remembers the spike"
        );
    }

    #[test]
    fn a_hard_fault_forces_black_whatever_the_score_says() {
        // The score is computed from data we have just decided not to trust.
        let mut harness = Harness::new();
        assert_eq!(harness.machine.band(), Band::Green);

        assert_eq!(harness.fault(HardFault::MarksStale), Band::Black);
        assert!(harness.machine.is_latched());
        assert_eq!(
            harness.machine.state().reason,
            BandReason::Fault(HardFault::MarksStale)
        );
    }

    #[test]
    fn black_never_clears_itself_however_calm_the_market_becomes() {
        let mut harness = Harness::new();
        harness.fault(HardFault::FeedDisconnected);

        for _ in 0..20 {
            harness.tick(dec!(0.0), Duration::from_secs(60));
        }
        assert_eq!(harness.machine.band(), Band::Black);

        // Only an operator can clear it.
        harness.clock.advance(Duration::from_secs(1));
        harness.machine.clear_latch(harness.clock.now());
        assert_eq!(harness.machine.band(), Band::Green);
        assert!(!harness.machine.is_latched());
    }

    #[test]
    fn black_halts_rather_than_liquidates() {
        // The most consequential behavioural choice: Red crosses the spread, Black does
        // not trade at all, because trading on untrustworthy state is the expensive
        // thing.
        assert!(Band::Red.allows_crossing());
        assert!(!Band::Black.allows_crossing());
        assert!(!Band::Black.allows_quoting());
        assert_eq!(Band::Black.risk_price(dec!(2.0)), Decimal::ZERO);
    }

    #[test]
    fn only_green_permits_adding_new_risk() {
        assert!(Band::Green.allows_new_risk());
        for band in [Band::Amber, Band::Orange, Band::Red, Band::Black] {
            assert!(!band.allows_new_risk(), "{band:?} must not add risk");
        }
        // But Amber and Orange still allow reduce-only quoting.
        assert!(Band::Amber.allows_quoting());
        assert!(Band::Orange.allows_quoting());
    }

    #[test]
    fn we_never_pay_to_exit_until_the_situation_warrants_it() {
        assert_eq!(Band::Green.risk_price(dec!(0.3)), Decimal::ZERO);
        assert_eq!(Band::Amber.risk_price(dec!(0.7)), Decimal::ZERO);

        // Orange pays a little; Red scales with how far past the limit we are.
        assert!(Band::Orange.risk_price(dec!(0.85)) > Decimal::ZERO);
        assert!(Band::Orange.risk_price(dec!(0.85)) <= dec!(0.30));

        assert_eq!(Band::Red.risk_price(dec!(1.0)), Decimal::ZERO);
        assert!(Band::Red.risk_price(dec!(1.25)) > dec!(0.4));
        assert!(
            Band::Red.risk_price(dec!(5.0)) <= dec!(1.5),
            "the risk price is capped even in extremis"
        );
    }

    #[test]
    fn hysteresis_prevents_oscillation_around_a_threshold() {
        // Utilisation sitting right at the Amber entry must not flap.
        let mut harness = Harness::new();
        let mut transitions = 0;
        let mut previous = Band::Green;

        for step in 0..60 {
            let utilisation = if step % 2 == 0 { dec!(0.61) } else { dec!(0.59) };
            let band = harness.tick(utilisation, Duration::from_secs(1));
            if band != previous {
                transitions += 1;
                previous = band;
            }
        }

        assert!(
            transitions <= 2,
            "expected at most an entry and one exit, saw {transitions}"
        );
    }

    #[test]
    fn a_wall_clock_step_cannot_expire_a_dwell_timer() {
        // Dwell is measured on monotonic time, so an NTP correction is irrelevant.
        let mut harness = Harness::new();
        harness.tick(dec!(0.9), Duration::from_secs(1));
        assert_eq!(harness.machine.band(), Band::Orange);

        harness.tick(dec!(0.70), Duration::from_secs(5));
        harness.clock.step_venue_clock(3_600_000);
        let band = harness.machine.step(dec!(0.70), &[], harness.clock.now());

        assert_eq!(band, Band::Orange, "an hour of wall-clock jump changes nothing");
    }

    #[test]
    fn correctness_faults_latch_as_firmly_as_data_faults() {
        for fault in [
            HardFault::LedgerInvariant,
            HardFault::SelfCrossExecuted,
            HardFault::ForeignOrdersDetected,
        ] {
            let mut harness = Harness::new();
            assert_eq!(harness.fault(fault.clone()), Band::Black);
            harness.tick(dec!(0.0), Duration::from_secs(3600));
            assert_eq!(harness.machine.band(), Band::Black, "{fault:?} must latch");
        }
    }
}
