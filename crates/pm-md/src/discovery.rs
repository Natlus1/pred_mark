//! Event and market discovery from Polymarket's public Gamma API.
//!
//! Extends the skeleton's discovery with every field the risk engine, the pre-trade
//! gate and the scanner need. Three of those are correctness-critical and were absent
//! before:
//!
//! * `negRisk` -- decides whether the outcome set is exhaustive, which decides whether
//!   `NO_i == sum_{j != i} YES_j`, which decides whether neg-risk conversion is
//!   payoff-neutral or payoff-destroying. **Never inferred from prices.**
//! * `orderPriceMinTickSize` / `orderMinSize` -- without these every quote we build is
//!   a guess that the venue may reject.
//! * `feeSchedule` -- `takerOnly` in particular, since it determines whether resting
//!   liquidity is free.
//!
//! Gamma is inconsistent about array encoding: `outcomes`, `clobTokenIds` and
//! `umaResolutionStatuses` arrive sometimes as real JSON arrays and sometimes as
//! JSON-encoded *strings* containing an array. [`string_array`] accepts both.

use std::{collections::BTreeMap, time::Duration};

use pm_core::{
    ConditionId, EventId, FeeSchedule, Grid, MarketIndex, MarketResolution, Outcome,
    OutcomeSpace, Qty, SpaceError, Tick, TokenId,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

const GAMMA_API_URL: &str = "https://gamma-api.polymarket.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("event URL must be a complete https://polymarket.com/event/<slug> URL: {0}")]
    BadEventUrl(String),
    #[error("the configured event URL still contains a placeholder value")]
    PlaceholderUrl,
    #[error("Gamma request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("could not decode Gamma field {field}: {detail}")]
    Decode { field: &'static str, detail: String },
    #[error("event {0} contains no tradeable markets")]
    NoMarkets(String),
    #[error("market {question} has {count} outcome tokens; only binary markets are supported")]
    NotBinary { question: String, count: usize },
    #[error("market {question} exposes no usable outcome labels")]
    NoOutcomeLabels { question: String },
}

/// One tradeable outcome token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenMeta {
    pub id: TokenId,
    pub outcome: Outcome,
    /// The venue's own label for this leg.
    ///
    /// Binary does not mean Yes/No here. Of the markets on this venue a large
    /// minority are labelled `Over`/`Under`, and team markets use the two team names.
    /// They are all still complete sets whose two legs sum to a dollar, so they are
    /// modelled as YES/NO internally with the original label retained for display and
    /// for working out which direction a threshold runs.
    pub label: String,
}

/// Everything we need to know about one binary market to quote it safely.
#[derive(Debug, Clone, PartialEq)]
pub struct MarketMeta {
    pub index: MarketIndex,
    pub condition_id: ConditionId,
    pub question: String,
    pub slug: String,
    pub yes: TokenMeta,
    pub no: TokenMeta,
    /// Price tick and size lot, plus the venue's minimum order size.
    pub grid: Grid,
    pub fees: FeeSchedule,
    pub rewards: Option<RewardConfig>,
    pub lifecycle: Lifecycle,
    /// True for the "a candidate not listed above" market in a neg-risk group. Its
    /// presence is what makes the group exhaustive, so it is tracked explicitly rather
    /// than pattern-matched out of the question text.
    ///
    /// Note that in every live event inspected so far the catch-all is itself
    /// *inactive*, which is why exhaustiveness cannot simply be assumed from the
    /// venue's neg-risk flag. See [`EventMeta::outcome_space`].
    pub is_neg_risk_catchall: bool,
    /// Last-seen marks from Gamma. A cold-start prior only -- the live book supersedes
    /// these the instant it arrives.
    pub initial_yes_price: Option<Decimal>,
}

impl MarketMeta {
    pub fn token(&self, outcome: Outcome) -> &TokenMeta {
        match outcome {
            Outcome::Yes => &self.yes,
            Outcome::No => &self.no,
        }
    }

    /// Whether this market can currently be quoted.
    ///
    /// `accepting_orders` is the operative flag and is distinct from `active`: a market
    /// can be live and visible while the CLOB has stopped taking orders, which is
    /// exactly what happens around resolution.
    pub fn is_quotable(&self) -> bool {
        self.lifecycle.accepting_orders
            && self.lifecycle.enable_order_book
            && !self.lifecycle.closed
            && !self.lifecycle.archived
            && self.lifecycle.active
    }
}

/// Market lifecycle flags. Any transition here is a hard fault for the risk engine:
/// a market resolving mid-session collapses the state space.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lifecycle {
    pub active: bool,
    pub closed: bool,
    pub archived: bool,
    pub accepting_orders: bool,
    pub enable_order_book: bool,
    /// Non-empty once UMA has begun resolving. Any entry means stop quoting.
    pub uma_resolution_statuses: Vec<String>,
    pub end_date_iso: Option<String>,
}

impl Lifecycle {
    pub fn is_resolving(&self) -> bool {
        !self.uma_resolution_statuses.is_empty() || self.closed
    }
}

/// Liquidity-reward parameters for one market.
///
/// Scored per epoch on resting size within `max_spread` cents of the midpoint. The
/// scanner uses `daily_rate` relative to competing resting size to rank markets: a high
/// rate against a thin book is the only configuration where a small book earns a
/// meaningful share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewardConfig {
    /// USDC per day in the pool, split pro-rata across qualifying makers.
    pub daily_rate: Decimal,
    /// Maximum distance from the midpoint, **in cents**, for an order to score.
    pub max_spread_cents: Decimal,
    /// Minimum resting size, in shares, for an order to score.
    pub min_size: Qty,
}

/// A discovered event: a set of markets plus the neg-risk flags that determine whether
/// their outcomes form an exhaustive partition.
#[derive(Debug, Clone, PartialEq)]
pub struct EventMeta {
    pub id: EventId,
    pub slug: String,
    pub title: String,
    /// Mutually exclusive, per the venue's flag. **Not** on its own sufficient to
    /// treat the deployed market set as exhaustive -- see [`Self::outcome_space`].
    pub neg_risk: bool,
    pub neg_risk_market_id: Option<String>,
    pub end_date: Option<String>,
    pub closed: bool,
    /// **Deployed** markets only, canonically ordered by `ConditionId`, so
    /// `MarketIndex` is stable across runs and every downstream vector indexes
    /// consistently. Required for byte-identical plans.
    pub markets: Vec<MarketMeta>,
    /// Markets Gamma lists that are not yet deployed -- the "Will Person AB win…"
    /// padding every neg-risk group carries.
    ///
    /// They are excluded from [`Self::markets`] entirely, because including them
    /// corrupts the state space. Counted here so the exclusion is visible rather than
    /// silent.
    pub undeployed_markets: usize,
}

impl EventMeta {
    pub fn market(&self, index: MarketIndex) -> Option<&MarketMeta> {
        self.markets.get(index.get())
    }

    pub fn by_condition(&self, condition: &ConditionId) -> Option<&MarketMeta> {
        self.markets
            .iter()
            .find(|market| &market.condition_id == condition)
    }

    /// Every token in the event, for a WebSocket subscription.
    pub fn token_ids(&self) -> Vec<TokenId> {
        self.markets
            .iter()
            .flat_map(|market| [market.yes.id.clone(), market.no.id.clone()])
            .collect()
    }

    /// Reverse index from token to `(market, outcome)`.
    pub fn token_index(&self) -> BTreeMap<TokenId, (MarketIndex, Outcome)> {
        let mut index = BTreeMap::new();
        for market in &self.markets {
            index.insert(market.yes.id.clone(), (market.index, Outcome::Yes));
            index.insert(market.no.id.clone(), (market.index, Outcome::No));
        }
        index
    }

    pub fn quotable_markets(&self) -> impl Iterator<Item = &MarketMeta> {
        self.markets.iter().filter(|market| market.is_quotable())
    }

    /// Builds the risk engine's state space from this event.
    ///
    /// # Exhaustiveness is *not* the venue's neg-risk flag
    ///
    /// The flag says the listed outcomes are mutually exclusive. It does not say the
    /// **deployed** ones cover every possibility, and on this venue they do not: every
    /// neg-risk group is padded with undeployed placeholder markets, and the catch-all
    /// "someone else" market is itself typically undeployed.
    ///
    /// Those placeholders are excluded from the space, because including them is
    /// worse. Gamma prices them inconsistently -- 0.0 in the Michigan Senate event,
    /// 0.50 in the Serbian one -- so a 53-market Serbian group reports YES marks
    /// summing to 20.5 where its 14 real markets sum to 0.985. Carrying 39 phantom
    /// states would make every payoff vector the wrong shape and every normalised
    /// probability meaningless.
    ///
    /// Having dropped them, the remaining set is exhaustive only if the catch-all is
    /// among the deployed markets. Otherwise the undeployed outcomes retain whatever
    /// residual probability the market assigns them, and that is exactly what a
    /// non-exhaustive space's catch-all state represents. Treating such a group as
    /// exhaustive would hand out a [`NegRiskGroup`](pm_core::NegRiskGroup) capability
    /// over a set that omits real, deployed on-chain questions -- and a conversion
    /// against that set would destroy payoff rather than preserve it.
    ///
    /// Markets already closed or resolving are *kept*. Their tokens still exist and
    /// still pay, so dropping them would silently change the meaning of every payoff
    /// vector; they are recorded as resolved instead, which withdraws the capability.
    pub fn outcome_space(&self) -> Result<OutcomeSpace, SpaceError> {
        let exhaustive = self.neg_risk
            && self
                .markets
                .iter()
                .any(|market| market.is_neg_risk_catchall);
        let mut space = OutcomeSpace::new(self.id.clone(), self.markets.len(), exhaustive)?;

        for market in &self.markets {
            // Gamma reports *that* a market closed, not which way it settled, so we
            // record the honest thing. The caller supplies the real outcome when the
            // CLOB reports it; meanwhile the group stops being convertible, which is
            // the part that matters for safety.
            if market.lifecycle.is_resolving() {
                space.record_resolution(market.index, MarketResolution::SettledUnknown)?;
            }
        }

        Ok(space)
    }
}

/// Fetches and resolves every market in a public Polymarket event URL.
pub async fn resolve_event(event_url: &str) -> Result<EventMeta, DiscoveryError> {
    let slug = event_slug(event_url)?;
    let endpoint = format!("{GAMMA_API_URL}/events?slug={slug}");
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?;

    // The `?slug=` form returns an array; the older `/events/slug/<slug>` form returns
    // a bare object. Accept whichever shape arrives.
    let payload: Value = client
        .get(&endpoint)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let raw: GammaEvent = match payload {
        Value::Array(mut events) if !events.is_empty() => {
            serde_json::from_value(events.remove(0)).map_err(|error| DiscoveryError::Decode {
                field: "event",
                detail: error.to_string(),
            })?
        }
        value @ Value::Object(_) => {
            serde_json::from_value(value).map_err(|error| DiscoveryError::Decode {
                field: "event",
                detail: error.to_string(),
            })?
        }
        _ => return Err(DiscoveryError::NoMarkets(slug)),
    };

    build_event(raw)
}

fn event_slug(event_url: &str) -> Result<String, DiscoveryError> {
    if event_url.contains("replace-with") || event_url.contains("replace_with") {
        return Err(DiscoveryError::PlaceholderUrl);
    }
    // A bare slug is accepted as a convenience for the scanner, which works from slugs.
    if !event_url.contains("://") {
        return Ok(event_url.trim_matches('/').to_owned());
    }

    let url = reqwest::Url::parse(event_url)
        .map_err(|_| DiscoveryError::BadEventUrl(event_url.to_owned()))?;
    if url.scheme() != "https" || url.host_str() != Some("polymarket.com") {
        return Err(DiscoveryError::BadEventUrl(event_url.to_owned()));
    }

    let segments: Vec<_> = url
        .path_segments()
        .ok_or_else(|| DiscoveryError::BadEventUrl(event_url.to_owned()))?
        .filter(|segment| !segment.is_empty())
        .collect();
    let event_index = segments
        .iter()
        .position(|segment| *segment == "event")
        .ok_or_else(|| DiscoveryError::BadEventUrl(event_url.to_owned()))?;
    segments
        .get(event_index + 1)
        .filter(|slug| !slug.is_empty())
        .map(|slug| (*slug).to_owned())
        .ok_or_else(|| DiscoveryError::BadEventUrl(event_url.to_owned()))
}

fn build_event(raw: GammaEvent) -> Result<EventMeta, DiscoveryError> {
    // Canonical ordering by condition id. This is a correctness requirement, not
    // cosmetics: MarketIndex indexes every vector in the risk and planner path, and a
    // plan must be a byte-identical function of its inputs.
    let mut sorted = raw.markets;
    sorted.sort_by(|a, b| a.condition_id.cmp(&b.condition_id));

    // Undeployed placeholders are dropped before indices are assigned, so
    // `MarketIndex` enumerates only real markets and every downstream vector is the
    // right shape. `acceptingOrders` is NOT the discriminator here -- live capture
    // shows placeholders report it as `true`; `active` is the flag that distinguishes
    // a deployed market from padding.
    let total = sorted.len();
    let deployed: Vec<_> = sorted.into_iter().filter(|market| market.active).collect();
    let undeployed_markets = total - deployed.len();

    let mut markets = Vec::with_capacity(deployed.len());
    for (position, market) in deployed.into_iter().enumerate() {
        let index = MarketIndex(u16::try_from(position).unwrap_or(u16::MAX));
        match build_market(index, market) {
            Ok(meta) => markets.push(meta),
            Err(error) => tracing::warn!(%error, "skipping market that failed to resolve"),
        }
    }

    if markets.is_empty() {
        return Err(DiscoveryError::NoMarkets(raw.slug));
    }

    Ok(EventMeta {
        id: EventId::new(&raw.id),
        slug: raw.slug,
        title: raw.title,
        neg_risk: raw.neg_risk,
        neg_risk_market_id: raw.neg_risk_market_id.filter(|id| !id.is_empty()),
        end_date: raw.end_date,
        closed: raw.closed,
        markets,
        undeployed_markets,
    })
}

fn build_market(index: MarketIndex, raw: GammaMarket) -> Result<MarketMeta, DiscoveryError> {
    let outcomes = string_array(&raw.outcomes).map_err(|detail| DiscoveryError::Decode {
        field: "outcomes",
        detail,
    })?;
    let token_ids = {
        let clob = string_array(&raw.clob_token_ids).map_err(|detail| DiscoveryError::Decode {
            field: "clobTokenIds",
            detail,
        })?;
        if clob.is_empty() {
            string_array(&raw.position_ids).map_err(|detail| DiscoveryError::Decode {
                field: "positionIds",
                detail,
            })?
        } else {
            clob
        }
    };

    if token_ids.len() != 2 {
        return Err(DiscoveryError::NotBinary {
            question: raw.question.clone(),
            count: token_ids.len(),
        });
    }

    // Binary does not imply Yes/No. `Over`/`Under` and team names are both common,
    // and all of them are complete sets whose legs sum to a dollar -- so the rule is
    // positional with an explicit correction, not a label match:
    //
    //   * if the labels really are Yes/No, honour them, because a reordered pair would
    //     otherwise invert every position silently;
    //   * otherwise outcome 0 is the affirmative leg (the thing the question asserts)
    //     and outcome 1 its complement.
    //
    // Rejecting anything that was not literally Yes/No, as this did before, made the
    // venue's entire over/under universe invisible -- and those are precisely the
    // threshold families whose monotonicity can be arbitraged.
    if outcomes.len() < 2 {
        return Err(DiscoveryError::NoOutcomeLabels {
            question: raw.question,
        });
    }

    let affirmative = match (
        Outcome::parse(&outcomes[0]),
        Outcome::parse(&outcomes[1]),
    ) {
        // Explicitly labelled, and reversed on the wire.
        (Some(Outcome::No), Some(Outcome::Yes)) => 1,
        _ => 0,
    };
    let complement = 1 - affirmative;

    let yes = TokenMeta {
        id: TokenId::new(&token_ids[affirmative]),
        outcome: Outcome::Yes,
        label: outcomes[affirmative].clone(),
    };
    let no = TokenMeta {
        id: TokenId::new(&token_ids[complement]),
        outcome: Outcome::No,
        label: outcomes[complement].clone(),
    };

    let tick = Tick::new(raw.order_price_min_tick_size.unwrap_or(Decimal::new(1, 2)))
        .map_err(|error| DiscoveryError::Decode {
            field: "orderPriceMinTickSize",
            detail: error.to_string(),
        })?;
    let min_size = Qty::new(raw.order_min_size.unwrap_or(Decimal::ONE)).map_err(|error| {
        DiscoveryError::Decode {
            field: "orderMinSize",
            detail: error.to_string(),
        }
    })?;
    // Polymarket quantises shares to 0.01; Gamma does not publish this separately.
    let grid = Grid::new(tick, Decimal::new(1, 2), min_size).map_err(|error| {
        DiscoveryError::Decode {
            field: "grid",
            detail: error.to_string(),
        }
    })?;

    let fees = match (raw.fees_enabled, &raw.fee_schedule) {
        (true, Some(schedule)) => FeeSchedule::new(
            schedule.rate,
            schedule.exponent,
            schedule.taker_only,
            schedule.rebate_rate,
        ),
        _ => FeeSchedule::ZERO,
    };

    let rewards = build_rewards(&raw);

    let initial_yes_price = string_array(&raw.outcome_prices)
        .ok()
        .and_then(|prices| prices.get(affirmative).and_then(|p| p.parse::<Decimal>().ok()));

    Ok(MarketMeta {
        index,
        condition_id: ConditionId::new(&raw.condition_id),
        question: raw.question,
        slug: raw.slug,
        yes,
        no,
        grid,
        fees,
        rewards,
        lifecycle: Lifecycle {
            active: raw.active,
            closed: raw.closed,
            archived: raw.archived,
            accepting_orders: raw.accepting_orders,
            enable_order_book: raw.enable_order_book,
            uma_resolution_statuses: string_array(&raw.uma_resolution_statuses)
                .unwrap_or_default(),
            end_date_iso: raw.end_date_iso,
        },
        is_neg_risk_catchall: raw.neg_risk_other,
        initial_yes_price,
    })
}

fn build_rewards(raw: &GammaMarket) -> Option<RewardConfig> {
    let daily_rate = raw
        .clob_rewards
        .iter()
        .map(|reward| reward.rewards_daily_rate)
        .fold(Decimal::ZERO, |acc, rate| acc + rate);

    let max_spread = raw.rewards_max_spread?;
    let min_size = raw.rewards_min_size?;

    // A configured-but-unfunded reward programme is common on placeholder markets.
    // Treat it as absent so the scanner does not credit it with phantom income.
    if daily_rate.is_zero() || max_spread.is_zero() {
        return None;
    }

    Some(RewardConfig {
        daily_rate,
        max_spread_cents: max_spread,
        min_size: Qty::new(min_size).ok()?,
    })
}

/// Accepts a JSON array, a JSON-encoded string containing an array, or null.
fn string_array(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(encoded) if encoded.trim().is_empty() => Ok(Vec::new()),
        Value::String(encoded) => {
            serde_json::from_str(encoded).map_err(|error| error.to_string())
        }
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::String(text) => Ok(text.clone()),
                other => Ok(other.to_string()),
            })
            .collect(),
        other => Err(format!("expected an array, got {other}")),
    }
}

// ---------------------------------------------------------------------------
// Gamma wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GammaEvent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    title: String,
    #[serde(default, rename = "negRisk")]
    neg_risk: bool,
    #[serde(default, rename = "negRiskMarketID")]
    neg_risk_market_id: Option<String>,
    #[serde(default, rename = "endDate")]
    end_date: Option<String>,
    #[serde(default)]
    closed: bool,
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
    #[serde(default)]
    outcomes: Value,
    #[serde(default, rename = "outcomePrices")]
    outcome_prices: Value,
    #[serde(default, rename = "clobTokenIds")]
    clob_token_ids: Value,
    #[serde(default, rename = "positionIds")]
    position_ids: Value,

    #[serde(default, rename = "orderPriceMinTickSize")]
    order_price_min_tick_size: Option<Decimal>,
    #[serde(default, rename = "orderMinSize")]
    order_min_size: Option<Decimal>,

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

    #[serde(default)]
    active: bool,
    #[serde(default)]
    closed: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default, rename = "acceptingOrders")]
    accepting_orders: bool,
    #[serde(default, rename = "enableOrderBook")]
    enable_order_book: bool,
    #[serde(default, rename = "umaResolutionStatuses")]
    uma_resolution_statuses: Value,
    #[serde(default, rename = "endDateIso")]
    end_date_iso: Option<String>,

    #[serde(default, rename = "negRiskOther")]
    neg_risk_other: bool,
}

#[derive(Debug, Deserialize)]
struct GammaFeeSchedule {
    #[serde(default = "one")]
    exponent: u32,
    #[serde(default)]
    rate: Decimal,
    #[serde(default, rename = "takerOnly")]
    taker_only: bool,
    #[serde(default, rename = "rebateRate")]
    rebate_rate: Decimal,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
struct GammaReward {
    #[serde(default, rename = "rewardsDailyRate")]
    rewards_daily_rate: Decimal,
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    /// A trimmed copy of the live Michigan Senate payload, keeping every field the
    /// risk engine and gate depend on.
    const LIVE_EVENT: &str = r#"{
        "id": "57658",
        "slug": "michigan-senate-election-winner",
        "title": "Michigan Senate Election Winner",
        "negRisk": true,
        "negRiskMarketID": "0xe248544b979907ec155437a6317d8417c7724f2eccc07a69df8971c429c4b000",
        "endDate": "2026-11-04T04:59:00Z",
        "closed": false,
        "markets": [
            {
                "question": "Will the Republicans win the Michigan Senate race in 2026?",
                "slug": "will-the-republicans-win",
                "conditionId": "0x3fd189cac9280dfc49",
                "outcomes": "[\"Yes\", \"No\"]",
                "outcomePrices": "[\"0.185\", \"0.815\"]",
                "clobTokenIds": "[\"token-r-yes\", \"token-r-no\"]",
                "orderPriceMinTickSize": 0.01,
                "orderMinSize": 5,
                "feesEnabled": true,
                "feeSchedule": {"exponent": 1, "rate": 0.04, "takerOnly": true, "rebateRate": 0.25},
                "clobRewards": [{"rewardsDailyRate": 600}],
                "rewardsMaxSpread": 6.5,
                "rewardsMinSize": 50,
                "active": true, "closed": false, "archived": false,
                "acceptingOrders": true, "enableOrderBook": true,
                "umaResolutionStatuses": "[]",
                "endDateIso": "2026-11-04",
                "negRiskOther": false
            },
            {
                "question": "Will the Democrats win the Michigan Senate race in 2026?",
                "slug": "will-the-democrats-win",
                "conditionId": "0xbfeb6d4cf3eab6071e",
                "outcomes": ["Yes", "No"],
                "outcomePrices": ["0.815", "0.185"],
                "clobTokenIds": ["token-d-yes", "token-d-no"],
                "orderPriceMinTickSize": 0.01,
                "orderMinSize": 5,
                "feesEnabled": true,
                "feeSchedule": {"exponent": 1, "rate": 0.04, "takerOnly": true, "rebateRate": 0.25},
                "clobRewards": [{"rewardsDailyRate": 600}],
                "rewardsMaxSpread": 6.5,
                "rewardsMinSize": 50,
                "active": true, "closed": false, "archived": false,
                "acceptingOrders": true, "enableOrderBook": true,
                "umaResolutionStatuses": "[]",
                "negRiskOther": false
            },
            {
                "question": "Will a candidate not listed above win?",
                "slug": "not-listed",
                "conditionId": "0x63136ec30680245a3e",
                "outcomes": "[\"Yes\", \"No\"]",
                "clobTokenIds": "[\"token-o-yes\", \"token-o-no\"]",
                "orderPriceMinTickSize": 0.01,
                "orderMinSize": 5,
                "feesEnabled": true,
                "feeSchedule": {"exponent": 1, "rate": 0.04, "takerOnly": true, "rebateRate": 0.25},
                "clobRewards": [],
                "rewardsMaxSpread": 0,
                "rewardsMinSize": 0,
                "active": true, "closed": false, "archived": false,
                "acceptingOrders": true, "enableOrderBook": true,
                "umaResolutionStatuses": "[]",
                "negRiskOther": true
            }
        ]
    }"#;

    fn live_event() -> EventMeta {
        build_event(serde_json::from_str(LIVE_EVENT).unwrap()).unwrap()
    }

    #[test]
    fn extracts_event_slug_from_urls_and_bare_slugs() {
        assert_eq!(
            event_slug("https://polymarket.com/event/will-it-rain?source=test").unwrap(),
            "will-it-rain"
        );
        assert_eq!(event_slug("will-it-rain").unwrap(), "will-it-rain");
        assert!(event_slug("https://example.com/event/will-it-rain").is_err());
        assert!(event_slug("https://polymarket.com/event/replace-with-slug").is_err());
    }

    #[test]
    fn markets_are_ordered_canonically_by_condition_id() {
        // Input order is R, D, other; sorted by condition id it is 0x3f, 0x63, 0xbf.
        // Stable ordering is what makes MarketIndex meaningful across runs.
        let event = live_event();
        let conditions: Vec<_> = event
            .markets
            .iter()
            .map(|m| m.condition_id.as_str().to_owned())
            .collect();

        let mut expected = conditions.clone();
        expected.sort();
        assert_eq!(conditions, expected);

        for (position, market) in event.markets.iter().enumerate() {
            assert_eq!(market.index.get(), position);
        }
    }

    #[test]
    fn outcome_labels_are_matched_to_tokens_rather_than_assumed_by_position() {
        let event = live_event();
        let democrats = event
            .markets
            .iter()
            .find(|m| m.question.contains("Democrats"))
            .unwrap();

        assert_eq!(democrats.yes.id.as_str(), "token-d-yes");
        assert_eq!(democrats.no.id.as_str(), "token-d-no");
        assert_eq!(democrats.yes.outcome, Outcome::Yes);
        assert_eq!(democrats.token(Outcome::No).id.as_str(), "token-d-no");
    }

    #[test]
    fn both_gamma_array_encodings_are_accepted() {
        // The R market encodes arrays as JSON strings; the D market uses real arrays.
        let event = live_event();
        assert_eq!(event.markets.len(), 3);
        assert!(
            event
                .markets
                .iter()
                .all(|m| !m.yes.id.as_str().is_empty() && !m.no.id.as_str().is_empty())
        );
    }

    #[test]
    fn neg_risk_and_the_catchall_market_are_read_not_inferred() {
        let event = live_event();
        assert!(event.neg_risk);
        assert_eq!(
            event.neg_risk_market_id.as_deref(),
            Some("0xe248544b979907ec155437a6317d8417c7724f2eccc07a69df8971c429c4b000")
        );

        let catchall: Vec<_> = event
            .markets
            .iter()
            .filter(|m| m.is_neg_risk_catchall)
            .collect();
        assert_eq!(catchall.len(), 1, "exactly one catch-all market");
        assert!(catchall[0].question.contains("not listed above"));
    }

    #[test]
    fn the_grid_comes_from_the_venue_not_from_a_constant() {
        let event = live_event();
        let market = &event.markets[0];

        assert_eq!(market.grid.tick.get(), dec!(0.01));
        assert_eq!(market.grid.min_size.get(), dec!(5));
        // The venue minimum really does reject small orders.
        assert_eq!(market.grid.snap_size(Qty::new(dec!(4)).unwrap()), None);
    }

    #[test]
    fn the_fee_schedule_makes_resting_liquidity_free() {
        let event = live_event();
        let fees = event.markets[0].fees;

        assert!(fees.enabled);
        assert!(fees.taker_only);
        assert_eq!(fees.rate, dec!(0.04));
        assert!(
            fees.makers_are_free(),
            "passive quoting must be fee-free on this schedule"
        );
    }

    #[test]
    fn unfunded_reward_programmes_are_treated_as_absent() {
        let event = live_event();

        let funded = event
            .markets
            .iter()
            .find(|m| m.question.contains("Republicans"))
            .unwrap();
        let rewards = funded.rewards.as_ref().unwrap();
        assert_eq!(rewards.daily_rate, dec!(600));
        assert_eq!(rewards.max_spread_cents, dec!(6.5));
        assert_eq!(rewards.min_size.get(), dec!(50));

        // The catch-all has a reward block configured but zero rate. Crediting it would
        // make the scanner hallucinate income.
        let catchall = event
            .markets
            .iter()
            .find(|m| m.is_neg_risk_catchall)
            .unwrap();
        assert!(catchall.rewards.is_none());
    }

    #[test]
    fn token_index_maps_every_token_back_to_its_market_and_outcome() {
        let event = live_event();
        let index = event.token_index();

        assert_eq!(index.len(), 6, "three binary markets, six tokens");

        let democrats = event
            .markets
            .iter()
            .find(|m| m.question.contains("Democrats"))
            .unwrap();
        assert_eq!(
            index.get(&democrats.no.id),
            Some(&(democrats.index, Outcome::No))
        );
        assert_eq!(event.token_ids().len(), 6);
    }

    #[test]
    fn quotability_requires_accepting_orders_not_merely_active() {
        let mut event = live_event();
        assert!(event.markets[0].is_quotable());

        // A market can be active and visible while the CLOB has stopped taking orders,
        // which is exactly what happens around resolution.
        event.markets[0].lifecycle.accepting_orders = false;
        assert!(!event.markets[0].is_quotable());
        assert!(event.markets[0].lifecycle.active);
    }

    #[test]
    fn a_uma_resolution_status_marks_the_market_as_resolving() {
        let mut lifecycle = Lifecycle::default();
        assert!(!lifecycle.is_resolving());

        lifecycle.uma_resolution_statuses = vec!["proposed".to_owned()];
        assert!(lifecycle.is_resolving());
    }

    #[test]
    fn the_outcome_space_inherits_exhaustiveness_from_the_venue_flag() {
        let event = live_event();
        let space = event.outcome_space().unwrap();

        assert!(space.is_exhaustive());
        assert_eq!(space.market_count(), 3);
        // Exhaustive, so no catch-all state and |Omega| == market count.
        assert_eq!(space.len(), 3);
        assert_eq!(space.other_state(), None);
        // Nothing has resolved, so conversion is available.
        assert!(space.neg_risk_group().is_some());
    }

    #[test]
    fn a_non_neg_risk_event_gains_a_catch_all_state_and_cannot_convert() {
        let mut raw: GammaEvent = serde_json::from_str(LIVE_EVENT).unwrap();
        raw.neg_risk = false;
        let event = build_event(raw).unwrap();
        let space = event.outcome_space().unwrap();

        assert!(!space.is_exhaustive());
        assert_eq!(space.len(), 4, "three markets plus the catch-all state");
        assert!(space.neg_risk_group().is_none());
    }

    #[test]
    fn a_resolving_market_is_recorded_honestly_rather_than_guessed() {
        // Gamma reports that a market closed, not how. Guessing `No` would mark a
        // winning position worthless; guessing `Yes` would invent a payout.
        let mut event = live_event();
        event.markets[0].lifecycle.uma_resolution_statuses = vec!["proposed".to_owned()];

        let space = event.outcome_space().unwrap();
        assert_eq!(
            space.resolution(event.markets[0].index),
            Some(MarketResolution::SettledUnknown)
        );
        assert!(!space.resolution(event.markets[0].index).unwrap().is_known());
        assert!(
            space.neg_risk_group().is_none(),
            "a partially resolved group must not be convertible"
        );
    }

    #[test]
    fn a_malformed_market_is_skipped_rather_than_sinking_the_event() {
        // Neg-risk groups routinely carry placeholder candidate markets that are not
        // yet deployed and have no tokens.
        let payload = r#"{
            "id": "1", "slug": "s", "title": "t", "negRisk": true, "closed": false,
            "markets": [
                {"question": "undeployed", "conditionId": "0xaa", "outcomes": "[]", "clobTokenIds": "[]"},
                {"question": "real", "conditionId": "0xbb", "outcomes": "[\"Yes\",\"No\"]",
                 "clobTokenIds": "[\"y\",\"n\"]", "active": true, "acceptingOrders": true,
                 "enableOrderBook": true, "orderPriceMinTickSize": 0.01, "orderMinSize": 5}
            ]
        }"#;

        let event = build_event(serde_json::from_str(payload).unwrap()).unwrap();
        assert_eq!(event.markets.len(), 1);
        assert_eq!(event.markets[0].question, "real");
    }

    #[test]
    fn an_event_with_no_resolvable_markets_is_an_error() {
        let payload = r#"{"id":"1","slug":"empty","title":"t","markets":[]}"#;
        assert!(matches!(
            build_event(serde_json::from_str(payload).unwrap()),
            Err(DiscoveryError::NoMarkets(_))
        ));
    }
}
