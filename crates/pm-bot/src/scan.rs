//! The `scan` command.
//!
//! Crawls Polymarket, scores every incentivised near-dated market against the capital
//! base, and prints a ranked table. With `--every` it repeats on an interval, which is
//! how the opportunity set gets tracked over time rather than sampled once.

use std::time::Duration;

use anyhow::{Context, Result};
use pm_core::{Qty, Rounding, Usdc};
use pm_scan::{CrawlConfig, Hurdle, Score, chrono_lite, crawl, score};
use rust_decimal::Decimal;

use crate::config::Config;

/// Runs one sweep, or repeats on an interval.
pub async fn run(config: &Config, every: Option<Duration>) -> Result<()> {
    loop {
        let started = std::time::Instant::now();
        match sweep(config).await {
            Ok(sweep) => {
                report(config, &sweep, started.elapsed());
                // Recorded after reporting, and failing to record never ends the run:
                // a full disk should cost the measurement, not the scan.
                if let Err(error) = record_sweep(config, &sweep) {
                    tracing::error!(%error, "could not record this sweep");
                }
            }
            // A failed sweep must not end a long-running watch; the next one may work.
            Err(error) if every.is_some() => {
                tracing::error!(%error, "scan failed; will retry on the next interval")
            }
            Err(error) => return Err(error),
        }

        let Some(interval) = every else {
            return Ok(());
        };
        tracing::info!(seconds = interval.as_secs(), "sleeping until the next scan");
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

/// One sweep's output: scored markets plus the coherence violations found.
struct Sweep {
    scores: Vec<Score>,
    coherence: Vec<(String, pm_scan::coherence::Coherence)>,
    coherence_summary: pm_scan::crawl::CoherenceSummary,
}

async fn sweep(config: &Config) -> Result<Sweep> {
    let hurdle = Hurdle {
        min_daily_return_bps: config.scan_min_return_bps,
        max_days_to_resolution: config.scan_max_days,
        // The same per-market ceiling the risk limits enforce, so the scanner cannot
        // recommend a market the gate would later refuse to fund.
        capital_per_market: config.limits.per_market_limit(),
        ..Hurdle::default()
    };
    let crawl_config = CrawlConfig {
        max_events: config.scan_max_events,
        max_days_to_resolution: config.scan_max_days,
        // An arbitrage of a few shares is a rounding error; require real depth.
        min_arb_sets: rust_decimal::Decimal::from(10),
        rewarded_only: true,
    };

    let today = chrono_lite::Date::parse_prefix(&today_iso())
        .context("could not determine today's date")?;

    let crawled = crawl(&crawl_config, today)
        .await
        .context("crawling Polymarket")?;

    // Summarised before the observations are consumed.
    let coherence_summary = crawled.coherence_summary();

    let mut scores: Vec<Score> = crawled
        .observations
        .into_iter()
        .map(|observation| score(observation, config.max_quote_size, &hurdle))
        .collect();

    // Best first, with tradeable markets always above skipped ones so a long tail of
    // rejections cannot bury a real opportunity.
    scores.sort_by(|a, b| {
        // Rank tradeable markets by total expected reward, not by rate: a rate with no
        // time left to collect it is not an opportunity.
        b.verdict
            .is_tradeable()
            .cmp(&a.verdict.is_tradeable())
            .then(b.expected_total_reward.cmp(&a.expected_total_reward))
            .then(b.daily_return_bps.cmp(&a.daily_return_bps))
    });
    Ok(Sweep {
        scores,
        coherence: crawled.coherence,
        coherence_summary,
    })
}

fn report(config: &Config, sweep: &Sweep, elapsed: Duration) {
    let scores = &sweep.scores;
    let tradeable: Vec<_> = scores
        .iter()
        .filter(|score| score.verdict.is_tradeable())
        .collect();

    println!();
    println!(
        "=== scan {} | {} markets scored in {:.1}s | capital ${} | quote {} shares ===",
        today_iso(),
        scores.len(),
        elapsed.as_secs_f64(),
        config.limits.capital.get(),
        config.max_quote_size,
    );

    if tradeable.is_empty() {
        println!();
        println!("No market clears the hurdle of {}bp/day.", config.scan_min_return_bps);
        println!("The closest candidates, by expected return:");
        println!();
        print_table(scores.iter().take(12));
    } else {
        println!();
        println!("{} market(s) clear the hurdle:", tradeable.len());
        println!();
        print_table(tradeable.iter().take(25).copied());
    }

    // Why everything else was rejected. A scan that returns nothing is only useful if
    // it says what it was looking at.
    let mut reasons: std::collections::BTreeMap<&str, usize> = Default::default();
    for score in scores {
        if !score.verdict.is_tradeable() {
            *reasons.entry(score.verdict.label()).or_default() += 1;
        }
    }
    if !reasons.is_empty() {
        println!();
        let summary: Vec<String> = reasons
            .iter()
            .map(|(label, count)| format!("{count} {label}"))
            .collect();
        println!("rejected: {}", summary.join(", "));
    }

    // Complete-set pricing, from real offers. This column used to report the sum of
    // *midpoints*, which is not a price anyone can trade at: the Spotify group read
    // 0.829 on midpoints while buying the set cost 1.331. Only executable numbers
    // belong here.
    let mut baskets: Vec<(&str, &pm_scan::score::BasketQuote)> = scores
        .iter()
        .filter_map(|score| {
            Some((
                score.observation.event_title.as_str(),
                score.observation.basket.as_ref()?,
            ))
        })
        .collect();
    baskets.sort_by(|a, b| a.0.cmp(b.0));
    baskets.dedup_by(|a, b| a.0 == b.0);

    let tradeable_baskets: Vec<_> = baskets
        .iter()
        .filter(|(_, basket)| basket.has_edge())
        .collect();

    println!();
    if tradeable_baskets.is_empty() {
        println!(
            "complete-set arbitrage: none across {} neg-risk groups priced",
            baskets.len()
        );
    } else {
        println!("complete-set arbitrage (executable, net of fees, size-bounded):");
        println!(
            "  {:>9} {:>9} {:>8} {:>7}  market",
            "net $", "edge/set", "sets", "legs"
        );
        for (title, basket) in tradeable_baskets.iter().take(8) {
            let buying = basket
                .net_buy_edge()
                .is_some_and(|edge| edge > Decimal::ZERO);
            let (edge, sets) = if buying {
                (basket.net_buy_edge().unwrap_or_default(), basket.buyable_sets)
            } else {
                (basket.net_sell_edge(), basket.sellable_sets)
            };
            println!(
                "  {:>9.2} {:>9.4} {:>8} {:>7}  {} [{}]",
                basket.net_profit(),
                edge,
                thousands(sets),
                basket.legs,
                truncate(title, 40),
                if buying { "buy" } else { "sell" },
            );
        }
    }

    // Nesting violations within threshold ladders. A different inconsistency from a
    // group failing to sum to a dollar: "over 110.5" is contained in "over 108.5", so
    // its probability can never be higher, and a violation is riskless.
    let mut arbs: Vec<(&str, &pm_scan::coherence::CoherenceArb)> = sweep
        .coherence
        .iter()
        .flat_map(|(key, result)| result.arbs().iter().map(move |arb| (key.as_str(), arb)))
        .collect();
    arbs.sort_by(|a, b| b.1.net_profit().cmp(&a.1.net_profit()));

    let summary = sweep.coherence_summary;
    println!();
    println!(
        "threshold ladders: {} found, {} readable ({} too short, {} unquoted, {} ambiguous direction, {} disordered)",
        summary.examined,
        summary.usable,
        summary.too_few,
        summary.missing_quotes,
        summary.ambiguous,
        summary.not_monotone,
    );
    if arbs.is_empty() {
        println!("  no nesting violations: every readable ladder is coherent");
    } else {
        println!("threshold-ladder violations (riskless, net of fees, size-bounded):");
        println!("  {:>9} {:>9} {:>8}  position", "net $", "edge/set", "sets");
        for (key, arb) in arbs.iter().take(8) {
            let event = key.split('|').next().unwrap_or_default();
            println!(
                "  {:>9.2} {:>9.4} {:>8}  BUY {} @ {}",
                arb.net_profit(),
                arb.net_edge(),
                thousands(arb.sets),
                truncate(&arb.buy_yes, 44),
                arb.buy_yes_price,
            );
            println!(
                "  {:>9} {:>9} {:>8}  + NO {} @ {}   [{}]",
                "", "", "",
                truncate(&arb.buy_no, 43),
                arb.buy_no_price,
                truncate(event, 24),
            );
        }
    }

    // The groups where a midpoint-based reading would have misled worst. Shown because
    // it is the clearest possible demonstration that wide books make midpoints fiction.
    let mut illusions: Vec<_> = baskets
        .iter()
        .filter_map(|(title, basket)| Some((basket.midpoint_illusion()?, *title, *basket)))
        .filter(|(gap, _, _)| *gap >= Decimal::new(5, 2))
        .collect();
    illusions.sort_by(|a, b| b.0.cmp(&a.0));

    if !illusions.is_empty() {
        println!();
        println!("groups where midpoints understate the real cost of a set:");
        println!(
            "  {:>8} {:>8} {:>8}  market",
            "mid sum", "ask sum", "illusion"
        );
        for (gap, title, basket) in illusions.iter().take(8) {
            println!(
                "  {:>8.3} {:>8.3} {:>8.3}  {}",
                basket.mid_sum.unwrap_or_default(),
                basket.ask_sum.unwrap_or_default(),
                gap,
                truncate(title, 46)
            );
        }
    }

    println!();
}

fn print_table<'a>(scores: impl Iterator<Item = &'a Score>) {
    // `conc` is the fraction of raw band depth the venue actually scores. Low means
    // the competition is parked at the band edge earning little, so a quote placed
    // well inside would outscore a market that looks crowded on raw depth alone.
    println!(
        "{:>7} {:>8} {:>7} {:>6} {:>8} {:>5} {:>8} {:>7} {:>5}  market",
        "bp/day", "$ total", "$/day", "share", "band", "conc", "queue", "min sz", "days"
    );
    println!("{}", "-".repeat(124));

    for score in scores {
        let observation = &score.observation;
        let concentration = observation
            .band_concentration()
            .map(|ratio| format!("{:.2}", ratio))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:>7.1} {:>8.2} {:>7.2} {:>5.2}% {:>8} {:>5} {:>8} {:>7} {:>5}  {} [{}]",
            score.daily_return_bps,
            score.expected_total_reward.get(),
            score.expected_reward_per_day.get(),
            score.reward_share * Decimal::from(100),
            thousands(observation.band_depth),
            concentration,
            thousands(score.queue_ahead),
            thousands(observation.reward_min_size.get()),
            observation.days_to_resolution,
            truncate(&observation.question, 40),
            score.verdict.label(),
        );
    }
}

fn thousands(value: Decimal) -> String {
    let rounded = value.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::ToZero);
    if rounded >= Decimal::from(1_000_000) {
        format!("{:.1}M", rounded / Decimal::from(1_000_000))
    } else if rounded >= Decimal::from(1_000) {
        format!("{:.0}k", rounded / Decimal::from(1_000))
    } else {
        format!("{rounded}")
    }
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// Today's date as `YYYY-MM-DD`, from the system clock.
/// Where the sweep log lives. One file per UTC day, appended to.
pub const RECORD_DIR: &str = "data/scan";

/// Appends one sweep to today's JSONL file.
///
/// Opened in append mode per sweep rather than held open: a long-running scanner that
/// keeps a handle for days cannot be rotated, moved or truncated by anything else, and
/// reopening costs nothing against a five-minute cadence.
fn record_sweep(config: &Config, sweep: &Sweep) -> Result<()> {
    use std::io::Write;

    let record = pm_scan::SweepRecord::build(
        now_iso(),
        &sweep.scores,
        sweep.coherence_summary,
        config.limits.capital.get(),
        config.max_quote_size.get(),
    );
    let line = record.to_jsonl().context("serialising the sweep record")?;

    std::fs::create_dir_all(RECORD_DIR)
        .with_context(|| format!("creating {RECORD_DIR}"))?;
    let path = format!("{RECORD_DIR}/{}.jsonl", today_iso());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {path}"))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("appending to {path}"))?;

    tracing::info!(
        path = %path,
        rewards = record.rewards.len(),
        baskets = record.baskets.len(),
        income_per_day = %record.reward_income_per_day(),
        "sweep recorded"
    );
    Ok(())
}

/// The current UTC instant, to the second, as ISO-8601.
///
/// Seconds are enough: the scan cadence is minutes, and a sub-second field would imply
/// a precision the measurement does not have.
pub(crate) fn now_iso() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso_from_unix_seconds(seconds)
}

/// The pure half of [`now_iso`], so the formatting can be tested against known
/// instants. `div_euclid` rather than `/`, which would round toward zero and put every
/// pre-1970 instant on the wrong day.
fn iso_from_unix_seconds(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let time_of_day = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

pub(crate) fn today_iso() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds / 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Inverse of the civil-date algorithm used in the crawler.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Capital a quote set would tie up, for the header.
#[allow(dead_code)]
fn capital_for(size: Qty) -> Usdc {
    Usdc::from_decimal(size.get(), Rounding::AgainstUs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_timestamp_names_the_instant_it_claims_to() {
        // Every sample in the arrival-rate study is keyed on this. A timestamp that
        // is wrong by a day, or that silently truncates to midnight, makes a time
        // series that looks fine and measures nothing.
        assert_eq!(iso_from_unix_seconds(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_from_unix_seconds(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(iso_from_unix_seconds(86_400), "1970-01-02T00:00:00Z");
        // A real instant, checked by hand: 2026-11-05T12:34:56Z.
        let days = chrono_lite::Date::parse_prefix("2026-11-05")
            .unwrap()
            .days_since(chrono_lite::Date::parse_prefix("1970-01-01").unwrap())
            as i64;
        let stamp = days * 86_400 + 12 * 3600 + 34 * 60 + 56;
        assert_eq!(iso_from_unix_seconds(stamp), "2026-11-05T12:34:56Z");
    }

    #[test]
    fn the_sweep_file_name_and_the_timestamp_agree_on_the_day() {
        // The record lands in today's file and carries today's date inside it. If
        // these ever disagree, a day's worth of samples is filed under the wrong day.
        assert_eq!(now_iso()[..10], today_iso());
    }

    #[test]
    fn the_civil_date_round_trips_against_the_crawler_algorithm() {
        // The two directions must agree, or the "days to resolution" figure is wrong.
        for iso in ["2026-11-01", "2026-12-31", "2027-01-01", "2024-02-29"] {
            let date = chrono_lite::Date::parse_prefix(iso).unwrap();
            let epoch = chrono_lite::Date::parse_prefix("1970-01-01").unwrap();
            let days = date.days_since(epoch) as i64;
            let (year, month, day) = civil_from_days(days);
            assert_eq!(
                format!("{year:04}-{month:02}-{day:02}"),
                iso,
                "round trip failed for {iso}"
            );
        }
    }

    #[test]
    fn large_sizes_are_abbreviated_readably() {
        use rust_decimal_macros::dec;
        assert_eq!(thousands(dec!(850)), "850");
        assert_eq!(thousands(dec!(12400)), "12k");
        assert_eq!(thousands(dec!(1500000)), "1.5M");
    }

    #[test]
    fn long_questions_are_truncated_without_panicking_on_multibyte_text() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        // Character-wise, not byte-wise: slicing bytes here would panic.
        assert_eq!(truncate("héllo wörld", 6), "héllo…");
    }
}
