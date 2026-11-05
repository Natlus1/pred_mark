//! Fetching the data the scanner scores.
//!
//! Two phases, so a broad sweep stays cheap:
//!
//! 1. **Gamma** enumerates open events with their reward configuration, tick size and
//!    lifecycle flags. One request per page, no per-market cost.
//! 2. **CLOB `POST /books`** fetches real depth for the shortlist in batches. This is
//!    the expensive half, so only markets that survive the cheap filters reach it.
//!
//! The depth is where the answer actually lives: Gamma's `liquidity` figure says
//! nothing about how much size is sitting inside the *reward band*, and that ratio is
//! what decides whether a small book earns anything.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use pm_core::{FeeSchedule, Liquidity, Price, Qty, Tick, Usdc, blank_numbers, extract_numbers};
use pm_rewards::{RestingLevel, RewardParams};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use crate::score::{BasketQuote, MarketObservation};
use pm_signal::coherence::{Coherence, CoherenceProblem, ThresholdQuote, analyse};

const GAMMA_URL: &str = "https://gamma-api.polymarket.com";
const CLOB_URL: &str = "https://clob.polymarket.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// The venue accepts a list; keeping batches modest avoids oversized requests and
/// keeps a single failure from losing the whole sweep.
const BOOK_BATCH: usize = 40;

#[derive(Debug, Error)]
pub enum CrawlError {
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("could not decode {what}: {detail}")]
    Decode { what: &'static str, detail: String },
}

#[derive(Debug, Clone, Copy)]
pub struct CrawlConfig {
    /// How many events to pull from Gamma, newest-by-volume first.
    pub max_events: usize,
    /// Skip events resolving further out than this.
    pub max_days_to_resolution: Decimal,
    /// Smallest executable size for a coherence arbitrage to be worth reporting.
    pub min_arb_sets: Decimal,
    /// Only consider markets with a funded reward programme. Without one the revenue
    /// would have to come from spread capture, which the scorer deliberately refuses to
    /// put a number on.
    pub rewarded_only: bool,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            max_events: 300,
            max_days_to_resolution: Decimal::from(14),
            min_arb_sets: Decimal::from(10),
            rewarded_only: true,
        }
    }
}

/// Fetches and assembles observations for everything worth scoring.
pub async fn crawl(
    config: &CrawlConfig,
    now: chrono_lite::Date,
) -> Result<Crawled, CrawlError> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?;

    let events = fetch_events(&client, config.max_events).await?;
    let mut shortlist: Vec<Pending> = Vec::new();

    // Pricing a basket executably needs the book for *every* leg of the group, not
    // only the legs that happen to be rewarded and near-dated. Those extra tokens are
    // collected here and fetched in the same batched call.
    let mut basket_tokens: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut basket_fees: BTreeMap<String, FeeSchedule> = BTreeMap::new();
    for event in &events {
        if !event.neg_risk {
            continue;
        }
        let legs: Vec<String> = event
            .markets
            .iter()
            .filter(|market| market.active && !market.closed)
            .filter_map(GammaMarket::yes_token)
            .collect();
        if !legs.is_empty() {
            // Every leg of a group carries the same schedule in practice; take the
            // first deployed one rather than assuming a rate.
            let fees = event
                .markets
                .iter()
                .find(|market| market.active && !market.closed)
                .map(GammaMarket::fee_schedule)
                .unwrap_or(FeeSchedule::ZERO);
            basket_fees.insert(event.key(), fees);
            basket_tokens.insert(event.key(), legs);
        }
    }

    // Threshold families: markets within one event whose questions differ only in a
    // single number. Their events nest, so their prices must be monotone in that
    // number -- a separate coherence condition from a group summing to a dollar.
    let mut family_tokens: BTreeMap<String, Vec<FamilyMember>> = BTreeMap::new();
    for event in &events {
        for (shape, members) in threshold_families(event) {
            family_tokens.insert(format!("{}|{shape}", event.key()), members);
        }
    }

    for event in &events {
        for market in &event.markets {
            // `active` is the flag that distinguishes a deployed market from the
            // undeployed padding every neg-risk group carries. `acceptingOrders` is
            // NOT a substitute: live capture shows placeholders report it as `true`.
            if !market.active
                || market.closed
                || !market.accepting_orders
                || !market.enable_order_book
            {
                continue;
            }
            let days = days_until(&market.end_date_iso, &event.end_date, now);
            if days > config.max_days_to_resolution {
                continue;
            }
            let rate = market.daily_reward_rate();
            if config.rewarded_only && rate <= Decimal::ZERO {
                continue;
            }
            let Some(yes_token) = market.yes_token() else {
                continue;
            };

            shortlist.push(Pending {
                token: yes_token,
                event_title: event.title.clone(),
                question: market.question.clone(),
                condition_id: market.condition_id.clone(),
                slug: market.slug.clone(),
                reward_rate_per_day: rate,
                reward_max_spread_cents: market.rewards_max_spread.unwrap_or_default(),
                reward_min_size: Qty::new(market.rewards_min_size.unwrap_or_default())
                    .unwrap_or(Qty::ZERO),
                liquidity: usdc(market.liquidity_num()),
                volume_24h: usdc(market.volume_24h()),
                days_to_resolution: days,
                neg_risk: event.neg_risk,
                event_key: event.key(),
            });
        }
    }

    // One deduplicated fetch covering both the markets being scored and every leg of
    // the neg-risk groups they belong to.
    let mut wanted: BTreeSet<String> =
        shortlist.iter().map(|p| p.token.clone()).collect();
    for legs in basket_tokens.values() {
        wanted.extend(legs.iter().cloned());
    }
    for members in family_tokens.values() {
        wanted.extend(members.iter().map(|(_, token, _)| token.clone()));
    }
    let books = fetch_books(&client, &wanted.into_iter().collect::<Vec<_>>()).await?;

    // Price each group's complete set from real offers, once per event.
    let baskets: BTreeMap<String, BasketQuote> = basket_tokens
        .iter()
        .filter_map(|(key, legs)| {
            let fees = *basket_fees.get(key)?;
            Some((key.clone(), price_basket(legs, &books, fees)?))
        })
        .collect();

    let coherence: Vec<(String, Coherence)> = family_tokens
        .iter()
        .map(|(key, members)| {
            let quotes: Vec<ThresholdQuote> = members
                .iter()
                .filter_map(|(threshold, token, label)| {
                    let book = books.get(token)?;
                    Some(ThresholdQuote {
                        threshold: *threshold,
                        best_bid: book.best_bid(),
                        best_ask: book.best_ask(),
                        bid_size: book.size_at_best_bid(),
                        ask_size: book.size_at_best_ask(),
                        label: label.clone(),
                    })
                })
                .collect();
            let fees = basket_fees
                .get(key.split('|').next().unwrap_or_default())
                .copied()
                .unwrap_or(FeeSchedule::ZERO);
            (key.clone(), analyse(&quotes, fees, config.min_arb_sets))
        })
        .collect();

    Ok(Crawled {
        coherence,
        observations: shortlist
        .into_iter()
        .filter_map(|pending| {
            let book = books.get(&pending.token)?;
            let basket = baskets.get(&pending.event_key).cloned();
            Some(pending.into_observation(book, basket))
        })
        .collect(),
    })
}

/// Everything a sweep produced.
pub struct Crawled {
    pub observations: Vec<MarketObservation>,
    /// Every threshold ladder analysed, keyed by `event|shape`.
    ///
    /// Families that yielded no arbitrage are retained deliberately. Reporting only
    /// the breaches makes "we found nothing" indistinguishable from "we looked at
    /// nothing", and a silently broken detector is worse than an absent one.
    pub coherence: Vec<(String, Coherence)>,
}

impl Crawled {
    /// How many ladders were usable, and why the rest were not.
    pub fn coherence_summary(&self) -> CoherenceSummary {
        let mut summary = CoherenceSummary {
            examined: self.coherence.len(),
            ..Default::default()
        };
        for (_, result) in &self.coherence {
            match result.problem() {
                None => {
                    summary.usable += 1;
                    summary.with_arbs += usize::from(!result.arbs().is_empty());
                }
                Some(CoherenceProblem::TooFewMembers) => summary.too_few += 1,
                Some(CoherenceProblem::MissingQuotes) => summary.missing_quotes += 1,
                Some(CoherenceProblem::DirectionAmbiguous) => summary.ambiguous += 1,
                Some(CoherenceProblem::NotMonotone) => summary.not_monotone += 1,
            }
        }
        summary
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoherenceSummary {
    pub examined: usize,
    pub usable: usize,
    pub with_arbs: usize,
    pub too_few: usize,
    pub missing_quotes: usize,
    pub ambiguous: usize,
    pub not_monotone: usize,
}

/// One member of a threshold ladder: its varying number, its YES token, and the
/// question it came from.
type FamilyMember = (Decimal, String, String);

/// Groups an event's markets into threshold families.
///
/// A family is a set of questions identical except for one number -- `O/U 108.5` and
/// `O/U 110.5`, or `Spread: Chiefs (-4.5)` and `(-8.5)`. Questions carrying *two*
/// varying numbers are excluded deliberately: `0 - 1` scorelines and `340-359` buckets
/// are mutually exclusive outcomes, not nested ones, and their coherence condition is
/// the sum-to-one already handled elsewhere.
fn threshold_families(event: &GammaEvent) -> Vec<(String, Vec<FamilyMember>)> {
    let mut shapes: BTreeMap<String, Vec<FamilyMember>> = BTreeMap::new();

    for market in &event.markets {
        if !market.active || market.closed || !market.enable_order_book {
            continue;
        }
        let numbers = extract_numbers(&market.question);
        if numbers.len() != 1 {
            continue;
        }
        let Some(token) = market.yes_token() else {
            continue;
        };
        shapes
            .entry(blank_numbers(&market.question))
            .or_default()
            .push((numbers[0], token, market.question.clone()));
    }

    shapes
        .into_iter()
        .filter(|(_, members)| {
            if members.len() < pm_signal::coherence::MIN_FAMILY {
                return false;
            }
            // Repeated thresholds mean the shape is not really a ladder.
            let mut seen: Vec<Decimal> = members.iter().map(|(n, _, _)| *n).collect();
            seen.sort();
            seen.dedup();
            seen.len() == members.len()
        })
        .collect()
}

/// Prices a complete set from the touch of every leg.
///
/// Returns `None` for a group with no legs. A group where some leg has no offer still
/// returns a quote, with `ask_sum: None` -- that set cannot be bought at any price,
/// which is information, not an absence of it.
fn price_basket(
    legs: &[String],
    books: &BTreeMap<String, Book>,
    fees: FeeSchedule,
) -> Option<BasketQuote> {
    if legs.is_empty() {
        return None;
    }

    let mut ask_sum = Some(Decimal::ZERO);
    let mut bid_sum = Decimal::ZERO;
    let mut mid_sum = Some(Decimal::ZERO);
    let mut spread_total = Decimal::ZERO;
    // A basket is only as deep as its shallowest leg, so these are minima.
    let mut buyable = Decimal::MAX;
    let mut sellable = Decimal::MAX;
    let mut fee_per_set = Decimal::ZERO;
    let fine_tick = Tick::new(Decimal::new(1, 6)).ok()?;
    let one = Qty::new(Decimal::ONE).ok()?;

    for leg in legs {
        let Some(book) = books.get(leg) else {
            // A leg we could not price makes the whole basket unpriceable, rather
            // than silently cheaper by one outcome.
            return None;
        };
        let bid = book.best_bid();
        let ask = book.best_ask();

        match ask {
            Some(ask) => {
                ask_sum = ask_sum.map(|sum| sum + ask);
                buyable = buyable.min(book.size_at_best_ask());
                // Every leg is crossed, so every leg pays the taker rate.
                if let Ok(price) = Price::new(ask, fine_tick) {
                    fee_per_set += fees.charge(Liquidity::Taker, price, one).get();
                }
            }
            None => {
                ask_sum = None;
                buyable = Decimal::ZERO;
            }
        }
        match bid {
            Some(bid) => {
                bid_sum += bid;
                sellable = sellable.min(book.size_at_best_bid());
            }
            None => sellable = Decimal::ZERO,
        }

        match (bid, ask) {
            (Some(bid), Some(ask)) => {
                mid_sum = mid_sum.map(|sum| sum + (bid + ask) / Decimal::TWO);
                spread_total += ask - bid;
            }
            _ => mid_sum = None,
        }
    }

    Some(BasketQuote {
        legs: legs.len(),
        ask_sum,
        bid_sum,
        mid_sum,
        uncertainty: spread_total / Decimal::TWO,
        buyable_sets: if buyable == Decimal::MAX {
            Decimal::ZERO
        } else {
            buyable
        },
        sellable_sets: if sellable == Decimal::MAX {
            Decimal::ZERO
        } else {
            sellable
        },
        fee_per_set,
    })
}

struct Pending {
    token: String,
    event_title: String,
    question: String,
    condition_id: String,
    slug: String,
    reward_rate_per_day: Decimal,
    reward_max_spread_cents: Decimal,
    reward_min_size: Qty,
    liquidity: Usdc,
    volume_24h: Usdc,
    days_to_resolution: Decimal,
    neg_risk: bool,
    event_key: String,
}

impl Pending {
    fn into_observation(
        self,
        book: &Book,
        basket: Option<BasketQuote>,
    ) -> MarketObservation {
        let best_bid = book.best_bid();
        let best_ask = book.best_ask();
        let mid = match (best_bid, best_ask) {
            (Some(bid), Some(ask)) => Some((bid + ask) / Decimal::TWO),
            _ => None,
        };
        // Built once, here, because this is where the venue's cents become a price.
        let reward_params = RewardParams::from_venue(
            self.reward_max_spread_cents,
            self.reward_min_size,
            self.reward_rate_per_day,
        );

        MarketObservation {
            event_title: self.event_title,
            question: self.question,
            condition_id: self.condition_id,
            slug: self.slug,
            best_bid,
            best_ask,
            tick_size: book.tick_size.unwrap_or(Decimal::new(1, 2)),
            min_order_size: Qty::new(book.min_order_size.unwrap_or(Decimal::ONE))
                .unwrap_or(Qty::ZERO),
            touch_depth: book.size_at_best_bid(),
            band_depth: mid
                .map(|mid| book.depth_within(mid, reward_params.max_spread))
                .unwrap_or(Decimal::ZERO),
            band_depth_weighted: mid
                .map(|mid| book.scored_depth_within(mid, &reward_params))
                .unwrap_or(Decimal::ZERO),
            reward_rate_per_day: self.reward_rate_per_day,
            reward_max_spread_cents: self.reward_max_spread_cents,
            reward_min_size: self.reward_min_size,
            liquidity: self.liquidity,
            volume_24h: self.volume_24h,
            days_to_resolution: self.days_to_resolution,
            neg_risk: self.neg_risk,
            basket,
        }
    }
}

// ---------------------------------------------------------------------------
// Gamma
// ---------------------------------------------------------------------------

async fn fetch_events(
    client: &reqwest::Client,
    limit: usize,
) -> Result<Vec<GammaEvent>, CrawlError> {
    let mut events = Vec::new();
    let mut offset = 0usize;

    // Gamma caps a page; walk until we have enough or it runs out.
    while events.len() < limit {
        let page = (limit - events.len()).min(100);
        let url = format!(
            "{GAMMA_URL}/events?closed=false&archived=false&limit={page}&offset={offset}\
             &order=volume24hr&ascending=false"
        );
        let batch: Vec<GammaEvent> = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .map_err(|error| CrawlError::Decode {
                what: "events",
                detail: error.to_string(),
            })?;

        if batch.is_empty() {
            break;
        }
        offset += batch.len();
        events.extend(batch);
    }
    Ok(events)
}

/// A venue-neutral summary of one Polymarket market, for cross-venue matching.
///
/// Deliberately separate from [`MarketObservation`], which is shaped for scoring and
/// carries no prose. This carries the prose and no scoring, because the two consumers
/// want opposite things and merging them would give each the other's baggage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogueMarket {
    pub condition_id: String,
    pub event_slug: String,
    pub event_title: String,
    pub question: String,
    pub slug: String,
    pub end_date_iso: Option<String>,
    /// Verbatim, for the human confirming a match.
    pub description: Option<String>,
    pub resolution_source: Option<String>,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub volume_24h: Decimal,
    pub neg_risk: bool,
}

impl CatalogueMarket {
    /// Midpoint, or `None` on a one-sided book. Used only as a polarity hint.
    pub fn mid(&self) -> Option<Decimal> {
        let (bid, ask) = (self.best_bid?, self.best_ask?);
        if bid.is_zero() && ask.is_zero() {
            return None;
        }
        Some((bid + ask) / Decimal::TWO)
    }

    /// The resolution prose both fields together, for display.
    pub fn rules(&self) -> String {
        let mut out = self.description.clone().unwrap_or_default();
        if let Some(source) = &self.resolution_source
            && !source.is_empty()
        {
            out.push_str("\nSource: ");
            out.push_str(source);
        }
        out
    }
}

/// Enumerates open Polymarket markets without fetching a single order book.
///
/// A thin public wrapper over the crawler's existing event fetch. Matching is a
/// text-and-dates problem, so it has no business paying for depth.
pub async fn catalogue(max_events: usize) -> Result<Vec<CatalogueMarket>, CrawlError> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    let events = fetch_events(&client, max_events).await?;

    let mut out = Vec::new();
    for event in events {
        for market in &event.markets {
            if !market.active || market.closed || !market.enable_order_book {
                continue;
            }
            out.push(CatalogueMarket {
                condition_id: market.condition_id.clone(),
                event_slug: event.key(),
                event_title: event.title.clone(),
                question: market.question.clone(),
                slug: market.slug.clone(),
                end_date_iso: market
                    .end_date_iso
                    .clone()
                    .or_else(|| event.end_date.clone()),
                description: market.description.clone(),
                resolution_source: market.resolution_source.clone(),
                best_bid: market.best_bid,
                best_ask: market.best_ask,
                volume_24h: market.volume_24hr.unwrap_or_default(),
                neg_risk: event.neg_risk,
            });
        }
    }
    // Canonical order, so a proposal list is diffable between runs.
    out.sort_by(|a, b| a.condition_id.cmp(&b.condition_id));
    Ok(out)
}

fn days_until(
    market_end: &Option<String>,
    event_end: &Option<String>,
    now: chrono_lite::Date,
) -> Decimal {
    market_end
        .as_deref()
        .or(event_end.as_deref())
        .and_then(chrono_lite::Date::parse_prefix)
        .map(|end| Decimal::from(end.days_since(now)))
        // An event with no stated end is treated as distant rather than imminent: the
        // safe direction when the number gates how long capital is locked up.
        .unwrap_or(Decimal::from(9999))
}

fn usdc(value: Decimal) -> Usdc {
    Usdc::from_decimal(value, pm_core::Rounding::ForUs)
}

#[derive(Debug, Deserialize)]
struct GammaEvent {
    #[serde(default)]
    title: String,
    #[serde(default)]
    slug: String,
    #[serde(default, rename = "negRisk")]
    neg_risk: bool,
    #[serde(default, rename = "endDate")]
    end_date: Option<String>,
    #[serde(default)]
    markets: Vec<GammaMarket>,
}

#[derive(Debug, Deserialize)]
struct GammaMarket {
    #[serde(default)]
    question: String,
    #[serde(default)]
    slug: String,
    #[serde(default, rename = "conditionId")]
    condition_id: String,
    #[serde(default, rename = "clobTokenIds")]
    clob_token_ids: Value,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    closed: bool,
    #[serde(default, rename = "acceptingOrders")]
    accepting_orders: bool,
    #[serde(default, rename = "enableOrderBook")]
    enable_order_book: bool,
    #[serde(default, rename = "endDateIso")]
    end_date_iso: Option<String>,
    #[serde(default, rename = "feesEnabled")]
    fees_enabled: bool,
    #[serde(default, rename = "feeSchedule")]
    fee_schedule: Option<GammaFeeSchedule>,
    #[serde(default, rename = "clobRewards")]
    clob_rewards: Vec<GammaReward>,
    #[serde(default, rename = "rewardsMaxSpread")]
    rewards_max_spread: Option<Decimal>,
    #[serde(default, rename = "rewardsMinSize")]
    rewards_min_size: Option<Decimal>,
    #[serde(default, rename = "liquidityNum")]
    liquidity_num: Option<Decimal>,
    #[serde(default, rename = "volume24hr")]
    volume_24hr: Option<Decimal>,
    /// Verbatim resolution prose. Not used for scoring; carried so a human comparing
    /// this market against another venue's can read both rulebooks side by side.
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "resolutionSource")]
    resolution_source: Option<String>,
    #[serde(default, rename = "bestBid")]
    best_bid: Option<Decimal>,
    #[serde(default, rename = "bestAsk")]
    best_ask: Option<Decimal>,
}

impl GammaEvent {
    /// Stable per-event key. Gamma does not always populate `id` on this endpoint, so
    /// the slug is used when it does not.
    fn key(&self) -> String {
        if self.slug.is_empty() {
            self.title.clone()
        } else {
            self.slug.clone()
        }
    }
}

impl GammaMarket {
    fn fee_schedule(&self) -> FeeSchedule {
        match (self.fees_enabled, &self.fee_schedule) {
            (true, Some(schedule)) => FeeSchedule::new(
                schedule.rate,
                schedule.exponent,
                schedule.taker_only,
                schedule.rebate_rate,
            ),
            _ => FeeSchedule::ZERO,
        }
    }

    fn daily_reward_rate(&self) -> Decimal {
        self.clob_rewards
            .iter()
            .map(|reward| reward.rewards_daily_rate)
            .sum()
    }

    fn yes_token(&self) -> Option<String> {
        string_array(&self.clob_token_ids).first().cloned()
    }

    fn liquidity_num(&self) -> Decimal {
        self.liquidity_num.unwrap_or_default()
    }

    fn volume_24h(&self) -> Decimal {
        self.volume_24hr.unwrap_or_default()
    }
}

#[derive(Debug, Deserialize)]
struct GammaFeeSchedule {
    #[serde(default = "one_exponent")]
    exponent: u32,
    #[serde(default)]
    rate: Decimal,
    #[serde(default, rename = "takerOnly")]
    taker_only: bool,
    #[serde(default, rename = "rebateRate")]
    rebate_rate: Decimal,
}

fn one_exponent() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
struct GammaReward {
    #[serde(default, rename = "rewardsDailyRate")]
    rewards_daily_rate: Decimal,
}

/// Gamma returns arrays either as real arrays or as JSON-encoded strings.
fn string_array(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(ToOwned::to_owned))
            .collect(),
        Value::String(encoded) => serde_json::from_str(encoded).unwrap_or_default(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// CLOB books
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct Book {
    #[serde(default)]
    pub asset_id: String,
    #[serde(default)]
    pub bids: Vec<Level>,
    #[serde(default)]
    pub asks: Vec<Level>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub tick_size: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub min_order_size: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
pub struct Level {
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
}

impl Book {
    /// The venue returns bids ascending, so the best is last.
    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids
            .iter()
            .map(|level| level.price)
            .max_by(Decimal::cmp)
    }

    /// Asks are returned descending, so the best is last.
    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks
            .iter()
            .map(|level| level.price)
            .min_by(Decimal::cmp)
    }

    pub fn size_at_best_ask(&self) -> Decimal {
        let Some(best) = self.best_ask() else {
            return Decimal::ZERO;
        };
        self.asks
            .iter()
            .filter(|level| level.price == best)
            .map(|level| level.size)
            .sum()
    }

    pub fn size_at_best_bid(&self) -> Decimal {
        let Some(best) = self.best_bid() else {
            return Decimal::ZERO;
        };
        self.bids
            .iter()
            .filter(|level| level.price == best)
            .map(|level| level.size)
            .sum()
    }

    /// Total resting size within `band` of the midpoint, on both sides.
    ///
    /// `band` is a **price** distance, not cents. The cents the venue publishes are
    /// converted in exactly one place, `RewardParams::from_venue`; a second conversion
    /// here would be a factor-of-a-hundred bug waiting for someone to pass the wrong
    /// unit, and every order in the book would look eligible.
    ///
    /// This is the raw competition for the reward pool: no distance weighting, no
    /// minimum-size filter. See [`Self::scored_depth_within`] for what the venue
    /// actually counts, and compare the two.
    pub fn depth_within(&self, mid: Decimal, band: Decimal) -> Decimal {
        if band <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        self.bids
            .iter()
            .chain(self.asks.iter())
            .filter(|level| (level.price - mid).abs() <= band)
            .map(|level| level.size)
            .sum()
    }

    /// The same depth as the venue would score it: distance-weighted, and with levels
    /// below the programme's minimum dropped.
    ///
    /// Differs from [`Self::depth_within`] by *both* effects, which is deliberate --
    /// the useful comparison is against what the venue pays on, not against a weighting
    /// in isolation. Their ratio says how concentrated the competition is near the
    /// midpoint.
    pub fn scored_depth_within(&self, mid: Decimal, params: &RewardParams) -> Decimal {
        pm_rewards::band_depth_weighted(&resting(&self.bids), &resting(&self.asks), mid, params)
    }
}

/// The venue-neutral view of a side of the book, for `pm-rewards`.
fn resting(levels: &[Level]) -> Vec<RestingLevel> {
    levels
        .iter()
        .map(|level| RestingLevel::new(level.price, level.size))
        .collect()
}

async fn fetch_books(
    client: &reqwest::Client,
    tokens: &[String],
) -> Result<BTreeMap<String, Book>, CrawlError> {
    let mut out = BTreeMap::new();

    for chunk in tokens.chunks(BOOK_BATCH) {
        let payload: Vec<_> = chunk
            .iter()
            .map(|token| serde_json::json!({ "token_id": token }))
            .collect();

        let response = client
            .post(format!("{CLOB_URL}/books"))
            .json(&payload)
            .send()
            .await?;

        // One bad batch should degrade the sweep, not end it.
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), "book batch rejected; skipping");
            continue;
        }

        let books: Vec<Book> = match response.json().await {
            Ok(books) => books,
            Err(error) => {
                tracing::warn!(%error, "could not decode a book batch; skipping");
                continue;
            }
        };
        for book in books {
            out.insert(book.asset_id.clone(), book);
        }
    }
    Ok(out)
}

/// Re-exported so `pm_scan::chrono_lite::Date` keeps working for existing callers.
/// The implementation moved to `pm_core::date` when the cross-venue matcher needed
/// the same arithmetic without pulling in an I/O crate.
pub use pm_core::date as chrono_lite;

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn book(bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)]) -> Book {
        Book {
            asset_id: "t".into(),
            bids: bids
                .iter()
                .map(|(price, size)| Level {
                    price: *price,
                    size: *size,
                })
                .collect(),
            asks: asks
                .iter()
                .map(|(price, size)| Level {
                    price: *price,
                    size: *size,
                })
                .collect(),
            tick_size: Some(dec!(0.01)),
            min_order_size: Some(dec!(5)),
        }
    }

    #[test]
    fn the_best_prices_are_found_regardless_of_wire_ordering() {
        // The venue returns bids ascending and asks descending, which is the opposite
        // of what "first" would suggest.
        let book = book(
            &[(dec!(0.78), dec!(100)), (dec!(0.81), dec!(50))],
            &[(dec!(0.90), dec!(100)), (dec!(0.82), dec!(50))],
        );

        assert_eq!(book.best_bid(), Some(dec!(0.81)));
        assert_eq!(book.best_ask(), Some(dec!(0.82)));
        assert_eq!(book.size_at_best_bid(), dec!(50));
    }

    #[test]
    fn band_depth_counts_both_sides_within_the_reward_window() {
        let book = book(
            &[
                (dec!(0.81), dec!(100)), // 0.5c from mid -- inside
                (dec!(0.70), dec!(900)), // 11.5c -- outside
            ],
            &[
                (dec!(0.82), dec!(200)), // inside
                (dec!(0.95), dec!(800)), // outside
            ],
        );

        // Mid 0.815, band 0.065 => [0.75, 0.88]. The band arrives in price units; a
        // caller passing the venue's 6.5 would admit the whole book.
        assert_eq!(book.depth_within(dec!(0.815), dec!(0.065)), dec!(300));
        assert_eq!(
            book.depth_within(dec!(0.815), dec!(6.5)),
            dec!(2000),
            "passing cents where a price belongs admits everything -- the unit matters"
        );
    }

    #[test]
    fn the_scored_depth_discounts_what_the_raw_depth_counts_whole() {
        // Same book, two questions. Raw depth asks how much is resting nearby; scored
        // depth asks how much the venue pays on, which is strictly less.
        let book = book(
            &[(dec!(0.81), dec!(100))],
            &[(dec!(0.82), dec!(200))],
        );
        let params = RewardParams::from_venue(dec!(6.5), Qty::ZERO, dec!(600));
        let mid = dec!(0.815);

        let raw = book.depth_within(mid, params.max_spread);
        let scored = book.scored_depth_within(mid, &params);
        assert_eq!(raw, dec!(300));
        assert!(
            scored < raw && scored > Decimal::ZERO,
            "scored {scored} should sit strictly inside raw {raw}"
        );
    }

    #[test]
    fn a_zero_width_reward_band_counts_nothing() {
        let book = book(&[(dec!(0.81), dec!(100))], &[(dec!(0.82), dec!(100))]);
        assert_eq!(book.depth_within(dec!(0.815), Decimal::ZERO), Decimal::ZERO);
    }

    #[test]
    fn an_empty_book_yields_no_prices_rather_than_a_default() {
        let book = book(&[], &[]);
        assert_eq!(book.best_bid(), None);
        assert_eq!(book.best_ask(), None);
        assert_eq!(book.size_at_best_bid(), Decimal::ZERO);
    }

    #[test]
    fn dates_parse_from_both_plain_and_timestamped_forms() {
        use chrono_lite::Date;

        assert_eq!(
            Date::parse_prefix("2026-11-04"),
            Some(Date {
                year: 2026,
                month: 11,
                day: 4
            })
        );
        assert_eq!(
            Date::parse_prefix("2026-11-04T04:59:00Z"),
            Some(Date {
                year: 2026,
                month: 11,
                day: 4
            })
        );
        assert_eq!(Date::parse_prefix("nonsense"), None);
    }

    #[test]
    fn day_arithmetic_handles_month_and_year_boundaries() {
        use chrono_lite::Date;

        let today = Date::parse_prefix("2026-11-01").unwrap();
        assert_eq!(Date::parse_prefix("2026-11-04").unwrap().days_since(today), 3);
        assert_eq!(Date::parse_prefix("2026-12-01").unwrap().days_since(today), 30);
        assert_eq!(Date::parse_prefix("2027-11-01").unwrap().days_since(today), 365);
        // A past date floors at zero rather than wrapping.
        assert_eq!(Date::parse_prefix("2026-10-01").unwrap().days_since(today), 0);
    }

    #[test]
    fn an_event_with_no_end_date_is_treated_as_distant() {
        // The safe direction: this number gates how long capital would be locked up.
        use chrono_lite::Date;
        let today = Date::parse_prefix("2026-11-01").unwrap();
        assert_eq!(days_until(&None, &None, today), Decimal::from(9999));
    }

    fn book_with(bid: Option<Decimal>, ask: Option<Decimal>) -> Book {
        Book {
            asset_id: String::new(),
            bids: bid
                .map(|price| {
                    vec![Level {
                        price,
                        size: dec!(100),
                    }]
                })
                .unwrap_or_default(),
            asks: ask
                .map(|price| {
                    vec![Level {
                        price,
                        size: dec!(100),
                    }]
                })
                .unwrap_or_default(),
            tick_size: Some(dec!(0.01)),
            min_order_size: Some(dec!(5)),
        }
    }

    fn books_from(quotes: &[(Decimal, Decimal)]) -> (Vec<String>, BTreeMap<String, Book>) {
        let mut legs = Vec::new();
        let mut books = BTreeMap::new();
        for (index, (bid, ask)) in quotes.iter().enumerate() {
            let token = format!("t{index}");
            books.insert(token.clone(), book_with(Some(*bid), Some(*ask)));
            legs.push(token);
        }
        (legs, books)
    }

    fn sized_book(bid: Decimal, ask: Decimal, bid_size: Decimal, ask_size: Decimal) -> Book {
        Book {
            asset_id: String::new(),
            bids: vec![Level {
                price: bid,
                size: bid_size,
            }],
            asks: vec![Level {
                price: ask,
                size: ask_size,
            }],
            tick_size: Some(dec!(0.01)),
            min_order_size: Some(dec!(5)),
        }
    }

    /// The live taker-only politics schedule.
    fn live_fees() -> FeeSchedule {
        FeeSchedule::new(dec!(0.04), 1, true, dec!(0.25))
    }

    #[test]
    fn a_basket_is_priced_from_offers_not_from_midpoints() {
        // The live "#2 Spotify song in the US this week" book, captured 2026-11-01.
        // Its midpoints sum to 0.829 -- a 17-cent discount, if midpoints were prices.
        // Buying the set actually costs 1.331.
        let (legs, books) = books_from(&[
            (dec!(0.07), dec!(0.33)),
            (dec!(0.023), dec!(0.705)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.001), dec!(0.029)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.001), dec!(0.009)),
            (dec!(0.23), dec!(0.24)),
        ]);

        let basket = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();

        assert_eq!(basket.legs, 7);
        assert_eq!(basket.mid_sum, Some(dec!(0.829)));
        assert_eq!(basket.ask_sum, Some(dec!(1.331)));
        assert_eq!(basket.bid_sum, dec!(0.327));

        // The executable verdict is a 33-cent loss, not a 17-cent gain.
        assert_eq!(basket.buy_edge(), Some(dec!(-0.331)));
        assert!(basket.sell_edge() < Decimal::ZERO);
        assert!(!basket.has_edge());

        // And the gap between the two is exactly the summed half-spreads.
        assert_eq!(basket.midpoint_illusion(), Some(dec!(0.502)));
        assert_eq!(basket.uncertainty, dec!(0.502));
    }

    #[test]
    fn a_genuinely_cheap_basket_is_still_recognised() {
        // The fix must not simply reject everything: a set whose offers really do sum
        // below par is a real arbitrage.
        let (legs, books) = books_from(&[(dec!(0.60), dec!(0.61)), (dec!(0.34), dec!(0.35))]);
        let basket = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();

        assert_eq!(basket.ask_sum, Some(dec!(0.96)));
        assert_eq!(basket.buy_edge(), Some(dec!(0.04)));
        assert!(basket.has_edge());
        // Tight books, so the midpoint barely misleads at all.
        assert_eq!(basket.midpoint_illusion(), Some(dec!(0.01)));
    }

    #[test]
    fn a_leg_with_no_offer_makes_the_set_unbuyable_at_any_price() {
        let mut books = BTreeMap::new();
        books.insert("a".to_owned(), book_with(Some(dec!(0.40)), Some(dec!(0.45))));
        books.insert("b".to_owned(), book_with(Some(dec!(0.50)), None));
        let legs = vec!["a".to_owned(), "b".to_owned()];

        let basket = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();

        assert_eq!(basket.ask_sum, None, "one leg cannot be bought");
        assert_eq!(basket.buy_edge(), None);
        assert_eq!(basket.bid_sum, dec!(0.90), "but it can still be sold");
    }

    #[test]
    fn a_leg_we_could_not_fetch_makes_the_whole_basket_unpriceable() {
        // Silently dropping it would make the set look one outcome cheaper than it is.
        let (mut legs, books) = books_from(&[(dec!(0.60), dec!(0.61))]);
        legs.push("missing".to_owned());

        assert!(price_basket(&legs, &books, FeeSchedule::ZERO).is_none());
    }

    #[test]
    fn a_basket_is_only_as_deep_as_its_thinnest_leg() {
        // An edge with no size behind it is a rounding error wearing a percentage
        // sign. One five-share leg caps the entire opportunity.
        let mut books = BTreeMap::new();
        books.insert("a".to_owned(), sized_book(dec!(0.60), dec!(0.61), dec!(900), dec!(900)));
        books.insert("b".to_owned(), sized_book(dec!(0.34), dec!(0.35), dec!(800), dec!(5)));
        let legs = vec!["a".to_owned(), "b".to_owned()];

        let basket = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();

        assert_eq!(basket.buy_edge(), Some(dec!(0.04)), "4 cents a set...");
        assert_eq!(basket.buyable_sets, dec!(5), "...but only five sets of it");
        assert_eq!(basket.net_profit(), dec!(0.20), "twenty cents in total");
    }

    #[test]
    fn fees_on_every_leg_can_exceed_the_gross_edge() {
        // Lifting a basket crosses the spread once per leg, so a many-legged group
        // pays the taker rate many times. A 4-cent gross edge does not survive it.
        let (legs, books) = books_from(&[
            (dec!(0.30), dec!(0.31)),
            (dec!(0.30), dec!(0.31)),
            (dec!(0.33), dec!(0.34)),
        ]);

        let gross = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();
        assert_eq!(gross.buy_edge(), Some(dec!(0.04)));
        assert!(gross.has_edge());

        let net = price_basket(&legs, &books, live_fees()).unwrap();

        // Three legs at ~0.31 each cost 0.04 * 0.31 per leg to cross: 0.0384 against
        // a 0.04 gross edge, so fees eat 96% of it and 0.16 cents a set survives.
        assert_eq!(net.fee_per_set, dec!(0.0384));
        assert_eq!(net.net_buy_edge(), Some(dec!(0.0016)));

        // Which at 100 sets of depth is sixteen cents of total profit -- technically
        // positive, and not worth executing.
        assert_eq!(net.net_profit(), dec!(0.16));
    }

    #[test]
    fn a_many_legged_basket_is_destroyed_by_its_own_fee_count() {
        // The same 4-cent gross edge spread across more legs: each one pays the taker
        // rate, so adding outcomes adds cost without adding edge.
        let quotes: Vec<(Decimal, Decimal)> =
            std::iter::repeat_n((dec!(0.09), dec!(0.10)), 10).collect();
        let (legs, books) = books_from(&quotes);

        let basket = price_basket(&legs, &books, live_fees()).unwrap();

        assert_eq!(basket.ask_sum, Some(dec!(1.00)), "at par before fees");
        assert!(
            !basket.has_edge(),
            "ten legs of fees against no gross edge at all"
        );
    }

    #[test]
    fn a_leg_with_no_offer_leaves_no_buyable_size() {
        let mut books = BTreeMap::new();
        books.insert("a".to_owned(), book_with(Some(dec!(0.40)), Some(dec!(0.45))));
        books.insert("b".to_owned(), book_with(Some(dec!(0.50)), None));
        let legs = vec!["a".to_owned(), "b".to_owned()];

        let basket = price_basket(&legs, &books, FeeSchedule::ZERO).unwrap();
        assert_eq!(basket.buyable_sets, Decimal::ZERO);
        assert!(!basket.has_edge());
    }

    #[test]
    fn an_empty_group_has_no_basket() {
        assert!(price_basket(&[], &BTreeMap::new(), FeeSchedule::ZERO).is_none());
    }

    #[test]
    fn gamma_array_fields_decode_from_either_encoding() {
        let as_array = serde_json::json!(["a", "b"]);
        let as_string = serde_json::json!("[\"a\", \"b\"]");

        assert_eq!(string_array(&as_array), vec!["a", "b"]);
        assert_eq!(string_array(&as_string), vec!["a", "b"]);
        assert!(string_array(&Value::Null).is_empty());
    }
}
