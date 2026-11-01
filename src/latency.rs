use std::{collections::VecDeque, time::SystemTime};

const DEFAULT_WINDOW_SIZE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencySummary {
    pub latest_ms: i64,
    pub average_ms: f64,
    pub p95_ms: i64,
    pub min_ms: i64,
    pub max_ms: i64,
    pub samples: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockAdjustedLatencySummary {
    pub corrected: LatencySummary,
    /// The unadjusted local receive time minus the exchange event timestamp.
    pub raw_latest_ms: i64,
    /// Estimated local-minus-server clock offset, using the lowest raw age in
    /// the rolling window as the network-delay floor.
    pub local_minus_server_ms: i64,
}

/// Rolling latency samples. Quantiles and averages cover the most recent 256
/// observations, preventing a long-running process from growing without bound.
#[derive(Debug)]
pub struct LatencyMonitor {
    snapshot_age: RollingSamples,
    delta_age: RollingSamples,
    heartbeat_rtt: RollingSamples,
}

impl Default for LatencyMonitor {
    fn default() -> Self {
        Self {
            snapshot_age: RollingSamples::new(DEFAULT_WINDOW_SIZE),
            delta_age: RollingSamples::new(DEFAULT_WINDOW_SIZE),
            heartbeat_rtt: RollingSamples::new(DEFAULT_WINDOW_SIZE),
        }
    }
}

impl LatencyMonitor {
    /// Records local receive time minus the exchange-provided Unix timestamp.
    /// A negative value indicates clock skew, not negative network latency.
    pub fn record_snapshot(&mut self, timestamp: &str) -> Option<LatencySummary> {
        let age_ms = event_age_ms(timestamp, SystemTime::now())?;
        self.snapshot_age.record(age_ms);
        self.snapshot_age.summary()
    }

    pub fn record_delta(&mut self, timestamp: &str) -> Option<ClockAdjustedLatencySummary> {
        let age_ms = event_age_ms(timestamp, SystemTime::now())?;
        self.delta_age.record(age_ms);
        let raw = self.delta_age.summary()?;
        let local_minus_server_ms = raw.min_ms;
        Some(ClockAdjustedLatencySummary {
            corrected: self.delta_age.summary_shifted(local_minus_server_ms)?,
            raw_latest_ms: raw.latest_ms,
            local_minus_server_ms,
        })
    }

    pub fn record_heartbeat_rtt(&mut self, rtt_ms: i64) -> LatencySummary {
        self.heartbeat_rtt.record(rtt_ms);
        self.heartbeat_rtt
            .summary()
            .expect("a sample was just recorded")
    }
}

fn event_age_ms(timestamp: &str, received_at: SystemTime) -> Option<i64> {
    let event_ms = timestamp.parse::<i128>().ok()?;
    let received_ms = received_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis() as i128;
    i64::try_from(received_ms - event_ms).ok()
}

#[derive(Debug)]
struct RollingSamples {
    values: VecDeque<i64>,
    capacity: usize,
}

impl RollingSamples {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            values: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn record(&mut self, value: i64) {
        if self.values.len() == self.capacity {
            self.values.pop_front();
        }
        self.values.push_back(value);
    }

    fn summary(&self) -> Option<LatencySummary> {
        self.summary_shifted(0)
    }

    fn summary_shifted(&self, offset: i64) -> Option<LatencySummary> {
        let latest_ms = *self.values.back()?;
        let samples = self.values.len();
        let shifted = |value: i64| value.saturating_sub(offset);
        let sum: i128 = self
            .values
            .iter()
            .map(|value| i128::from(shifted(*value)))
            .sum();
        let mut sorted: Vec<_> = self.values.iter().map(|value| shifted(*value)).collect();
        sorted.sort_unstable();
        let p95_index = (samples * 95).div_ceil(100).saturating_sub(1);

        Some(LatencySummary {
            latest_ms: shifted(latest_ms),
            average_ms: sum as f64 / samples as f64,
            p95_ms: sorted[p95_index],
            min_ms: sorted[0],
            max_ms: sorted[samples - 1],
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn computes_event_age_from_unix_milliseconds() {
        let received_at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_250);
        assert_eq!(event_age_ms("1000", received_at), Some(250));
        assert_eq!(event_age_ms("1500", received_at), Some(-250));
        assert_eq!(event_age_ms("invalid", received_at), None);
    }

    #[test]
    fn calculates_rolling_statistics_and_evicts_old_samples() {
        let mut samples = RollingSamples::new(3);
        for value in [100, 20, 30, 40] {
            samples.record(value);
        }

        let summary = samples.summary().unwrap();
        assert_eq!(summary.latest_ms, 40);
        assert_eq!(summary.min_ms, 20);
        assert_eq!(summary.max_ms, 40);
        assert_eq!(summary.p95_ms, 40);
        assert_eq!(summary.average_ms, 30.0);
        assert_eq!(summary.samples, 3);
    }

    #[test]
    fn clock_adjustment_removes_negative_age_floor() {
        let mut samples = RollingSamples::new(4);
        for value in [-11, -5, 3, 213] {
            samples.record(value);
        }

        let summary = samples.summary_shifted(-11).unwrap();
        assert_eq!(summary.latest_ms, 224);
        assert_eq!(summary.min_ms, 0);
        assert_eq!(summary.max_ms, 224);
        assert_eq!(summary.p95_ms, 224);
    }
}
