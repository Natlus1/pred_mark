//! The sweep record: what a scan saw, written down so arrival rate can be measured.
//!
//! # Why this exists
//!
//! Every arbitrage snapshot so far has found about two dollars, and a snapshot cannot
//! tell the difference between *there is no opportunity here* and *there is a $40
//! opportunity twice a week that closes in under a minute*. Those two worlds call for
//! completely different strategies and the scans run so far cannot distinguish them.
//! Only a time series can, so the sweeps get written down.
//!
//! # What gets recorded, and why near-misses are included
//!
//! Recording only the baskets that cleared the fee hurdle would rebuild the same blind
//! spot one level up: a log of nothing is indistinguishable from a detector that
//! stopped working. So every basket with a **gross** edge is recorded even when fees
//! eat it, together with the census of everything examined and refused. The
//! distribution of near-misses is the signal — forty baskets a day at 0.9× the hurdle
//! means something very different from none at all.
//!
//! # Purity
//!
//! [`SweepRecord::build`] takes `at` as an argument rather than reading a clock, in the
//! same shape as `crawl` taking `now` and the match file's loader taking `today`. The
//! file I/O lives in the binary; everything here is a pure transformation that a test
//! can round-trip.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::crawl::CoherenceSummary;
use crate::score::Score;

/// The schema version of a recorded line. A bump is a deliberate migration.
pub const VERSION: u32 = 1;

/// One sweep, as one line of JSONL.
///
/// Every money and size field is a **string** via `rust_decimal::serde::str`. A float
/// here would round silently, in a file whose whole purpose is to be re-read months
/// later and trusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepRecord {
    pub version: u32,
    /// UTC instant the sweep finished, ISO-8601. Supplied by the caller.
    pub at: String,
    pub markets_scored: usize,
    #[serde(with = "rust_decimal::serde::str")]
    pub capital: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub quote_size: Decimal,
    /// Markets that cleared the hurdle, best first.
    pub rewards: Vec<RewardRecord>,
    /// Why the rest did not, counted. The census that makes "found nothing"
    /// distinguishable from "looked at nothing".
    pub refusals: BTreeMap<String, usize>,
    /// Every neg-risk basket showing a gross edge, whether or not fees left anything.
    pub baskets: Vec<BasketRecord>,
    /// How many baskets were priced in total, so the recorded ones have a denominator.
    pub baskets_priced: usize,
    pub ladders: LadderRecord,
}

/// One market worth quoting, as the scan scored it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardRecord {
    pub condition_id: String,
    pub question: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub daily_return_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub expected_reward_per_day: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub reward_share: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub band_depth: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub band_depth_weighted: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub reward_min_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub days_to_resolution: Decimal,
}

/// One complete-set basket that priced below par before fees.
///
/// `net_edge` may be zero or negative: that is the near-miss case, and discarding it
/// would throw away the distribution this file exists to capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasketRecord {
    pub event_title: String,
    pub legs: usize,
    #[serde(with = "rust_decimal::serde::str")]
    pub gross_edge: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_edge: Decimal,
    /// Sets executable at the touch, bounded by the thinnest leg. An edge on one set
    /// is not an opportunity.
    #[serde(with = "rust_decimal::serde::str")]
    pub sets: Decimal,
    /// `net_edge * sets`: what the whole thing is actually worth.
    #[serde(with = "rust_decimal::serde::str")]
    pub net_total: Decimal,
    /// Whether it cleared the hurdle the scanner reports on.
    pub executable: bool,
}

/// The threshold-ladder census for one sweep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LadderRecord {
    pub examined: usize,
    pub usable: usize,
    pub with_arbs: usize,
    pub too_few: usize,
    pub missing_quotes: usize,
    pub ambiguous: usize,
    pub not_monotone: usize,
}

impl From<CoherenceSummary> for LadderRecord {
    fn from(summary: CoherenceSummary) -> Self {
        Self {
            examined: summary.examined,
            usable: summary.usable,
            with_arbs: summary.with_arbs,
            too_few: summary.too_few,
            missing_quotes: summary.missing_quotes,
            ambiguous: summary.ambiguous,
            not_monotone: summary.not_monotone,
        }
    }
}

impl SweepRecord {
    /// Builds a record from a scored sweep.
    ///
    /// `at` is supplied rather than read from a clock, so this is a pure function and a
    /// test can assert on the whole structure.
    pub fn build(
        at: String,
        scores: &[Score],
        ladders: CoherenceSummary,
        capital: Decimal,
        quote_size: Decimal,
    ) -> Self {
        let mut rewards = Vec::new();
        let mut refusals: BTreeMap<String, usize> = BTreeMap::new();

        for score in scores {
            if score.verdict.is_tradeable() {
                let observation = &score.observation;
                rewards.push(RewardRecord {
                    condition_id: observation.condition_id.clone(),
                    question: observation.question.clone(),
                    daily_return_bps: score.daily_return_bps,
                    expected_reward_per_day: score.expected_reward_per_day.get(),
                    reward_share: score.reward_share,
                    band_depth: observation.band_depth,
                    band_depth_weighted: observation.band_depth_weighted,
                    reward_min_size: observation.reward_min_size.get(),
                    days_to_resolution: observation.days_to_resolution,
                });
            } else {
                *refusals.entry(score.verdict.label().to_string()).or_default() += 1;
            }
        }
        rewards.sort_by(|a, b| {
            b.expected_reward_per_day
                .cmp(&a.expected_reward_per_day)
                .then_with(|| a.condition_id.cmp(&b.condition_id))
        });

        // One basket per event. The same basket is attached to every leg's
        // observation, so without this the record would carry nineteen copies of a
        // nineteen-leg group.
        let mut seen: BTreeMap<&str, &crate::score::BasketQuote> = BTreeMap::new();
        for score in scores {
            if let Some(basket) = score.observation.basket.as_ref() {
                seen.entry(score.observation.event_title.as_str())
                    .or_insert(basket);
            }
        }
        let baskets_priced = seen.len();

        let mut baskets: Vec<BasketRecord> = seen
            .into_iter()
            .filter_map(|(title, basket)| {
                // Gross first: an ask sum below one is the condition worth logging,
                // fees or no fees.
                let ask_sum = basket.ask_sum?;
                let gross_edge = Decimal::ONE - ask_sum;
                if gross_edge <= Decimal::ZERO {
                    return None;
                }
                let net_edge = basket.net_buy_edge().unwrap_or_default();
                Some(BasketRecord {
                    event_title: title.to_string(),
                    legs: basket.legs,
                    gross_edge,
                    net_edge,
                    sets: basket.buyable_sets,
                    net_total: net_edge * basket.buyable_sets,
                    executable: basket.has_edge(),
                })
            })
            .collect();
        baskets.sort_by(|a, b| {
            b.net_total
                .cmp(&a.net_total)
                .then_with(|| a.event_title.cmp(&b.event_title))
        });

        Self {
            version: VERSION,
            at,
            markets_scored: scores.len(),
            capital,
            quote_size,
            rewards,
            refusals,
            baskets,
            baskets_priced,
            ladders: ladders.into(),
        }
    }

    /// Total modelled income per day across everything that cleared the hurdle.
    pub fn reward_income_per_day(&self) -> Decimal {
        self.rewards
            .iter()
            .map(|record| record.expected_reward_per_day)
            .sum()
    }

    /// One line of JSONL, newline included.
    pub fn to_jsonl(&self) -> Result<String, serde_json::Error> {
        Ok(format!("{}\n", serde_json::to_string(self)?))
    }
}

/// Reads a day's worth of records, skipping lines that will not parse.
///
/// A corrupt line — a half-written record from a process killed mid-append — must cost
/// that line and not the study. The count of skipped lines is returned rather than
/// logged, so a caller cannot fail to notice.
pub fn read_jsonl(contents: &str) -> (Vec<SweepRecord>, usize) {
    let mut records = Vec::new();
    let mut skipped = 0;
    for line in contents.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SweepRecord>(line) {
            Ok(record) => records.push(record),
            Err(_) => skipped += 1,
        }
    }
    (records, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::{BasketQuote, MarketObservation, SkipReason, Verdict};
    use pm_core::{Qty, Usdc};
    use rust_decimal_macros::dec;

    fn observation(id: &str, question: &str) -> MarketObservation {
        MarketObservation {
            event_title: format!("event for {id}"),
            question: question.to_string(),
            condition_id: id.to_string(),
            slug: id.to_string(),
            best_bid: Some(dec!(0.49)),
            best_ask: Some(dec!(0.51)),
            tick_size: dec!(0.01),
            min_order_size: Qty::new(dec!(5)).unwrap(),
            touch_depth: dec!(100),
            band_depth: dec!(1000),
            band_depth_weighted: dec!(300),
            reward_rate_per_day: dec!(100),
            reward_max_spread_cents: dec!(3),
            reward_min_size: Qty::new(dec!(50)).unwrap(),
            liquidity: Usdc::exact(dec!(50000)),
            volume_24h: Usdc::exact(dec!(10000)),
            days_to_resolution: dec!(7),
            neg_risk: true,
            basket: None,
        }
    }

    fn scored(id: &str, verdict: Verdict, per_day: Decimal) -> Score {
        Score {
            observation: observation(id, "Will something happen?"),
            verdict,
            capital_required: Usdc::exact(dec!(50)),
            reward_share: dec!(0.047619047619047619047619048),
            expected_reward_per_day: Usdc::exact(per_day),
            expected_total_reward: Usdc::exact(per_day * dec!(7)),
            earning_days: dec!(7),
            daily_return_bps: dec!(123.456),
            has_spread_room: true,
            queue_ahead: dec!(100),
        }
    }

    #[test]
    fn a_record_round_trips_through_jsonl_without_losing_a_digit() {
        // The exactness invariant, at the one place nobody would notice it breaking.
        // The share below is a repeating decimal at full Decimal precision; a float
        // round-trip would quietly truncate it.
        let scores = vec![scored("0xaa", Verdict::Quote, dec!(1.234567))];
        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &scores,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );

        let line = record.to_jsonl().expect("serialises");
        assert!(line.ends_with('\n'), "JSONL lines must be newline-terminated");
        let (back, skipped) = read_jsonl(&line);
        assert_eq!(skipped, 0);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0], record, "a round trip must change nothing at all");
        assert_eq!(
            back[0].rewards[0].reward_share,
            dec!(0.047619047619047619047619048)
        );
    }

    #[test]
    fn money_is_written_as_a_string_so_no_reader_can_parse_it_as_a_float() {
        // JSON numbers are IEEE doubles to most readers, including every scripting
        // language anyone will analyse this file with. Quoting them is what stops a
        // 28-digit Decimal becoming a 17-digit float on the way out.
        let scores = vec![scored("0xaa", Verdict::Quote, dec!(1.10))];
        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &scores,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );
        let line = record.to_jsonl().expect("serialises");

        for field in [
            "capital",
            "quote_size",
            "expected_reward_per_day",
            "reward_share",
            "band_depth_weighted",
        ] {
            assert!(
                line.contains(&format!(r#""{field}":""#)),
                "{field} must be quoted, got {line}"
            );
        }
        // The precision that would not survive a float: 28 significant digits.
        assert!(line.contains(r#""reward_share":"0.047619047619047619047619048""#));
    }

    #[test]
    fn refusals_are_counted_so_a_quiet_sweep_is_not_an_empty_one() {
        // Without this a day of logs reading "no opportunities" is indistinguishable
        // from a detector that stopped looking.
        let scores = vec![
            scored("0xaa", Verdict::Quote, dec!(1)),
            scored("0xbb", Verdict::Skip(SkipReason::DrownedOut), Decimal::ZERO),
            scored("0xcc", Verdict::Skip(SkipReason::DrownedOut), Decimal::ZERO),
            scored(
                "0xdd",
                Verdict::Skip(SkipReason::CannotAffordMinSize),
                Decimal::ZERO,
            ),
        ];
        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &scores,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );

        assert_eq!(record.markets_scored, 4);
        assert_eq!(record.rewards.len(), 1);
        assert_eq!(record.refusals.get("drowned out"), Some(&2));
        assert_eq!(record.refusals.get("cannot afford reward min"), Some(&1));
    }

    #[test]
    fn a_basket_that_fees_ate_is_still_recorded_as_a_near_miss() {
        // The distribution of near-misses is the whole point. A basket costing 0.995
        // gross is the event worth knowing the frequency of, even when fees leave
        // nothing on this particular pass.
        let mut score = scored("0xaa", Verdict::Skip(SkipReason::BelowHurdle), Decimal::ZERO);
        score.observation.basket = Some(BasketQuote {
            legs: 4,
            ask_sum: Some(dec!(0.995)),
            bid_sum: dec!(0.90),
            mid_sum: Some(dec!(0.95)),
            uncertainty: dec!(0.02),
            buyable_sets: dec!(20),
            sellable_sets: dec!(20),
            fee_per_set: dec!(0.01),
        });

        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &[score],
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );

        assert_eq!(record.baskets_priced, 1);
        assert_eq!(record.baskets.len(), 1, "a gross edge is recorded regardless");
        assert_eq!(record.baskets[0].gross_edge, dec!(0.005));
        assert!(
            !record.baskets[0].executable,
            "a cent of fees against half a cent of edge is not executable"
        );
    }

    #[test]
    fn a_basket_with_no_gross_edge_is_not_recorded_but_is_still_counted() {
        // Otherwise every sweep would carry hundreds of lines saying "this group costs
        // more than a dollar", which is the normal state of the world.
        let mut score = scored("0xaa", Verdict::Skip(SkipReason::BelowHurdle), Decimal::ZERO);
        score.observation.basket = Some(BasketQuote {
            legs: 4,
            ask_sum: Some(dec!(1.05)),
            bid_sum: dec!(0.90),
            mid_sum: Some(dec!(0.97)),
            uncertainty: dec!(0.02),
            buyable_sets: dec!(20),
            sellable_sets: dec!(20),
            fee_per_set: dec!(0.01),
        });

        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &[score],
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );

        assert!(record.baskets.is_empty());
        assert_eq!(
            record.baskets_priced, 1,
            "the denominator survives even when nothing qualifies"
        );
    }

    #[test]
    fn one_basket_is_recorded_per_event_not_one_per_leg() {
        // The basket is attached to every leg's observation, so the naive version
        // writes nineteen identical records for a nineteen-leg group.
        let basket = BasketQuote {
            legs: 3,
            ask_sum: Some(dec!(0.99)),
            bid_sum: dec!(0.90),
            mid_sum: Some(dec!(0.95)),
            uncertainty: dec!(0.02),
            buyable_sets: dec!(20),
            sellable_sets: dec!(20),
            fee_per_set: Decimal::ZERO,
        };
        let mut legs = Vec::new();
        for id in ["0xaa", "0xbb", "0xcc"] {
            let mut score = scored(id, Verdict::Skip(SkipReason::BelowHurdle), Decimal::ZERO);
            score.observation.event_title = "one event".to_string();
            score.observation.basket = Some(basket.clone());
            legs.push(score);
        }

        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &legs,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );
        assert_eq!(record.baskets.len(), 1);
        assert_eq!(record.baskets_priced, 1);
    }

    #[test]
    fn a_half_written_line_costs_that_line_and_not_the_study() {
        // A process killed mid-append leaves a truncated line. Losing a day of
        // measurement to it would be a worse failure than losing one sample.
        let scores = vec![scored("0xaa", Verdict::Quote, dec!(1))];
        let good = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &scores,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        )
        .to_jsonl()
        .expect("serialises");

        let contents = format!("{good}{{\"version\":1,\"at\":\"2026-11-0");
        let (records, skipped) = read_jsonl(&contents);
        assert_eq!(records.len(), 1);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn the_days_income_is_the_sum_of_what_cleared_the_hurdle() {
        let scores = vec![
            scored("0xaa", Verdict::Quote, dec!(1.25)),
            scored("0xbb", Verdict::Marginal, dec!(0.75)),
            scored("0xcc", Verdict::Skip(SkipReason::DrownedOut), dec!(99)),
        ];
        let record = SweepRecord::build(
            "2026-11-05T12:00:00Z".to_string(),
            &scores,
            CoherenceSummary::default(),
            dec!(1000),
            dec!(50),
        );
        assert_eq!(record.reward_income_per_day(), dec!(2.00));
    }
}
