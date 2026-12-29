//! What a backup must hold. Port of
//! `gateway/control-plane/src/data-transfer/import-schema.ts`: the first thing
//! that is wrong is told, by collection and index.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::LazyLock;

use floway_gateway_access_control::schemas::access_record_input;
use floway_gateway_access_control::{AccessPrincipal, AccessRecordInput};
use floway_gateway_contracts::client_settings::{
    CLIENT_SETTINGS_OVERRIDE_SCOPES, ClientSettingsOverrideScope, parse_client_settings_overrides,
};
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::performance::{PerformanceBucketRow, PerformanceMetric, PerformanceMetricsRecord};
use floway_gateway_contracts::preferences::parse_user_preferences;
use floway_gateway_contracts::request_log::REQUEST_LOG_RETENTION_MAX_DAYS;
use floway_gateway_contracts::retention::RETENTION_MAX_SECONDS;
use floway_gateway_contracts::usage_metrics::{UsageMetricRecord, UsageRecord, WebSearchUsageRecord};
use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_gateway_repo::accounts::{
    OAuthIdentityInput, StoredUserPreferences, UserPasskeyInput, UserRecoveryCodeInput, UserTotp,
};
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::delegation::{GroupOwner, InvitationGrant, Sponsorship};
use floway_gateway_repo::proxies::ProxyInput;
use floway_gateway_repo::server_secret::parse_server_secret;
use floway_gateway_repo::settings::{ClientSettingsRecord, RequestLogSettings, SiteSettings, WebSearchConfig};
use floway_gateway_repo::upstream_groups::UpstreamGroupWithMembers;
use floway_gateway_repo::upstreams::UpstreamMetricRecord;
use floway_gateway_repo::users::{GroupWithMembers, SEED_ADMIN_USER_ID, User};
use floway_gateway_web_search::config::parse_web_search_config;
use floway_json::number::token_value;
use floway_json::string::{length, trim};
use floway_json::to_number;
use floway_pricing::{BillingMetric, DecimalString, canonicalize_selector, parse_non_negative_decimal_value};
use floway_proxy::parse_proxy_uri;
use floway_schema::{
    Schema, all_different, array, boolean, loose_object, number, object, one_of, strict_object, string, unknown,
};
use floway_upstream_control_plane::UpstreamControlPlanes;
use floway_upstream_shared::disabled_public_models::parse_disabled_public_model_ids_wire;
use floway_upstream_shared::hue::normalize_upstream_hue;
use floway_upstream_shared::metrics::normalize_upstream_metric_identity;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field};
use floway_upstream_shared::model_prefix::normalize_model_prefix;
use floway_upstream_shared::options::parse_option_overrides_wire;
use floway_upstream_shared::proxy_fallback_list::{
    ProxyFallbackEntry, is_direct_fallback_id, normalize_proxy_fallback_list,
};
use floway_upstream_shared::record::{UpstreamRecord, is_valid_upstream_kind};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::schemas::USERNAME_PATTERN;
use crate::shared::passwords::is_password_hash;
use crate::shared::upstream_ids::parse_upstream_ids_value;

/// An upstream of a backup, with its models if they are configured by hand.
pub struct ImportedUpstream {
    pub record: UpstreamRecord,
    pub manual_models: Option<Vec<UpstreamModelConfig>>,
}

/// `ParsedImportData`.
pub struct ImportData {
    pub users: Vec<User>,
    pub oauth_identities: Vec<OAuthIdentityInput>,
    pub user_totp: Vec<UserTotp>,
    pub user_recovery_codes: Vec<UserRecoveryCodeInput>,
    pub user_passkeys: Vec<UserPasskeyInput>,
    pub user_preferences: Vec<StoredUserPreferences>,
    pub groups: Vec<GroupWithMembers>,
    pub access_records: Vec<AccessRecordInput>,
    pub upstream_groups: Vec<UpstreamGroupWithMembers>,
    pub sponsorships: Vec<Sponsorship>,
    pub group_owners: Vec<GroupOwner>,
    pub invitation_grants: Vec<InvitationGrant>,
    pub api_keys: Vec<ApiKey>,
    pub upstreams: Vec<ImportedUpstream>,
    pub proxies: Vec<ProxyInput>,
    pub usage: Vec<UsageRecord>,
    pub search_usage: Vec<WebSearchUsageRecord>,
    pub upstream_metrics: Vec<UpstreamMetricRecord>,
    /// `None`: the backup holds none and leaves what there is.
    pub performance: Option<Vec<PerformanceMetricsRecord>>,
    pub search_config: WebSearchConfig,
    pub site_settings: SiteSettings,
    pub client_settings: Vec<ClientSettingsRecord>,
}

/// What is wrong, in words for the caller.
type Checked<T> = Result<T, String>;

const NOT_A_RECORD: &str = "record must be an object";
const HOUR_PATTERN: &str = r"^\d{4}-\d{2}-\d{2}T\d{2}$";
const LEGACY_UPSTREAM_PREFIXES: [&str; 2] = ["openai:", "copilot:"];

fn is_legacy_upstream_identity(id: &str) -> bool {
    LEGACY_UPSTREAM_PREFIXES.iter().any(|prefix| id.starts_with(prefix))
}

fn told(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn parse(schema: &Schema, value: Option<Value>) -> Checked<Value> {
    let parsed = schema.parse(value).map_err(|issue| issue.message)?;
    Ok(parsed.unwrap_or_default())
}

fn read<T: DeserializeOwned>(schema: &Schema, value: Option<Value>) -> Checked<T> {
    serde_json::from_value(parse(schema, value)?).map_err(told)
}

/// `parseRecord`.
fn as_record(value: Value, otherwise: &str) -> Checked<Map<String, Value>> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(otherwise.to_owned()),
    }
}

/// `objectIncludingArraySchema`: a list is a record without the fields.
fn as_record_or_list(value: Value, otherwise: &str) -> Checked<Map<String, Value>> {
    match value {
        Value::Array(_) => Ok(Map::new()),
        value => as_record(value, otherwise),
    }
}

// --- Fields ---
//
// The words name the field, and schemas keep them for good.

/// `nonEmptyStringSchema`.
macro_rules! text {
    ($field:literal) => {
        string()
            .error(concat!($field, " must be a string"))
            .trim()
            .refine(is_not_empty, concat!($field, " must be a non-empty string"))
    };
}

/// `nullableStringSchema`.
macro_rules! nullable_text {
    ($field:literal) => {
        string()
            .nullable()
            .error(concat!($field, " must be null or an ISO string"))
    };
}

/// `positiveIntegerSchema`.
macro_rules! positive {
    ($field:literal) => {
        number()
            .int()
            .positive()
            .error(concat!($field, " must be a positive integer"))
    };
}

/// `nonNegativeIntegerSchema`.
macro_rules! count {
    ($field:literal) => {
        count_or(concat!($field, " must be a non-negative integer"))
    };
}

fn is_not_empty(value: &Value) -> bool {
    value.as_str() != Some("")
}

/// `nonNegativeSafeIntegerSchema`.
fn count_or(message: &'static str) -> Schema {
    number().int().non_negative().error(message)
}

/// `nonEmptyStringWithError`.
fn text_or(message: &'static str) -> Schema {
    string().min_length(1).error(message)
}

fn hour_or(message: &'static str) -> Schema {
    string().error(message).regex_or(HOUR_PATTERN, message)
}

/// The value of a field that may be absent or null.
fn or_default(schema: Schema, default: Value) -> Schema {
    schema.nullish().transform(move |value| {
        Ok(Some(
            value
                .filter(|value| !value.is_null())
                .unwrap_or_else(|| default.clone()),
        ))
    })
}

/// `parsedBy`: a field that `parser` reads, which writes it in turn.
fn parsed_by<T: serde::Serialize>(
    parser: impl Fn(Option<&Value>) -> Result<T, String> + Send + Sync + 'static,
) -> Schema {
    unknown().transform(move |value| Ok(Some(serde_json::to_value(parser(value.as_ref())?).map_err(told)?)))
}

static USER_ID: LazyLock<Schema> = LazyLock::new(|| positive!("userId"));

// --- Records ---

fn dump_retention(value: Option<&Value>) -> Checked<Option<i64>> {
    let number = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(number)) => token_value(number),
        Some(_) => 0.0,
    };
    if number.fract() == 0.0 && (1.0..=RETENTION_MAX_SECONDS as f64).contains(&number) {
        return Ok(Some(number as i64));
    }
    Err(format!(
        "dumpRetentionSeconds must be null or a positive integer up to {RETENTION_MAX_SECONDS}"
    ))
}

static API_KEY: LazyLock<Schema> = LazyLock::new(|| {
    let server_secret = |value: Option<&Value>| {
        let secret = value.and_then(Value::as_str).unwrap_or_default();
        parse_server_secret(secret, "serverSecret")
            .map(str::to_owned)
            .map_err(told)
    };
    object(vec![
        ("enabled", boolean().error("enabled must be a boolean")),
        ("upstreamIds", parsed_by(parse_upstream_ids_value)),
        ("userId", positive!("userId")),
        ("deletedAt", nullable_text!("deletedAt")),
        ("id", text!("id")),
        ("name", text!("name")),
        ("key", text!("key")),
        ("serverSecret", parsed_by(server_secret)),
        ("createdAt", text!("createdAt")),
        ("lastUsedAt", text!("lastUsedAt").optional()),
        ("dumpRetentionSeconds", parsed_by(dump_retention).optional()),
    ])
    .error(NOT_A_RECORD)
});

static USER: LazyLock<Schema> = LazyLock::new(|| {
    const USERNAME: &str = "username must match ^[a-zA-Z0-9_.-]{1,64}$";
    const PASSWORD_HASH: &str = "passwordHash must be null, start with pbkdf2-sha256$, or be a supported legacy hash";
    let password_hash = string().refine(|value| value.as_str().is_some_and(is_password_hash), PASSWORD_HASH);
    object(vec![
        ("id", positive!("id")),
        (
            "username",
            string().error(USERNAME).regex_or(USERNAME_PATTERN, USERNAME),
        ),
        ("passwordHash", password_hash.nullable().error(PASSWORD_HASH)),
        ("isAdmin", boolean().error("isAdmin must be a boolean")),
        ("enabled", boolean().error("enabled must be a boolean").optional()),
        ("deletedAt", nullable_text!("deletedAt")),
        ("createdAt", text!("createdAt")),
        (
            "passwordChangeRequired",
            boolean().error("passwordChangeRequired must be a boolean").optional(),
        ),
    ])
});

static OAUTH_IDENTITY: LazyLock<Schema> = LazyLock::new(|| {
    let provider = string().error("provider must be a string");
    object(vec![
        ("userId", positive!("userId")),
        (
            "provider",
            provider.regex_or("^[a-z0-9][a-z0-9-]*$", "provider must match ^[a-z0-9][a-z0-9-]*$"),
        ),
        ("providerUserId", text!("providerUserId")),
        ("createdAt", text!("createdAt")),
    ])
});

static USER_TOTP: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("userId", positive!("userId")),
        ("secret", text!("secret")),
        ("confirmedAt", or_default(nullable_text!("confirmedAt"), Value::Null)),
        ("lastUsedStep", or_default(count!("lastUsedStep"), json!(0))),
        ("createdAt", text!("createdAt")),
    ])
});

static USER_RECOVERY_CODE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("userId", positive!("userId")),
        ("codeHash", text!("codeHash")),
        ("usedAt", or_default(nullable_text!("usedAt"), Value::Null)),
        ("createdAt", text!("createdAt")),
    ])
});

static USER_PASSKEY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("userId", positive!("userId")),
        ("credentialId", text!("credentialId")),
        ("publicKey", text!("publicKey")),
        ("counter", or_default(count!("counter"), json!(0))),
        ("transports", or_default(nullable_text!("transports"), Value::Null)),
        ("aaguid", or_default(nullable_text!("aaguid"), Value::Null)),
        ("name", text!("name")),
        ("rpId", text!("rpId")),
        ("createdAt", text!("createdAt")),
        ("lastUsedAt", or_default(nullable_text!("lastUsedAt"), Value::Null)),
        ("deletedAt", or_default(nullable_text!("deletedAt"), Value::Null)),
    ])
});

static USER_PREFERENCES: LazyLock<Schema> = LazyLock::new(|| {
    let preferences = parsed_by(|value| parse_user_preferences(value).map_err(told));
    object(vec![("userId", positive!("userId")), ("preferences", preferences)])
});

static CLIENT_SETTINGS: LazyLock<Schema> = LazyLock::new(|| {
    let settings = |value: Option<&Value>| parse_client_settings_overrides(value.unwrap_or(&Value::Null)).map_err(told);
    let scope = one_of(&CLIENT_SETTINGS_OVERRIDE_SCOPES).error("scope must be one of global, user, key");
    strict_object(vec![
        ("scope", scope),
        ("scopeId", text!("scopeId")),
        ("settings", parsed_by(settings)),
    ])
    .check(|record| {
        let id = record["scopeId"].as_str().unwrap_or_default();
        let is_user_id = !id.starts_with('0') && !id.is_empty() && id.bytes().all(|digit| digit.is_ascii_digit());
        match record["scope"].as_str() {
            Some("global") if id != "global" => Some("global clientSettings scopeId must be 'global'".to_owned()),
            Some("user") if !is_user_id => {
                Some("user clientSettings scopeId must be a positive integer string".to_owned())
            }
            _ => None,
        }
    })
});

static GROUP: LazyLock<Schema> = LazyLock::new(|| {
    let name = text_or("name must be a non-empty string").refine(
        |value| length(value.as_str().unwrap_or_default()) <= 64,
        "name must be 64 characters or fewer",
    );
    let member_ids = array(positive!("memberIds entries"));
    strict_object(vec![
        ("id", positive!("id")),
        ("name", name),
        ("hue", number().int().at_least(0.0).at_most(359.0)),
        ("createdAt", text!("createdAt")),
        ("deletedAt", nullable_text!("deletedAt")),
        (
            "memberIds",
            member_ids.refine(all_different, "memberIds contains duplicates"),
        ),
    ])
});

static ACCESS_RECORD: LazyLock<Schema> = LazyLock::new(access_record_input);

fn decimal(value: Option<&Value>, label: &str) -> Checked<DecimalString> {
    let value = value.ok_or_else(|| format!("{label} must be a decimal string: undefined"))?;
    parse_non_negative_decimal_value(value, label).map_err(told)
}

fn usage_metrics(value: Option<Value>) -> Checked<Vec<UsageMetricRecord>> {
    let Some(Value::Array(rows)) = value else {
        return Err("metrics must be an array".to_owned());
    };
    let mut metrics: Vec<UsageMetricRecord> = Vec::with_capacity(rows.len());
    for row in rows {
        let row = as_record(row, "metrics must contain objects")?;
        let metric = row.get("metric");
        let known = metric
            .and_then(Value::as_str)
            .and_then(|name| BillingMetric::ALL.into_iter().find(|metric| metric.as_str() == name));
        let metric = known.ok_or_else(|| {
            let given = metric.map_or_else(|| "undefined".to_owned(), Value::to_string);
            format!("unknown usage metric: {given}")
        })?;
        let quantity = decimal(row.get("quantity"), "metric quantity")?;
        let unit_price = match row.get("unitPrice") {
            Some(Value::Null) => None,
            price => Some(decimal(price, "metric unitPrice")?),
        };
        if metrics.iter().any(|known| known.metric == metric) {
            return Err(format!("duplicate usage metric: {}", metric.as_str()));
        }
        metrics.push(UsageMetricRecord {
            metric,
            quantity,
            unit_price,
        });
    }
    Ok(metrics)
}

fn usage(value: Value) -> Checked<UsageRecord> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        const INVALID: &str = "record has invalid usage fields";
        loose_object(vec![
            ("keyId", text_or(INVALID)),
            ("model", text_or(INVALID)),
            ("upstream", string().nullable().error(INVALID)),
            ("hour", hour_or(INVALID)),
            ("requests", count_or(INVALID)),
        ])
        .error(NOT_A_RECORD)
    });
    let mut fields = as_record(parse(&FIELDS, Some(value))?, NOT_A_RECORD)?;
    if fields["upstream"].as_str().is_some_and(is_legacy_upstream_identity) {
        return Err("upstream must use a raw upstream id, not a legacy provider-prefixed identity".to_owned());
    }
    let selector = fields.shift_remove("pricingSelector").filter(Value::is_object);
    let selector = selector.ok_or("pricingSelector must be an object")?;
    let pricing_selector =
        canonicalize_selector(Some(&selector)).map_err(|error| format!("invalid pricingSelector: {error}"))?;
    let metrics = usage_metrics(fields.shift_remove("metrics"))?;
    let mut text = |name: &str| match fields.shift_remove(name) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    Ok(UsageRecord {
        key_id: text("keyId").unwrap_or_default(),
        model: text("model").unwrap_or_default(),
        upstream: text("upstream"),
        hour: text("hour").unwrap_or_default(),
        requests: fields["requests"].as_i64().unwrap_or_default(),
        pricing_selector,
        metrics,
    })
}

fn search_usage(value: Value) -> Checked<WebSearchUsageRecord> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        let action = one_of(&["search", "fetch_page"]).error("action must be \"search\" or \"fetch_page\"");
        loose_object(vec![
            ("keyId", text_or("keyId must be a non-empty string")),
            ("action", action),
            ("hour", hour_or("hour must be a valid UTC hour (YYYY-MM-DDTHH)")),
            ("requests", count_or("requests must be a non-negative safe integer")),
        ])
    });
    let fields = as_record_or_list(value, NOT_A_RECORD)?;
    let backend = fields.get("backend").and_then(Value::as_str);
    if !backend.is_some_and(|name| name.parse::<WebSearchBackendName>().is_ok()) {
        return Err("invalid backend".to_owned());
    }
    read(&FIELDS, Some(fields.into()))
}

const MALFORMED_PERFORMANCE: &str = "record fields are missing or malformed";

fn performance_bucket(value: Value) -> Checked<PerformanceBucketRow> {
    const MALFORMED: &str = "bucket metric/lower/upper/count fields are missing or malformed";
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        object(vec![
            ("metric", one_of(&["ttft_ms", "tpot_us"]).error(MALFORMED)),
            ("lower", count_or(MALFORMED)),
            ("upper", count_or(MALFORMED).nullable()),
            ("count", count_or(MALFORMED)),
        ])
    });
    let fields = as_record_or_list(value, "bucket is not an object")?;
    let bucket: PerformanceBucketRow = read(&FIELDS, Some(fields.into()))?;
    match bucket.upper {
        Some(upper) if upper <= bucket.lower => Err(MALFORMED.to_owned()),
        _ => Ok(bucket),
    }
}

fn performance(value: Value) -> Checked<PerformanceMetricsRecord> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        let text = || text_or(MALFORMED_PERFORMANCE);
        let count = || count_or(MALFORMED_PERFORMANCE);
        let upstream = text().refine(
            |value| !value.as_str().is_some_and(is_legacy_upstream_identity),
            MALFORMED_PERFORMANCE,
        );
        object(vec![
            ("operation", unknown().optional()),
            ("hour", hour_or(MALFORMED_PERFORMANCE)),
            ("keyId", text()),
            ("model", text()),
            ("upstream", upstream),
            ("runtimeLocation", text()),
            ("requests", count()),
            ("ttftSamplesOk", count()),
            ("errorsWithOutput", count()),
            ("errorsNoOutput", count()),
            ("neutral", count()),
            ("tpotSamples", count()),
            ("ttftMsSum", count()),
            ("tpotUsSum", count()),
        ])
    });
    let mut fields = as_record_or_list(value, "record is not an object")?;
    let malformed = || MALFORMED_PERFORMANCE.to_owned();
    let operation = fields.get("operation").filter(|name| name.is_string()).cloned();
    serde_json::from_value::<PerformanceOperation>(operation.unwrap_or_default()).map_err(|_| malformed())?;
    let given = fields.shift_remove("buckets");
    let mut fields = as_record(parse(&FIELDS, Some(fields.into()))?, NOT_A_RECORD)?;
    let Some(Value::Array(given)) = given else {
        return Err(malformed());
    };
    fields.insert("buckets".to_owned(), json!([]));
    let mut record: PerformanceMetricsRecord = serde_json::from_value(fields.into()).map_err(told)?;
    let with_output = record.ttft_samples_ok.saturating_add(record.errors_with_output);
    let counted = with_output
        .saturating_add(record.errors_no_output)
        .saturating_add(record.neutral);
    if counted != record.requests {
        return Err("ttftSamplesOk + errorsWithOutput + errorsNoOutput + neutral must equal requests".to_owned());
    }
    if record.tpot_samples > with_output {
        return Err("tpotSamples must not exceed ttftSamplesOk + errorsWithOutput".to_owned());
    }
    let mut buckets: Vec<PerformanceBucketRow> = Vec::with_capacity(given.len());
    let mut seen = HashSet::new();
    let (mut ttft, mut tpot) = (0i64, 0i64);
    for bucket in given {
        let bucket = performance_bucket(bucket)?;
        if !seen.insert((bucket.metric, bucket.lower)) {
            return Err(format!(
                "duplicate bucket entry for {{metric: {}, lower: {}}}",
                bucket.metric.as_str(),
                bucket.lower
            ));
        }
        let sum = match bucket.metric {
            PerformanceMetric::TtftMs => &mut ttft,
            PerformanceMetric::TpotUs => &mut tpot,
        };
        *sum = sum.saturating_add(bucket.count);
        buckets.push(bucket);
    }
    if ttft != with_output {
        return Err(format!(
            "ttft_ms bucket sum ({ttft}) must equal ttftSamplesOk + errorsWithOutput ({with_output})"
        ));
    }
    if tpot != record.tpot_samples {
        return Err(format!(
            "tpot_us bucket sum ({tpot}) must equal tpotSamples ({})",
            record.tpot_samples
        ));
    }
    record.buckets = buckets;
    Ok(record)
}

fn upstream_metric(value: Value) -> Checked<UpstreamMetricRecord> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        strict_object(vec![
            ("upstreamId", string().min_length(1)),
            ("name", unknown()),
            ("labels", unknown()),
            ("timestamp", number().int().non_negative()),
            ("value", number()),
        ])
    });
    let fields = parse(&FIELDS, Some(value))?;
    let name = fields["name"].as_str().unwrap_or_default();
    let identity = normalize_upstream_metric_identity(name, &fields["labels"]).map_err(told)?;
    Ok(UpstreamMetricRecord {
        upstream_id: fields["upstreamId"].as_str().unwrap_or_default().to_owned(),
        name: identity.name,
        timestamp: fields["timestamp"].as_i64().unwrap_or_default(),
        value: fields["value"].as_f64().unwrap_or_default(),
        labels: identity.labels,
    })
}

fn proxy(value: Value) -> Checked<ProxyInput> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        object(vec![
            ("id", text!("id")),
            ("name", text!("name")),
            ("url", text!("url")),
        ])
        .error(NOT_A_RECORD)
    });
    static ID: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", text!("id"))]).error(NOT_A_RECORD));
    let id = parse(&ID, Some(value.clone()))?;
    if id["id"].as_str().is_some_and(is_direct_fallback_id) {
        return Err("id must not be a reserved direct-transport sentinel".to_owned());
    }
    let timeout = value.get("dial_timeout_seconds").cloned();
    let mut fields = parse(&FIELDS, Some(value))?;
    let url = fields["url"].as_str().unwrap_or_default();
    parse_proxy_uri(url).map_err(|error| format!("url did not parse: {error}"))?;
    let timeout = match timeout {
        Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let seconds = token_value(&number);
            let is_whole = seconds.fract() == 0.0 && seconds > 0.0;
            Some(
                is_whole
                    .then_some(seconds as i64)
                    .ok_or("dial_timeout_seconds must be a positive integer")?,
            )
        }
        _ => return Err("dial_timeout_seconds must be null or a positive integer".to_owned()),
    };
    fields["dialTimeoutSeconds"] = json!(timeout);
    serde_json::from_value(fields).map_err(told)
}

fn proxy_fallback_list(value: Option<Value>) -> Checked<Vec<ProxyFallbackEntry>> {
    static LIST: LazyLock<Schema> = LazyLock::new(|| {
        let colo = string().error("proxy_fallback_list entry .colos members must be strings");
        let colos = array(colo).error("proxy_fallback_list entry .colos must be an array");
        let entry = object(vec![
            ("id", string().error("proxy_fallback_list entry .id must be a string")),
            ("colos", colos.optional()),
        ]);
        array(entry.error("proxy_fallback_list entries must be objects")).error("proxy_fallback_list must be an array")
    });
    match value {
        None => Ok(Vec::new()),
        value => Ok(normalize_proxy_fallback_list(&read::<Vec<_>>(&LIST, value)?)),
    }
}

/// `createUpstreamWireSchema`. The configuration and state of an upstream whose
/// vendor is not here are taken as they are.
fn upstream(vendors: &UpstreamControlPlanes, value: Value) -> Checked<ImportedUpstream> {
    static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        let interval = number().error("usage_refresh_interval_minutes must be a nonnegative integer");
        object(vec![
            ("name", text!("name")),
            ("usage_refresh_interval_minutes", interval.int().non_negative()),
            ("created_at", text!("created_at")),
            ("updated_at", text!("updated_at")),
        ])
    });
    static FIRST_FIELDS: LazyLock<Schema> = LazyLock::new(|| {
        object(vec![
            ("enabled", boolean().error("enabled must be a boolean")),
            ("sort_order", number().error("sort_order must be a finite number")),
            ("id", text!("id")),
        ])
    });
    let mut wire = as_record(value, NOT_A_RECORD)?;
    for legacy in ["enabled_fixes", "flag_overrides"] {
        if wire.contains_key(legacy) {
            return Err(format!(
                "legacy '{legacy}' field is no longer supported; re-export from the current deployment"
            ));
        }
    }
    let kind = wire.get("kind").and_then(Value::as_str);
    let kind = kind.filter(|kind| is_valid_upstream_kind(kind));
    let kind = kind.ok_or("kind must be a valid upstream kind slug")?.to_owned();
    let mut take = |names: &[&str]| {
        let taken = names
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), wire.shift_remove(*name)?)));
        Value::Object(taken.collect())
    };
    let first = parse(&FIRST_FIELDS, Some(take(&["enabled", "sort_order", "id"])))?;
    let id = first["id"].as_str().unwrap_or_default().to_owned();
    if is_legacy_upstream_identity(&id) {
        return Err("id must use a raw upstream id, not a legacy provider-prefixed identity".to_owned());
    }
    let names = ["name", "usage_refresh_interval_minutes", "created_at", "updated_at"];
    let fields = parse(&FIELDS, Some(take(&names)))?;
    let text = |name: &str| fields[name].as_str().unwrap_or_default().to_owned();
    let overrides = wire.get("option_overrides").unwrap_or(&Value::Null);
    let option_overrides = parse_option_overrides_wire(overrides).map_err(told)?;
    let disabled = parse_disabled_public_model_ids_wire(wire.get("disabled_public_model_ids")).map_err(told)?;
    let proxy_fallback_list = proxy_fallback_list(wire.shift_remove("proxy_fallback_list"))?;
    let prefix = wire.get("model_prefix").unwrap_or(&Value::Null);
    let model_prefix = normalize_model_prefix(prefix).map_err(told)?;
    let hue = wire.get("hue").ok_or("upstreamHue must be a number, got undefined")?;
    let hue = normalize_upstream_hue(hue).map_err(told)?;

    let state = wire.shift_remove("state");
    let config = wire.shift_remove("config");
    let manual_models = wire.shift_remove("manual_models");
    let mut record = UpstreamRecord {
        id,
        name: text("name"),
        enabled: first["enabled"].as_bool().unwrap_or_default(),
        usage_refresh_interval_minutes: fields["usage_refresh_interval_minutes"].as_i64().unwrap_or_default(),
        sort_order: first["sort_order"].as_f64().unwrap_or_default().floor() as i64,
        created_at: text("created_at"),
        updated_at: text("updated_at"),
        config: Value::Null,
        state: Value::Null,
        option_overrides,
        disabled_public_model_ids: disabled,
        proxy_fallback_list,
        model_prefix,
        hue,
        kind,
    };
    let Some(vendor) = vendors.find(&record.kind) else {
        record.config = config.ok_or("config must be a valid JSON value")?;
        record.state = state.unwrap_or_default();
        let manual_models = manual_models.map(|models| models_field(Some(&models), &record.kind));
        return Ok(ImportedUpstream {
            manual_models: manual_models.transpose().map_err(told)?,
            record,
        });
    };
    let validator = vendor.manual_models_validator();
    let manual_models = validator.map(|validate| validate(manual_models.as_ref()));
    let manual_models = manual_models.transpose().map_err(told)?;
    record.config = config.unwrap_or_default();
    record.state = vendor.normalize_import_state(state.as_ref()).map_err(told)?;
    record.config = vendor.normalize_import_config(&record).map_err(told)?;
    if let Some(models) = &manual_models {
        vendor.check_manual_models(&record.config, models).map_err(told)?;
    }
    Ok(ImportedUpstream { record, manual_models })
}

fn site_settings(value: Option<Value>) -> Checked<SiteSettings> {
    static SETTINGS: LazyLock<Schema> = LazyLock::new(|| {
        let tidy = |value: Option<Value>| {
            let text = value.as_ref().and_then(Value::as_str).map(trim).unwrap_or_default();
            Ok(Some(if text.is_empty() { Value::Null } else { text.into() }))
        };
        let days = || {
            number()
                .int()
                .at_least(1.0)
                .at_most(REQUEST_LOG_RETENTION_MAX_DAYS as f64)
        };
        let request_logs = strict_object(vec![
            ("enabled", boolean()),
            ("retentionDays", days().nullable()),
            ("recordIp", boolean()),
            ("userMaxRangeDays", days()),
            ("userExportEnabled", boolean()),
        ]);
        let request_logs = request_logs.optional().transform(|value| match value {
            None => serde_json::to_value(RequestLogSettings::default())
                .map(Some)
                .map_err(told),
            value => Ok(value),
        });
        strict_object(vec![
            ("siteName", string().max_length(64).nullable().transform(tidy)),
            ("announcement", string().max_length(4000).nullish().transform(tidy)),
            ("requestLogs", request_logs),
        ])
    });
    read(&SETTINGS, value)
}

// --- Collections ---

struct Collections(Map<String, Value>);

impl Collections {
    /// `parseCollection`: every record of `label` by `read`, which also gets
    /// the records before it into account.
    fn each<T>(&mut self, label: &str, mut read: impl FnMut(Value) -> Checked<T>) -> Checked<Vec<T>> {
        let Some(Value::Array(items)) = self.0.shift_remove(label) else {
            return Err(format!("invalid {label}: {label} must be an array"));
        };
        let items = items.into_iter().enumerate();
        items
            .map(|(index, item)| read(item).map_err(|error| format!("invalid {label} at index {index}: {error}")))
            .collect()
    }

    /// Likewise of one that older backups do not have.
    fn each_if_any<T>(&mut self, label: &str, read: impl FnMut(Value) -> Checked<T>) -> Checked<Vec<T>> {
        match self.0.contains_key(label) {
            true => self.each(label, read),
            false => Ok(Vec::new()),
        }
    }
}

/// The field of a record that is checked before the others.
fn field(schema: &Schema, record: &Value, name: &str) -> Checked<Value> {
    match record {
        Value::Object(fields) => parse(schema, fields.get(name).cloned()),
        _ => Err(NOT_A_RECORD.to_owned()),
    }
}

/// `prior.some(…)`: remembers `key`, or says that it was there.
fn once<K: Hash + Eq>(seen: &mut HashSet<K>, key: K, otherwise: impl FnOnce() -> String) -> Checked<()> {
    match seen.insert(key) {
        true => Ok(()),
        false => Err(otherwise()),
    }
}

/// The user that a record belongs to, who must be in the backup too.
fn owner(users: &HashSet<i64>, record: &Value) -> Checked<i64> {
    known_user(users, user_id(record)?)
}

fn user_id(record: &Value) -> Checked<i64> {
    Ok(field(&USER_ID, record, "userId")?.as_i64().unwrap_or_default())
}

fn known_user(users: &HashSet<i64>, id: i64) -> Checked<i64> {
    match users.contains(&id) {
        true => Ok(id),
        false => Err(format!("user {id} does not match any user in the payload")),
    }
}

/// Refuses two records with one id.
fn unique_ids<'i>(label: &str, what: &str, ids: impl Iterator<Item = &'i str>) -> Checked<()> {
    let mut seen = HashMap::new();
    for (index, id) in ids.enumerate() {
        if let Some(prior) = seen.insert(id, index) {
            return Err(format!(
                "invalid {label}: duplicate {what} id {id} at indexes {prior} and {index}"
            ));
        }
    }
    Ok(())
}

/// `parseImportData`.
pub fn parse_import_data(value: Option<Value>, vendors: &UpstreamControlPlanes) -> Checked<ImportData> {
    let Some(Value::Object(data)) = value else {
        return Err("data is required".to_owned());
    };
    let mut data = Collections(data);

    let api_keys: Vec<ApiKey> = data.each("apiKeys", |record| read(&API_KEY, Some(record)))?;

    static ID: LazyLock<Schema> = LazyLock::new(|| positive!("id"));
    let mut ids = HashSet::new();
    let users: Vec<User> = data.each("users", |record| {
        let id = field(&ID, &record, "id")?.as_i64();
        once(&mut ids, id, || format!("duplicate user id {}", id.unwrap_or_default()))?;
        read(&USER, Some(record))
    })?;
    let user_ids: HashSet<i64> = users.iter().map(|user| user.id).collect();
    if !user_ids.contains(&SEED_ADMIN_USER_ID) {
        return Err("invalid users: payload must include user 1 (the primary administrator)".to_owned());
    }

    let mut accounts = HashSet::new();
    let oauth_identities = data.each_if_any("oauthIdentities", |record| {
        static PROVIDER: LazyLock<Schema> = LazyLock::new(|| text!("provider"));
        static ACCOUNT: LazyLock<Schema> = LazyLock::new(|| text!("providerUserId"));
        let user = user_id(&record)?;
        let provider = field(&PROVIDER, &record, "provider")?;
        let account = field(&ACCOUNT, &record, "providerUserId")?;
        known_user(&user_ids, user)?;
        let name = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let (provider, account) = (name(&provider), name(&account));
        let key = (provider.clone(), account.clone());
        once(&mut accounts, key, || {
            format!("duplicate identity {provider}:{account}")
        })?;
        read(&OAUTH_IDENTITY, Some(record))
    })?;

    let mut owners = HashSet::new();
    let user_totp = data.each_if_any("userTotp", |record| {
        let user = owner(&user_ids, &record)?;
        once(&mut owners, user, || format!("duplicate userTotp for user {user}"))?;
        read(&USER_TOTP, Some(record))
    })?;
    let user_recovery_codes = data.each_if_any("userRecoveryCodes", |record| {
        owner(&user_ids, &record)?;
        read(&USER_RECOVERY_CODE, Some(record))
    })?;
    let mut credentials = HashSet::new();
    let user_passkeys = data.each_if_any("userPasskeys", |record| {
        static CREDENTIAL: LazyLock<Schema> = LazyLock::new(|| text!("credentialId"));
        let user = user_id(&record)?;
        let credential = field(&CREDENTIAL, &record, "credentialId")?;
        known_user(&user_ids, user)?;
        let credential = credential.as_str().unwrap_or_default();
        once(&mut credentials, credential.to_owned(), || {
            format!("duplicate passkey credentialId {credential}")
        })?;
        read(&USER_PASSKEY, Some(record))
    })?;
    let mut owners = HashSet::new();
    let user_preferences = data.each_if_any("userPreferences", |record| {
        let user = owner(&user_ids, &record)?;
        once(&mut owners, user, || format!("duplicate preferences for user {user}"))?;
        read(&USER_PREFERENCES, Some(record))
    })?;

    let mut ids = HashSet::new();
    let groups: Vec<GroupWithMembers> = data.each("groups", |record| {
        let id = field(&ID, &record, "id")?.as_i64();
        once(&mut ids, id, || {
            format!("duplicate group id {}", id.unwrap_or_default())
        })?;
        read(&GROUP, Some(record))
    })?;
    for (index, group) in groups.iter().enumerate() {
        if let Some(user) = group.member_ids.iter().find(|user| !user_ids.contains(user)) {
            return Err(format!(
                "invalid groups at index {index}: member user {user} does not match any user in the payload"
            ));
        }
    }
    let group_ids: HashSet<i64> = groups.iter().map(|group| group.group.id).collect();

    let known_group = |id: i64| match group_ids.contains(&id) {
        true => Ok(id),
        false => Err(format!("group {id} does not match any group in the payload")),
    };
    let mut sponsors = HashMap::new();
    let sponsorships: Vec<Sponsorship> = data.each_if_any("sponsorships", |record| {
        let sponsorship: Sponsorship = serde_json::from_value(record).map_err(told)?;
        let (user, sponsor) = (sponsorship.user_id, sponsorship.sponsor_id);
        known_user(&user_ids, user)?;
        known_user(&user_ids, sponsor)?;
        match sponsors.insert(user, sponsor) {
            None => Ok(sponsorship),
            Some(_) => Err(format!("duplicate sponsorship of user {user}")),
        }
    })?;
    for &user in sponsors.keys() {
        let line = std::iter::successors(sponsors.get(&user), |id| sponsors.get(*id));
        if line.take(sponsors.len()).any(|id| *id == user) {
            return Err(format!("invalid sponsorships: user {user} is under itself"));
        }
    }
    let group_owners = data.each_if_any("groupOwners", |record| {
        let owner: GroupOwner = serde_json::from_value(record).map_err(told)?;
        known_group(owner.group_id)?;
        known_user(&user_ids, owner.owner_id)?;
        Ok(owner)
    })?;
    let invitation_grants = data.each_if_any("invitationGrants", |record| {
        let grant: InvitationGrant = serde_json::from_value(record).map_err(told)?;
        match grant.principal {
            AccessPrincipal::User { id } => known_user(&user_ids, id)?,
            AccessPrincipal::Group { id } => known_group(id)?,
        };
        Ok(grant)
    })?;

    let mut names = HashSet::new();
    let upstream_groups: Vec<UpstreamGroupWithMembers> = data.each_if_any("upstreamGroups", |record| {
        let group: UpstreamGroupWithMembers = serde_json::from_value(record).map_err(told)?;
        let name = group.group.name.to_ascii_lowercase();
        once(&mut names, name, || format!("duplicate name {}", group.group.name))?;
        Ok(group)
    })?;
    unique_ids(
        "upstreamGroups",
        "upstream group",
        upstream_groups.iter().map(|group| &*group.group.id),
    )?;

    let access_records: Vec<AccessRecordInput> =
        data.each("accessRecords", |record| read(&ACCESS_RECORD, Some(record)))?;
    for (index, record) in access_records.iter().enumerate() {
        let (kind, id) = (record.principal.kind(), record.principal.id());
        let known = if kind == "user" { &user_ids } else { &group_ids };
        if !known.contains(&id) {
            return Err(format!(
                "invalid accessRecords at index {index}: principal {kind} {id} does not match the payload"
            ));
        }
    }
    for (index, key) in api_keys.iter().enumerate() {
        if !user_ids.contains(&key.user_id) {
            return Err(format!(
                "invalid apiKeys at index {index}: user_id {} does not match any user in the payload",
                key.user_id
            ));
        }
    }

    let key_ids: HashSet<&str> = api_keys.iter().map(|key| &*key.id).collect();
    let mut scopes = HashSet::new();
    let client_settings = data.each_if_any("clientSettings", |record| {
        let record: ClientSettingsRecord = read(&CLIENT_SETTINGS, Some(record))?;
        let (scope, id) = (record.scope, &*record.scope_id);
        match scope {
            ClientSettingsOverrideScope::User if !user_ids.contains(&(to_number(id) as i64)) => {
                return Err(format!("user {id} does not match any user in the payload"));
            }
            ClientSettingsOverrideScope::Key if !key_ids.contains(id) => {
                return Err(format!("api key {id} does not match any api key in the payload"));
            }
            _ => {}
        }
        let scope = scope.as_str();
        once(&mut scopes, (scope, id.to_owned()), || {
            format!("duplicate clientSettings for {scope}:{id}")
        })?;
        Ok(record)
    })?;

    let usage = data.each("usage", usage)?;
    let upstreams = data.each("upstreams", |record| upstream(vendors, record))?;
    unique_ids(
        "upstreams",
        "upstream",
        upstreams.iter().map(|upstream| &*upstream.record.id),
    )?;
    let proxies = data.each_if_any("proxies", proxy)?;
    unique_ids("proxies", "proxy", proxies.iter().map(|proxy| &*proxy.id))?;
    let search_usage = data.each("searchUsage", search_usage)?;
    let upstream_metrics = data.each("upstreamMetrics", upstream_metric)?;

    let Collections(mut data) = data;
    let search_config = data.shift_remove("searchConfig").unwrap_or_default();
    let search_config =
        parse_web_search_config(&search_config).map_err(|error| format!("invalid searchConfig: {error}"))?;
    let site_settings = site_settings(data.shift_remove("siteSettings"));
    let site_settings = site_settings.map_err(|error| format!("invalid siteSettings: {error}"))?;
    let performance = match data.get("performanceIncluded").and_then(Value::as_bool) {
        None => return Err("performanceIncluded must be a boolean".to_owned()),
        Some(false) if data.contains_key("performance") => {
            return Err("performance must be omitted unless performanceIncluded is true".to_owned());
        }
        Some(false) => None,
        Some(true) if !data.get("performance").is_some_and(Value::is_array) => {
            return Err("invalid performance: performance must be an array when included".to_owned());
        }
        Some(true) => {
            let records = Collections(data).each("performance", performance);
            Some(records.map_err(|error| {
                error.replacen(
                    "invalid performance at index ",
                    "invalid performance record at index ",
                    1,
                )
            })?)
        }
    };
    Ok(ImportData {
        users,
        oauth_identities,
        user_totp,
        user_recovery_codes,
        user_passkeys,
        user_preferences,
        groups,
        access_records,
        upstream_groups,
        sponsorships,
        group_owners,
        invitation_grants,
        api_keys,
        upstreams,
        proxies,
        usage,
        search_usage,
        upstream_metrics,
        performance,
        search_config,
        site_settings,
        client_settings,
    })
}
