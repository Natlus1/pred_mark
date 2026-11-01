use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

const GAMMA_API_URL: &str = "https://gamma-api.polymarket.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    ClobToken,
    Position,
}

impl std::fmt::Display for AssetKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClobToken => formatter.write_str("CLOB token"),
            Self::Position => formatter.write_str("position"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAsset {
    pub event: String,
    pub market: String,
    pub condition_id: String,
    pub outcome: String,
    pub id: String,
    pub kind: AssetKind,
}

/// Discovery metadata indexed both by market condition and by outcome asset.
#[derive(Debug, Clone, Default)]
pub struct MarketRegistry {
    pub by_condition: HashMap<String, Vec<ResolvedAsset>>,
    by_asset: HashMap<String, ResolvedAsset>,
}

impl MarketRegistry {
    pub fn from_assets(assets: Vec<ResolvedAsset>) -> Self {
        let mut registry = Self::default();
        for asset in assets {
            registry
                .by_condition
                .entry(asset.condition_id.clone())
                .or_default()
                .push(asset.clone());
            registry.by_asset.insert(asset.id.clone(), asset);
        }
        registry
    }

    pub fn asset(&self, asset_id: &str) -> Option<&ResolvedAsset> {
        self.by_asset.get(asset_id)
    }

    pub fn asset_ids(&self) -> impl Iterator<Item = &String> {
        self.by_asset.keys()
    }
}

#[derive(Debug, Deserialize)]
struct GammaEvent {
    #[serde(default)]
    title: String,
    #[serde(default)]
    markets: Vec<GammaMarket>,
}

#[derive(Debug, Deserialize)]
struct GammaMarket {
    #[serde(default)]
    question: String,
    #[serde(default, rename = "conditionId")]
    condition_id: String,
    #[serde(default)]
    outcomes: Value,
    #[serde(default, rename = "clobTokenIds")]
    clob_token_ids: Value,
    #[serde(default, rename = "positionIds")]
    position_ids: Value,
}

/// Resolves every outcome asset contained in a public Polymarket event URL.
pub async fn resolve_event_assets(event_url: &str) -> Result<Vec<ResolvedAsset>> {
    let slug = event_slug(event_url)?;
    let endpoint = format!("{GAMMA_API_URL}/events/slug/{slug}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("building Gamma API client")?;
    let event: GammaEvent = client
        .get(&endpoint)
        .send()
        .await
        .context("requesting event metadata from Gamma API")?
        .error_for_status()
        .context("Gamma API rejected the event lookup")?
        .json()
        .await
        .context("decoding Gamma event metadata")?;

    resolve_event(event)
}

fn event_slug(event_url: &str) -> Result<String> {
    let url = reqwest::Url::parse(event_url)
        .context("POLYMARKET_EVENT_URL must be a complete https:// URL")?;
    if url.scheme() != "https" || url.host_str() != Some("polymarket.com") {
        bail!("POLYMARKET_EVENT_URL must point to https://polymarket.com/event/...");
    }

    let segments: Vec<_> = url
        .path_segments()
        .context("event URL has no path")?
        .filter(|segment| !segment.is_empty())
        .collect();
    let event_index = segments
        .iter()
        .position(|segment| *segment == "event")
        .context("URL must contain /event/<slug>")?;
    let slug = segments
        .get(event_index + 1)
        .filter(|slug| !slug.is_empty())
        .context("event URL is missing its slug")?;
    Ok((*slug).to_owned())
}

fn resolve_event(event: GammaEvent) -> Result<Vec<ResolvedAsset>> {
    let mut assets = Vec::new();
    let event_title = event.title;

    for market in event.markets {
        let outcomes = string_array(&market.outcomes).context("decoding market outcomes")?;
        let clob_tokens =
            string_array(&market.clob_token_ids).context("decoding market CLOB token IDs")?;
        let positions =
            string_array(&market.position_ids).context("decoding market position IDs")?;
        let (ids, kind) = if !clob_tokens.is_empty() {
            (clob_tokens, AssetKind::ClobToken)
        } else {
            (positions, AssetKind::Position)
        };

        for (index, id) in ids.into_iter().enumerate() {
            assets.push(ResolvedAsset {
                event: event_title.clone(),
                market: market.question.clone(),
                condition_id: market.condition_id.clone(),
                outcome: outcomes
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| format!("outcome {}", index + 1)),
                id,
                kind,
            });
        }
    }

    if assets.is_empty() {
        bail!("the event contains no CLOB token IDs or position IDs");
    }
    Ok(assets)
}

fn string_array(value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(encoded) if encoded.is_empty() => Ok(Vec::new()),
        Value::String(encoded) => {
            serde_json::from_str(encoded).context("invalid JSON array string")
        }
        Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(ToOwned::to_owned)
                    .context("array contains a non-string value")
            })
            .collect(),
        _ => bail!("expected an array or JSON-encoded array"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_event_slug_and_ignores_query_string() {
        assert_eq!(
            event_slug("https://polymarket.com/event/will-it-rain?source=test").unwrap(),
            "will-it-rain"
        );
        assert!(event_slug("https://example.com/event/will-it-rain").is_err());
        assert!(event_slug("not-a-url").is_err());
    }

    #[test]
    fn resolves_legacy_token_ids() {
        let event: GammaEvent = serde_json::from_str(
            r#"{
                "markets": [{
                    "question": "Will it rain?",
                    "conditionId": "condition-1",
                    "outcomes": "[\"Yes\",\"No\"]",
                    "clobTokenIds": "[\"token-yes\",\"token-no\"]",
                    "positionIds": null
                }]
            }"#,
        )
        .unwrap();

        let assets = resolve_event(event).unwrap();
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].outcome, "Yes");
        assert_eq!(assets[0].id, "token-yes");
        assert_eq!(assets[0].condition_id, "condition-1");
        assert_eq!(assets[0].kind, AssetKind::ClobToken);
    }

    #[test]
    fn resolves_v2_position_ids() {
        let event: GammaEvent = serde_json::from_str(
            r#"{
                "markets": [{
                    "question": "Will it rain?",
                    "conditionId": "condition-2",
                    "outcomes": ["Yes", "No"],
                    "clobTokenIds": null,
                    "positionIds": ["position-yes", "position-no"]
                }]
            }"#,
        )
        .unwrap();

        let assets = resolve_event(event).unwrap();
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[1].outcome, "No");
        assert_eq!(assets[1].id, "position-no");
        assert_eq!(assets[1].kind, AssetKind::Position);
    }

    #[test]
    fn registry_groups_assets_by_condition_and_indexes_assets() {
        let event: GammaEvent = serde_json::from_str(
            r#"{
                "title": "Weather",
                "markets": [{
                    "question": "Will it rain?",
                    "conditionId": "condition-1",
                    "outcomes": ["Yes", "No"],
                    "clobTokenIds": ["token-yes", "token-no"]
                }]
            }"#,
        )
        .unwrap();

        let registry = MarketRegistry::from_assets(resolve_event(event).unwrap());
        assert_eq!(registry.by_condition["condition-1"].len(), 2);
        assert_eq!(registry.asset("token-no").unwrap().outcome, "No");
        assert_eq!(registry.asset("token-no").unwrap().event, "Weather");
    }
}
