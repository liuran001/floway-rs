//! Port of Floway's `libs/pricing/src/pricing.ts`: billing metrics, pricing
//! selectors and their canonical keys (stored in `usage.pricing_selector`),
//! catalog validation, and request pricing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::PricingError;
use crate::decimal::{DecimalString, divide_decimal_string, parse_non_negative_decimal_value};

/// `billableServiceTier`: OpenAI `default`, Anthropic `standard` and blank tiers
/// denote base service; any other value is kept byte for byte.
/// <https://developers.openai.com/api/docs/guides/priority-processing>
/// <https://docs.claude.com/en/api/service-tiers>
/// <https://docs.claude.com/en/build-with-claude/fast-mode>
pub fn billable_service_tier(tier: Option<&str>) -> Option<&str> {
    let tier = tier?;
    let normalized = js_trim(tier).to_lowercase();
    if normalized.is_empty() || normalized == "default" || normalized == "standard" {
        None
    } else {
        Some(tier)
    }
}

/// `String.prototype.trim`: JS WhiteSpace and LineTerminator code points.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
        )
    })
}

/// Disjoint billing metrics, in catalog order (`BILLING_METRICS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BillingMetric {
    InputTokens,
    InputCacheReadTokens,
    InputCacheWriteTokens,
    InputCacheWrite1hTokens,
    InputImageTokens,
    InputAudioTokens,
    InputAudioSeconds,
    OutputTokens,
    OutputImageTokens,
    RerankSearches,
}

impl BillingMetric {
    pub const ALL: [BillingMetric; 10] = [
        BillingMetric::InputTokens,
        BillingMetric::InputCacheReadTokens,
        BillingMetric::InputCacheWriteTokens,
        BillingMetric::InputCacheWrite1hTokens,
        BillingMetric::InputImageTokens,
        BillingMetric::InputAudioTokens,
        BillingMetric::InputAudioSeconds,
        BillingMetric::OutputTokens,
        BillingMetric::OutputImageTokens,
        BillingMetric::RerankSearches,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            BillingMetric::InputTokens => "input_tokens",
            BillingMetric::InputCacheReadTokens => "input_cache_read_tokens",
            BillingMetric::InputCacheWriteTokens => "input_cache_write_tokens",
            BillingMetric::InputCacheWrite1hTokens => "input_cache_write_1h_tokens",
            BillingMetric::InputImageTokens => "input_image_tokens",
            BillingMetric::InputAudioTokens => "input_audio_tokens",
            BillingMetric::InputAudioSeconds => "input_audio_seconds",
            BillingMetric::OutputTokens => "output_tokens",
            BillingMetric::OutputImageTokens => "output_image_tokens",
            BillingMetric::RerankSearches => "rerank_searches",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == name)
    }

    /// `parseBillingMetric`.
    pub fn parse(value: &Value, label: &str) -> Result<Self, PricingError> {
        value.as_str().and_then(Self::from_name).ok_or_else(|| {
            PricingError::type_error(format!(
                "{label} is invalid: {}",
                serde_json::to_string(value).expect("serializes")
            ))
        })
    }
}

impl Serialize for BillingMetric {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BillingMetric {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&Value::deserialize(deserializer)?, "billing metric").map_err(D::Error::custom)
    }
}

/// USD per base metric unit, as a JSON object keyed by metric name (`PriceVector`).
pub type PriceVector = Map<String, Value>;

/// The metrics a price vector prices, in catalog order (`pricingMetrics`).
fn pricing_metrics(rates: &PriceVector) -> Vec<BillingMetric> {
    BillingMetric::ALL
        .into_iter()
        .filter(|m| rates.get(m.as_str()).is_some())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ThresholdOperator {
    Gt,
    Gte,
}

impl ThresholdOperator {
    pub fn as_str(self) -> &'static str {
        match self {
            ThresholdOperator::Gt => "gt",
            ThresholdOperator::Gte => "gte",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Threshold {
    pub operator: ThresholdOperator,
    pub value: u64,
}

impl Threshold {
    fn matches(&self, value: u64) -> bool {
        match self.operator {
            ThresholdOperator::Gt => value > self.value,
            ThresholdOperator::Gte => value >= self.value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Coordinate {
    Equality(String),
    Threshold(Threshold),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AxisKind {
    Equality,
    Threshold,
}

/// `PRICING_AXES`: id, kind and authoring label.
pub const PRICING_AXES: [(&str, &str); 2] = [("serviceTier", "Service Tier"), ("inputTokens", "Input Tokens")];

fn axis_kind(axis_id: &str) -> Option<AxisKind> {
    match axis_id {
        "serviceTier" => Some(AxisKind::Equality),
        "inputTokens" => Some(AxisKind::Threshold),
        _ => None,
    }
}

/// A canonical selector: axis ids in sorted order (JS `toSorted()` on ASCII ids).
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct PricingSelector(BTreeMap<String, Coordinate>);

impl PricingSelector {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, axis_id: &str) -> Option<&Coordinate> {
        self.0.get(axis_id)
    }

    pub fn to_json(&self) -> Value {
        Value::Object(
            self.0
                .iter()
                .map(|(axis, coordinate)| {
                    let value = match coordinate {
                        Coordinate::Equality(text) => Value::String(text.clone()),
                        Coordinate::Threshold(t) => json!({ "operator": t.operator.as_str(), "value": t.value }),
                    };
                    (axis.clone(), value)
                })
                .collect(),
        )
    }

    /// `canonicalPricingSelectorKey` of an already canonical selector.
    pub fn key(&self) -> String {
        serde_json::to_string(&self.to_json()).expect("a selector serializes")
    }

    fn equality_scope_key(&self) -> String {
        let equality = PricingSelector(
            self.0
                .iter()
                .filter(|(_, c)| matches!(c, Coordinate::Equality(_)))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        equality.key()
    }
}

impl Serialize for PricingSelector {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PricingSelector {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        canonicalize_selector(Some(&Value::deserialize(deserializer)?)).map_err(D::Error::custom)
    }
}

fn describe(value: &Value) -> String {
    serde_json::to_string(value).expect("a JSON value serializes")
}

fn canonical_threshold(value: &Value, path: &str) -> Result<Threshold, PricingError> {
    let Value::Object(fields) = value else {
        return Err(PricingError::type_error(format!("{path} must be a threshold object")));
    };
    let unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "operator" && *k != "value")
        .collect();
    if !unknown.is_empty() {
        return Err(PricingError::range_error(format!(
            "{path} has unknown fields: {}",
            unknown.join(", ")
        )));
    }
    let operator = match fields.get("operator").and_then(Value::as_str) {
        Some("gt") => ThresholdOperator::Gt,
        Some("gte") => ThresholdOperator::Gte,
        _ => {
            return Err(PricingError::range_error(format!(
                "{path}.operator must be \"gt\" or \"gte\""
            )));
        }
    };
    // `Number.isSafeInteger(value) && value > 0` on the JS number the token denotes.
    let threshold = fields.get("value").and_then(floway_json::read_finite);
    match threshold {
        Some(v) if v.fract() == 0.0 && v > 0.0 && v <= 9_007_199_254_740_991.0 => Ok(Threshold {
            operator,
            value: v as u64,
        }),
        _ => Err(PricingError::range_error(format!(
            "{path}.value must be a positive safe integer"
        ))),
    }
}

/// `canonicalizePricingSelector` for a JSON selector (`None` = absent).
pub fn canonicalize_selector(selector: Option<&Value>) -> Result<PricingSelector, PricingError> {
    let Some(selector) = selector else {
        return Ok(PricingSelector::default());
    };
    // `Object.keys(undefined ?? {})`; arrays and other non-objects only reach
    // here from typed callers in the TS code, where they have no keys.
    let Value::Object(fields) = selector else {
        return Ok(PricingSelector::default());
    };
    let mut axes: Vec<&String> = fields.keys().collect();
    axes.sort();
    let mut canonical = BTreeMap::new();
    for axis_id in axes {
        let Some(kind) = axis_kind(axis_id) else {
            return Err(PricingError::range_error(format!(
                "unknown pricing selector axis: {axis_id}"
            )));
        };
        let value = &fields[axis_id];
        let coordinate = match kind {
            AxisKind::Equality => match value {
                Value::String(text) if !text.is_empty() => Coordinate::Equality(text.clone()),
                _ => {
                    return Err(PricingError::range_error(format!(
                        "pricing selector {axis_id} must be a non-empty string"
                    )));
                }
            },
            AxisKind::Threshold => {
                Coordinate::Threshold(canonical_threshold(value, &format!("pricing selector {axis_id}"))?)
            }
        };
        canonical.insert(axis_id.clone(), coordinate);
    }
    Ok(PricingSelector(canonical))
}

/// `canonicalPricingSelectorKey`.
pub fn canonical_selector_key(selector: Option<&Value>) -> Result<String, PricingError> {
    Ok(canonicalize_selector(selector)?.key())
}

/// `parsePricingSelectorKey`: the selector a stored key denotes, which must be canonical.
pub fn parse_selector_key(key: &str) -> Result<PricingSelector, PricingError> {
    let parsed: Value = serde_json::from_str(key)
        .map_err(|e| PricingError::syntax_error(format!("pricing selector key is not JSON: {e}")))?;
    if !parsed.is_object() {
        return Err(PricingError::type_error(
            "pricing selector key must encode an object".to_owned(),
        ));
    }
    let selector = canonicalize_selector(Some(&parsed))?;
    if selector.key() != key {
        return Err(PricingError::error("pricing selector key is not canonical".to_owned()));
    }
    Ok(selector)
}

/// One pricing entry as authored: an optional selector and its rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PricingEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Value>,
    pub rates: PriceVector,
}

/// Per-model pricing as flat entries; `{ rates }` is the unique base entry.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelPricing {
    pub entries: Vec<PricingEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelPricingIssue {
    EmptyCatalog {
        message: String,
    },
    EmptyRates {
        entry_index: usize,
        message: String,
    },
    InvalidRate {
        entry_index: usize,
        metric: BillingMetric,
        message: String,
    },
    InvalidSelector {
        entry_index: usize,
        message: String,
    },
    BaseCount {
        entry_indexes: Vec<usize>,
        message: String,
    },
    RateMetrics {
        entry_index: usize,
        base_index: usize,
        missing: Vec<BillingMetric>,
        added: Vec<BillingMetric>,
        message: String,
    },
    DuplicateSelector {
        selector: PricingSelector,
        selector_key: String,
        entry_indexes: Vec<usize>,
        message: String,
    },
    ThresholdOperatorConflict {
        axis_id: String,
        value: u64,
        entry_indexes: [usize; 2],
        message: String,
    },
}

impl ModelPricingIssue {
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyCatalog { .. } => "empty-catalog",
            Self::EmptyRates { .. } => "empty-rates",
            Self::InvalidRate { .. } => "invalid-rate",
            Self::InvalidSelector { .. } => "invalid-selector",
            Self::BaseCount { .. } => "base-count",
            Self::RateMetrics { .. } => "rate-metrics",
            Self::DuplicateSelector { .. } => "duplicate-selector",
            Self::ThresholdOperatorConflict { .. } => "threshold-operator-conflict",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::EmptyCatalog { message }
            | Self::EmptyRates { message, .. }
            | Self::InvalidRate { message, .. }
            | Self::InvalidSelector { message, .. }
            | Self::BaseCount { message, .. }
            | Self::RateMetrics { message, .. }
            | Self::DuplicateSelector { message, .. }
            | Self::ThresholdOperatorConflict { message, .. } => message,
        }
    }
}

fn check_rate(rate: &Value, label: &str) -> Result<(), PricingError> {
    let canonical = parse_non_negative_decimal_value(rate, label)?;
    if rate.as_str() != Some(canonical.as_str()) {
        return Err(PricingError::error(format!(
            "{label} must be canonical: {}",
            describe(&Value::String(canonical))
        )));
    }
    Ok(())
}

impl ModelPricing {
    /// `collectModelPricingIssues`, in the same order.
    pub fn issues(&self) -> Vec<ModelPricingIssue> {
        let mut issues = Vec::new();
        if self.entries.is_empty() {
            issues.push(ModelPricingIssue::EmptyCatalog {
                message: "model pricing must declare at least one entry".to_owned(),
            });
            return issues;
        }
        let mut selectors: Vec<Option<PricingSelector>> = Vec::with_capacity(self.entries.len());
        for (entry_index, entry) in self.entries.iter().enumerate() {
            let metrics = pricing_metrics(&entry.rates);
            if metrics.is_empty() {
                issues.push(ModelPricingIssue::EmptyRates {
                    entry_index,
                    message: format!("model pricing entry {entry_index}.rates must contain at least one rate"),
                });
            }
            for metric in metrics {
                let label = format!("model pricing entry {entry_index}.rates.{}", metric.as_str());
                if let Err(error) = check_rate(&entry.rates[metric.as_str()], &label) {
                    issues.push(ModelPricingIssue::InvalidRate {
                        entry_index,
                        metric,
                        message: error.message,
                    });
                }
            }
            let selector = canonicalize_selector(entry.selector.as_ref()).and_then(|selector| {
                if let Some(Coordinate::Equality(tier)) = selector.get("serviceTier")
                    && billable_service_tier(Some(tier)).is_none()
                {
                    return Err(PricingError::range_error(
                        "pricing selector serviceTier must not denote Base; omit the coordinate instead".to_owned(),
                    ));
                }
                Ok(selector)
            });
            match selector {
                Ok(selector) => selectors.push(Some(selector)),
                Err(error) => {
                    issues.push(ModelPricingIssue::InvalidSelector {
                        entry_index,
                        message: error.message,
                    });
                    selectors.push(None);
                }
            }
        }

        let base_indexes: Vec<usize> = selectors
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_ref().is_some_and(PricingSelector::is_empty))
            .map(|(i, _)| i)
            .collect();
        if base_indexes.len() != 1 {
            issues.push(ModelPricingIssue::BaseCount {
                entry_indexes: base_indexes.clone(),
                message: "model pricing must declare exactly one base entry".to_owned(),
            });
        } else {
            let base_index = base_indexes[0];
            let expected = pricing_metrics(&self.entries[base_index].rates);
            for (entry_index, entry) in self.entries.iter().enumerate() {
                if entry_index == base_index {
                    continue;
                }
                let metrics = pricing_metrics(&entry.rates);
                let missing: Vec<_> = expected.iter().copied().filter(|m| !metrics.contains(m)).collect();
                let added: Vec<_> = metrics.iter().copied().filter(|m| !expected.contains(m)).collect();
                if !missing.is_empty() || !added.is_empty() {
                    let names: Vec<&str> = expected.iter().map(|m| m.as_str()).collect();
                    issues.push(ModelPricingIssue::RateMetrics {
                        entry_index,
                        base_index,
                        missing,
                        added,
                        message: format!(
                            "model pricing entry {entry_index}.rates must define the same metrics as the base entry ({})",
                            names.join(", ")
                        ),
                    });
                }
            }
        }

        // Duplicate selectors, in first-occurrence order of each key.
        let mut by_key: Vec<(String, Vec<usize>)> = Vec::new();
        for (entry_index, selector) in selectors.iter().enumerate() {
            let Some(selector) = selector else { continue };
            let key = selector.key();
            match by_key.iter_mut().find(|(k, _)| *k == key) {
                Some((_, indexes)) => indexes.push(entry_index),
                None => by_key.push((key, vec![entry_index])),
            }
        }
        for (selector_key, entry_indexes) in by_key {
            if entry_indexes.len() < 2 {
                continue;
            }
            issues.push(ModelPricingIssue::DuplicateSelector {
                selector: selectors[entry_indexes[0]].clone().expect("indexed selectors parsed"),
                message: format!("duplicate pricing entry selector: {selector_key}"),
                selector_key,
                entry_indexes,
            });
        }

        // Threshold operators must agree at the same value across overlapping
        // equality scopes; scopes keep insertion order like the TS Map.
        type Operators = HashMap<u64, (ThresholdOperator, usize)>;
        let mut scopes: Vec<(String, HashMap<String, Operators>)> = Vec::new();
        let mut seen = BTreeSet::new();
        for (entry_index, selector) in selectors.iter().enumerate() {
            let Some(selector) = selector else { continue };
            if !seen.insert(selector.key()) {
                continue;
            }
            let scope_key = selector.equality_scope_key();
            for (axis_id, coordinate) in &selector.0 {
                let Coordinate::Threshold(threshold) = coordinate else {
                    continue;
                };
                let overlapping: Vec<String> = if scope_key == "{}" {
                    scopes.iter().map(|(k, _)| k.clone()).collect()
                } else {
                    vec!["{}".to_owned(), scope_key.clone()]
                };
                for scope in overlapping {
                    let existing = scopes
                        .iter()
                        .find(|(k, _)| *k == scope)
                        .and_then(|(_, axes)| axes.get(axis_id))
                        .and_then(|ops| ops.get(&threshold.value));
                    if let Some(&(operator, existing_index)) = existing
                        && operator != threshold.operator
                    {
                        issues.push(ModelPricingIssue::ThresholdOperatorConflict {
                            axis_id: axis_id.clone(),
                            value: threshold.value,
                            entry_indexes: [existing_index, entry_index],
                            message: format!(
                                "conflicting pricing threshold operators for {axis_id} at {} in overlapping equality scopes",
                                threshold.value
                            ),
                        });
                    }
                }
                let position = match scopes.iter().position(|(k, _)| *k == scope_key) {
                    Some(position) => position,
                    None => {
                        scopes.push((scope_key.clone(), HashMap::new()));
                        scopes.len() - 1
                    }
                };
                scopes[position]
                    .1
                    .entry(axis_id.clone())
                    .or_default()
                    .insert(threshold.value, (threshold.operator, entry_index));
            }
        }
        issues
    }

    /// `validateModelPricing` + compilation: the first issue fails it.
    pub fn compile(&self) -> Result<CompiledModelPricing, PricingError> {
        if let Some(issue) = self.issues().into_iter().next() {
            return Err(PricingError::error(issue.message().to_owned()));
        }
        let mut rates_by_selector_key = HashMap::new();
        let mut bands: HashMap<String, HashMap<String, BTreeMap<u64, Threshold>>> = HashMap::new();
        for entry in &self.entries {
            let selector = canonicalize_selector(entry.selector.as_ref())?;
            rates_by_selector_key.insert(selector.key(), entry.rates.clone());
            for (axis_id, coordinate) in &selector.0 {
                if let Coordinate::Threshold(threshold) = coordinate {
                    bands
                        .entry(axis_id.clone())
                        .or_default()
                        .entry(selector.equality_scope_key())
                        .or_default()
                        .insert(threshold.value, threshold.clone());
                }
            }
        }
        let threshold_bands = bands
            .into_iter()
            .map(|(axis, by_scope)| {
                let by_scope = by_scope
                    .into_iter()
                    .map(|(scope, bands)| (scope, bands.into_values().rev().collect()))
                    .collect();
                (axis, by_scope)
            })
            .collect();
        Ok(CompiledModelPricing {
            rates_by_selector_key,
            threshold_bands,
        })
    }
}

/// A validated catalog ready for [`price_request`].
#[derive(Debug, Clone)]
pub struct CompiledModelPricing {
    rates_by_selector_key: HashMap<String, PriceVector>,
    /// axis id → equality scope key → bands by descending value.
    threshold_bands: HashMap<String, HashMap<String, Vec<Threshold>>>,
}

/// The request facts pricing projects onto selector axes.
#[derive(Debug, Clone, Default)]
pub struct PricingContext<'a> {
    pub service_tier: Option<&'a str>,
    pub input_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PricedRequest {
    pub selector: PricingSelector,
    pub rates: Option<PriceVector>,
}

/// `priceRequest`: the exact selector's rates, else the whole base vector.
pub fn price_request(
    pricing: Option<&CompiledModelPricing>,
    context: &PricingContext<'_>,
) -> Result<PricedRequest, PricingError> {
    let mut selector = Map::new();
    if let Some(tier) = context.service_tier {
        selector.insert("serviceTier".to_owned(), Value::String(tier.to_owned()));
    }
    let scope_key = canonicalize_selector(Some(&Value::Object(selector.clone())))?.equality_scope_key();
    if let Some(input_tokens) = context.input_tokens {
        let by_scope = pricing.and_then(|p| p.threshold_bands.get("inputTokens"));
        let mut bands: Vec<&Threshold> = by_scope.and_then(|s| s.get("{}")).into_iter().flatten().collect();
        if scope_key != "{}" {
            bands.extend(by_scope.and_then(|s| s.get(&scope_key)).into_iter().flatten());
        }
        // Stable descending sort: global bands stay ahead of scoped bands at equal values.
        bands.sort_by_key(|band| std::cmp::Reverse(band.value));
        if let Some(band) = bands.into_iter().find(|band| band.matches(input_tokens)) {
            selector.insert(
                "inputTokens".to_owned(),
                json!({ "operator": band.operator.as_str(), "value": band.value }),
            );
        }
    }
    let canonical = canonicalize_selector(Some(&Value::Object(selector)))?;
    if let Some(rates) = pricing.and_then(|p| p.rates_by_selector_key.get(&canonical.key())) {
        return Ok(PricedRequest {
            selector: canonical,
            rates: Some(rates.clone()),
        });
    }
    match pricing.and_then(|p| p.rates_by_selector_key.get("{}")) {
        Some(base) => Ok(PricedRequest {
            selector: PricingSelector::default(),
            rates: Some(base.clone()),
        }),
        None => Ok(PricedRequest {
            selector: canonical,
            rates: None,
        }),
    }
}

/// `perMillionTokenRates`: published per-million prices to per-unit rates.
pub fn per_million_token_rates(published: &[(BillingMetric, &str)]) -> Result<PriceVector, PricingError> {
    published
        .iter()
        .map(|(metric, price)| {
            Ok((
                metric.as_str().to_owned(),
                Value::String(divide_decimal_string(price, "1000000")?),
            ))
        })
        .collect()
}

/// `tokenPricingEntry`: a validated entry from published per-million prices.
pub fn token_pricing_entry(
    published: &[(BillingMetric, &str)],
    selector: Option<Value>,
) -> Result<PricingEntry, PricingError> {
    let rates = per_million_token_rates(published)?;
    let metrics = pricing_metrics(&rates);
    if metrics.is_empty() {
        return Err(PricingError::error(
            "price vector must contain at least one rate".to_owned(),
        ));
    }
    for metric in metrics {
        check_rate(&rates[metric.as_str()], &format!("price vector.{}", metric.as_str()))?;
    }
    let canonical = canonicalize_selector(selector.as_ref())?;
    Ok(PricingEntry {
        selector: (!canonical.is_empty()).then(|| canonical.to_json()),
        rates,
    })
}

/// `tokenBasePricing`.
pub fn token_base_pricing(published: &[(BillingMetric, &str)]) -> Result<ModelPricing, PricingError> {
    let pricing = ModelPricing {
        entries: vec![token_pricing_entry(published, None)?],
    };
    pricing.compile()?;
    Ok(pricing)
}

/// A rate as stored in a price vector, if present.
pub fn rate(rates: &PriceVector, metric: BillingMetric) -> Option<DecimalString> {
    rates.get(metric.as_str()).and_then(Value::as_str).map(str::to_owned)
}
