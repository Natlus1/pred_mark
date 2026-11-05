//! Determinacy: did the request reach the matching engine or not?
//!
//! This is the most safety-critical classification in the system, because it alone
//! decides whether a failed request may be retried and whether its reservation may be
//! released. Getting it wrong in the optimistic direction produces duplicate orders and
//! double fills; getting it wrong in the pessimistic direction merely wastes capital
//! until the next reconcile.
//!
//! The rule the rest of the system enforces:
//!
//! | operation | `DefinitelyNotApplied` | `Indeterminate`                  |
//! |-----------|------------------------|----------------------------------|
//! | place     | retry, bounded         | **never retry** -> `Unknown`     |
//! | cancel    | retry, bounded         | retry freely (it is idempotent)  |
//! | reads     | retry                  | retry                            |
//!
//! `place` is the only non-idempotent operation we perform, and a blind timeout retry
//! is the textbook way to end up with two live orders where you believed you had one.

use std::fmt;

/// Whether a failed request is known to have taken effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Determinacy {
    /// Provably never reached the matching engine. Safe to release reservations and
    /// safe to retry.
    ///
    /// Only valid for: client-side validation failures, DNS resolution failure, TCP
    /// connection refused, and an HTTP 4xx whose body parsed as an explicit venue
    /// rejection. An unparseable 4xx body is **not** sufficient.
    DefinitelyNotApplied,

    /// Provably took effect; the response was received and parsed.
    DefinitelyApplied,

    /// Unknown. Timeouts, 5xx, a connection reset mid-flight, an unparseable body.
    ///
    /// Reservations are **not** released and `place` is **not** retried. The order moves
    /// to `Unknown` and the reconciler takes ownership of resolving it.
    Indeterminate,
}

impl Determinacy {
    /// Whether the caller may release any resources it reserved for this request.
    pub fn safe_to_release(self) -> bool {
        matches!(self, Self::DefinitelyNotApplied)
    }

    /// Whether a non-idempotent request (i.e. `place`) may be retried.
    pub fn safe_to_retry_non_idempotent(self) -> bool {
        matches!(self, Self::DefinitelyNotApplied)
    }

    /// Whether an idempotent request (cancel, any read) may be retried. Retrying a
    /// cancel we are unsure about is both safe and desirable.
    pub fn safe_to_retry_idempotent(self) -> bool {
        !matches!(self, Self::DefinitelyApplied)
    }
}

impl fmt::Display for Determinacy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DefinitelyNotApplied => "definitely-not-applied",
            Self::DefinitelyApplied => "definitely-applied",
            Self::Indeterminate => "indeterminate",
        })
    }
}

/// Severity of an operational alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    /// Degraded but still trading.
    Warning,
    /// Stop trading the affected scope.
    Critical,
    /// A correctness failure. Stop everything and do not auto-recover.
    Fatal,
}

/// Named alarm conditions.
///
/// Three of these are singled out as `Fatal` and must never auto-close, because they
/// indicate our own accounting or gating is wrong rather than that the venue is having
/// a bad minute. Auto-recovering from a correctness failure with real money on the book
/// is not acceptable; these require an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AlarmCode {
    // --- Fatal: correctness failures, never auto-close ---
    /// The reservation ledger's pool totals disagree with the sum of its reservations.
    LedgerInvariant,
    /// We traded with ourselves. The pre-trade gate has a hole.
    SelfCrossExecuted,
    /// Live orders exist under a process nonce that is not ours. Another process is
    /// using this API key. Halt, and do *not* cancel them.
    ForeignOrdersDetected,

    // --- Critical ---
    PositionShortfall,
    UnexplainedFill,
    AbandonedOrder,
    JournalStalled,
    OmsInboxSaturated,
    ClockSkewExcessive,
    GasTokenExhausted,
    DrawdownLimit,

    // --- Warning ---
    /// An event arrived for an order id we have no record of.
    ///
    /// Its own code rather than folded into [`Self::OrphanAdopted`] or
    /// [`Self::UnexplainedFill`], because it says something different from either: not
    /// that the venue knows about an order we do not, but that our own driver was
    /// handed an id it never issued. The fix is in this process, not at the venue, and
    /// a census that cannot tell those apart sends the investigation to the wrong
    /// place.
    UnknownOrder,
    InferredCancel,
    ExternalCancel,
    RejectAfterLive,
    DuplicateSubmission,
    ZombieOrderResurrected,
    FeedStale,
    BookHashMismatch,
    OrphanAdopted,
    SolverFallback,
}

impl AlarmCode {
    pub fn severity(self) -> Severity {
        match self {
            Self::LedgerInvariant | Self::SelfCrossExecuted | Self::ForeignOrdersDetected => {
                Severity::Fatal
            }
            Self::PositionShortfall
            | Self::UnexplainedFill
            | Self::AbandonedOrder
            | Self::JournalStalled
            | Self::OmsInboxSaturated
            | Self::ClockSkewExcessive
            | Self::GasTokenExhausted
            | Self::DrawdownLimit => Severity::Critical,
            _ => Severity::Warning,
        }
    }

    /// Whether a circuit breaker tripped by this cause may close again on its own.
    pub fn may_auto_recover(self) -> bool {
        self.severity() < Severity::Fatal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_definite_non_application_permits_a_place_retry() {
        assert!(Determinacy::DefinitelyNotApplied.safe_to_retry_non_idempotent());
        assert!(!Determinacy::Indeterminate.safe_to_retry_non_idempotent());
        assert!(!Determinacy::DefinitelyApplied.safe_to_retry_non_idempotent());
    }

    #[test]
    fn an_indeterminate_result_never_releases_reservations() {
        // The core safety property: if we do not know whether the order exists, we must
        // keep holding the collateral or inventory behind it.
        assert!(!Determinacy::Indeterminate.safe_to_release());
        assert!(!Determinacy::DefinitelyApplied.safe_to_release());
        assert!(Determinacy::DefinitelyNotApplied.safe_to_release());
    }

    #[test]
    fn an_uncertain_cancel_is_retried_because_cancelling_twice_is_harmless() {
        assert!(Determinacy::Indeterminate.safe_to_retry_idempotent());
        assert!(Determinacy::DefinitelyNotApplied.safe_to_retry_idempotent());
        // No point retrying one we know landed.
        assert!(!Determinacy::DefinitelyApplied.safe_to_retry_idempotent());
    }

    #[test]
    fn correctness_failures_never_auto_recover() {
        for code in [
            AlarmCode::LedgerInvariant,
            AlarmCode::SelfCrossExecuted,
            AlarmCode::ForeignOrdersDetected,
        ] {
            assert_eq!(code.severity(), Severity::Fatal);
            assert!(!code.may_auto_recover(), "{code:?} must require an operator");
        }

        // Transient venue problems are allowed to heal.
        assert!(AlarmCode::FeedStale.may_auto_recover());
        assert!(AlarmCode::PositionShortfall.may_auto_recover());
    }
}
