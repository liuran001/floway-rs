//! Port of `gateway/control-plane/src/schemas.ts`: the bodies and query
//! strings of the control-plane routes. A vendor's configuration is checked by
//! that vendor's validator, a proxy URL by the parser of proxy URLs.

use std::collections::HashSet;

use floway_gateway_access_control::schemas::{
    access_principal, access_record_input, access_scope, access_target_scope, access_values,
};
use floway_gateway_access_control::{
    AccessPrincipal, AccessRecordInput, access_scope_key, validate_access_record_input,
};
use floway_gateway_contracts::api_key::{CUSTOM_API_KEY_MAX_LENGTH, KEY_SOURCES};
use floway_gateway_contracts::client_settings::{
    ANTHROPIC_MESSAGES_CACHE_TTL_VALUES, ClientSettingsOverrides, OPENAI_RESPONSES_RETENTION_MAX_SECONDS,
    OPENAI_RESPONSES_RETENTION_MIN_SECONDS, OPENAI_RESPONSES_RETENTION_STEP_SECONDS, STREAM_ITEM_SERIALIZATION_VALUES,
    STREAMING_HTTP_PROTOCOLS, is_valid_codex_auto_approval_pattern, normalize_client_settings_overrides,
};
use floway_gateway_contracts::metrics::is_metrics_bucket_granularity;
use floway_gateway_contracts::preferences::{LEADERBOARD_NAME_MAX_LENGTH, QUOTA_DISPLAYS, SUPPORTED_LANGUAGES};
use floway_gateway_contracts::request_log::{
    REQUEST_LOG_OPERATIONS, REQUEST_LOG_OUTCOMES, REQUEST_LOG_RETENTION_MAX_DAYS,
};
use floway_gateway_contracts::retention::RETENTION_MAX_SECONDS;
use floway_gateway_repo::invitation_codes::AccessRule;
use floway_json::string::trim;
use floway_json::{js_number, to_number};
use floway_schema::{
    Schema, Shape, all_different, array, boolean, custom, literal_number, never, number, object, one_of, record,
    strict_object, string, tagged_union, union, unknown,
};
use floway_upstream_control_plane::schemas::{
    disabled_public_model_ids, generation, limits, model_kind, model_prefix, option_overrides, proxy_fallback_list,
    upstream_hue, upstream_model,
};
use serde::Deserialize;
use serde_json::Value;

// --- auth ---

/// Bounds the work a password can cause before it is hashed.
fn password() -> Schema {
    string().min_length(1).max_length(1024)
}

/// Both fields may be empty: the blank-username login carries the admin key.
pub fn auth_login_body() -> Schema {
    object(vec![
        (
            "username",
            string().regex_or(
                r"^[a-zA-Z0-9_.\-]{0,64}$",
                "username must be 0-64 chars of [A-Za-z0-9_.-] (empty for ADMIN_KEY login)",
            ),
        ),
        ("password", string().max_length(1024)),
    ])
}

pub fn auth_login_two_factor_body() -> Schema {
    object(vec![
        ("challengeToken", string().min_length(1).max_length(512)),
        ("code", string().min_length(1).max_length(128)),
    ])
}

const INVITATION_CODE_PATTERN: &str = r"^[a-zA-Z0-9_\-]{6,64}$";

/// Ten years.
const INVITATION_CODE_MAX_SECONDS: f64 = 315_360_000.0;

fn typed_invitation_code() -> Schema {
    string().trim().min_length(1).max_length(64)
}

pub fn auth_register_body() -> Schema {
    object(vec![
        ("username", username()),
        ("password", password()),
        ("invitationCode", typed_invitation_code().optional()),
    ])
}

/// From someone who has signed in by OAuth and has no account yet. Without a
/// code where none is needed.
pub fn auth_register_oauth_body() -> Schema {
    object(vec![
        ("challengeToken", string().min_length(1).max_length(512)),
        ("invitationCode", typed_invitation_code().optional()),
    ])
}

/// From someone who has signed in to a disabled account.
pub fn auth_invited_body() -> Schema {
    object(vec![
        ("challengeToken", string().min_length(1).max_length(512)),
        ("invitationCode", typed_invitation_code()),
    ])
}

pub fn registration_settings_body() -> Schema {
    object(vec![("enabled", boolean()), ("invitationRequired", boolean())])
}

/// What an account that registers starts with. The rules are those of an
/// account, with the same checks.
fn new_account_access() -> Schema {
    let rule = strict_object(vec![("scope", access_scope()), ("values", access_values())]).check(|rule| {
        let rule = AccessRule::deserialize(rule).map_err(|error| error.to_string());
        let checked = rule.and_then(|rule| {
            let input = AccessRecordInput {
                principal: AccessPrincipal::User { id: 1 },
                scope: rule.scope,
                sort_order: 0,
                values: rule.values,
            };
            validate_access_record_input(&input).map_err(|error| error.0)
        });
        checked.err()
    });
    let rules = array(rule).check(|rules| {
        let rules = Vec::<AccessRule>::deserialize(rules).ok()?;
        let mut scopes = HashSet::new();
        let has_repeat = !rules.iter().all(|rule| scopes.insert(access_scope_key(&rule.scope)));
        has_repeat.then(|| "rules contains more than one rule for a scope".to_owned())
    });
    let group_ids = array(positive_integer()).refine(all_different, "groupIds contains duplicates");
    strict_object(vec![("groupIds", group_ids), ("rules", rules)]).nullable()
}

pub fn open_access_body() -> Schema {
    object(vec![("access", new_account_access())])
}

fn invitation_code_note() -> Schema {
    string().trim().max_length(200)
}

fn invitation_code_max_uses() -> Schema {
    positive_integer().at_most(1_000_000.0).nullable()
}

fn invitation_code_validity() -> Schema {
    positive_integer().at_most(INVITATION_CODE_MAX_SECONDS).nullable()
}

pub fn create_invitation_code_body() -> Schema {
    let code = string()
        .trim()
        .regex_or(INVITATION_CODE_PATTERN, "code must be 6-64 chars of [A-Za-z0-9_-]");
    object(vec![
        ("code", code.optional()),
        ("maxUses", invitation_code_max_uses()),
        ("validForSeconds", invitation_code_validity()),
        ("allowsRegistration", boolean().optional()),
        ("allowsReactivation", boolean()),
        ("access", new_account_access().optional()),
        ("note", invitation_code_note().optional()),
    ])
}

pub fn update_invitation_code_body() -> Schema {
    object(vec![
        ("maxUses", invitation_code_max_uses().optional()),
        ("validForSeconds", invitation_code_validity().optional()),
        ("allowsRegistration", boolean().optional()),
        ("allowsReactivation", boolean().optional()),
        ("access", new_account_access().optional()),
        ("note", invitation_code_note().optional()),
    ])
}

pub fn passkey_auth_options_body() -> Schema {
    object(vec![("username", string().max_length(64).optional())])
}

pub fn passkey_auth_verify_body() -> Schema {
    object(vec![
        ("challengeKey", string().min_length(1).max_length(512)),
        ("response", unknown()),
    ])
}

fn short_name() -> Schema {
    string().trim().min_length(1).max_length(64)
}

pub fn passkey_register_verify_body() -> Schema {
    object(vec![
        ("challengeKey", string().min_length(1).max_length(512)),
        ("response", unknown()),
        ("name", short_name().optional()),
    ])
}

pub fn totp_enable_body() -> Schema {
    object(vec![("code", string().min_length(1).max_length(32))])
}

fn gives_any(body: &Value, fields: &[&str]) -> bool {
    fields.iter().any(|field| body.get(field).is_some())
}

pub fn totp_disable_body() -> Schema {
    object(vec![
        ("code", string().min_length(1).max_length(128).optional()),
        ("password", password().optional()),
    ])
    .refine(
        |body| gives_any(body, &["code", "password"]),
        "Provide a TOTP/recovery code or your password.",
    )
}

// --- users ---

pub const USERNAME_PATTERN: &str = r"^[a-zA-Z0-9_.\-]{1,64}$";

fn username() -> Schema {
    string().regex_or(USERNAME_PATTERN, "username must be 1-64 chars of [A-Za-z0-9_.-]")
}

fn positive_integer() -> Schema {
    number().int().positive()
}

pub fn create_user_body() -> Schema {
    object(vec![
        ("username", username()),
        ("password", password()),
        ("isAdmin", boolean().optional()),
        ("enabled", boolean().optional()),
        ("groupIds", array(positive_integer()).optional()),
    ])
}

pub fn update_user_body() -> Schema {
    object(vec![
        ("username", username().optional()),
        ("password", password().optional()),
        ("isAdmin", boolean().optional()),
        ("enabled", boolean().optional()),
        ("groupIds", array(positive_integer()).optional()),
    ])
}

fn group_member_ids() -> Schema {
    array(positive_integer()).refine(all_different, "memberIds contains duplicates")
}

fn group_hue() -> Schema {
    number().int().at_least(0.0).at_most(359.0)
}

pub fn create_group_body() -> Schema {
    object(vec![
        ("name", short_name()),
        ("hue", group_hue()),
        ("memberIds", group_member_ids().optional()),
    ])
}

pub fn update_group_body() -> Schema {
    object(vec![
        ("name", short_name().optional()),
        ("hue", group_hue().optional()),
        ("memberIds", group_member_ids().optional()),
    ])
    .refine(
        |body| gives_any(body, &["name", "hue", "memberIds"]),
        "Provide a name, hue, or memberIds to update.",
    )
}

/// Which models someone may use, by their ids in requests.
fn model_limit() -> Schema {
    let models = array(string().min_length(1).max_length(256)).max_length(5000);
    object(vec![("mode", one_of(&["only", "except"])), ("models", models)]).nullable()
}

pub fn move_user_body() -> Schema {
    object(vec![("sponsorId", positive_integer().nullable())])
}

pub fn invitation_grant_body() -> Schema {
    let limit = |least: f64| number().int().at_least(least).at_most(1_000_000.0).nullable();
    object(vec![
        ("allowed", boolean()),
        ("maxCodes", limit(0.0)),
        ("maxUses", limit(1.0)),
        ("maxMembers", limit(0.0)),
        ("passesOn", boolean().optional()),
    ])
}

pub fn update_team_member_body() -> Schema {
    let group_ids = array(positive_integer()).refine(all_different, "groupIds contains duplicates");
    object(vec![
        ("groupIds", group_ids.optional()),
        ("enabled", boolean().optional()),
        ("limit", model_limit().optional()),
    ])
}

pub fn create_team_group_body() -> Schema {
    object(vec![
        ("name", short_name()),
        ("hue", group_hue()),
        ("limit", model_limit().optional()),
    ])
}

pub fn update_team_group_body() -> Schema {
    object(vec![
        ("name", short_name().optional()),
        ("hue", group_hue().optional()),
        ("limit", model_limit().optional()),
    ])
}

pub fn create_team_code_body() -> Schema {
    object(vec![
        ("maxUses", invitation_code_max_uses()),
        ("validForSeconds", invitation_code_validity()),
        ("groupId", positive_integer().nullable().optional()),
        ("note", invitation_code_note().optional()),
    ])
}

pub fn update_team_code_body() -> Schema {
    object(vec![
        ("maxUses", invitation_code_max_uses().optional()),
        ("validForSeconds", invitation_code_validity().optional()),
        ("groupId", positive_integer().nullable().optional()),
        ("note", invitation_code_note().optional()),
    ])
}

const SHARED_SECTIONS: [&str; 5] = ["config", "models", "prefix", "options", "proxies"];

fn shared_sections() -> Schema {
    array(one_of(&SHARED_SECTIONS)).refine(all_different, "contains duplicates")
}

fn group_routing() -> Schema {
    one_of(&["ordered", "random"])
}

fn upstream_group_members() -> Schema {
    let member = object(vec![
        ("upstreamId", string().min_length(1)),
        ("ownSections", shared_sections().optional()),
    ]);
    array(member).refine(
        |members| {
            let mut seen = HashSet::new();
            let mut members = members.as_array().into_iter().flatten();
            members.all(|member| seen.insert(member["upstreamId"].as_str()))
        },
        "members contains duplicates",
    )
}

pub fn create_upstream_group_body() -> Schema {
    object(vec![
        ("name", short_name()),
        ("hue", group_hue()),
        ("members", upstream_group_members().optional()),
        ("sections", shared_sections().optional()),
        ("routing", group_routing().optional()),
        ("sourceUpstreamId", string().min_length(1).optional()),
    ])
}

pub fn update_upstream_group_body() -> Schema {
    object(vec![
        ("name", short_name().optional()),
        ("hue", group_hue().optional()),
        ("members", upstream_group_members().optional()),
        ("sections", shared_sections().optional()),
        ("routing", group_routing().optional()),
        ("sourceUpstreamId", string().min_length(1).optional()),
    ])
}

pub fn access_record_body() -> Schema {
    access_record_input()
}

pub fn resolve_access_body() -> Schema {
    strict_object(vec![
        ("principal", access_principal()),
        ("scope", access_target_scope()),
        ("excludeRecordId", positive_integer().optional()),
    ])
}

/// Whether `ids` is another order (or the same) of `expectedIds`, neither
/// naming an id twice.
fn is_reordering(body: &Value) -> bool {
    let (expected, ids) = (&body["expectedIds"], &body["ids"]);
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let (expected_ids, ids_given) = (list(expected), list(ids));
    all_different(expected)
        && all_different(ids)
        && expected_ids.len() == ids_given.len()
        && ids_given.iter().all(|id| expected_ids.contains(id))
}

pub fn reorder_access_records_body() -> Schema {
    strict_object(vec![
        ("expectedIds", array(positive_integer()).min_length(2)),
        ("ids", array(positive_integer()).min_length(2)),
    ])
    .refine(is_reordering, "Reordering must preserve exactly the same rule IDs.")
}

pub fn change_own_password_body() -> Schema {
    object(vec![("currentPassword", password()), ("newPassword", password())])
}

pub fn update_own_preferences_body() -> Schema {
    object(vec![
        ("quotaDisplay", one_of(&QUOTA_DISPLAYS).optional()),
        ("language", one_of(&SUPPORTED_LANGUAGES).nullable().optional()),
        ("uiTextEditor", boolean().optional()),
        ("mergeModelVariants", boolean().optional()),
        ("foldSmallSeries", boolean().optional()),
    ])
    .refine(
        |body| body.as_object().is_some_and(|body| !body.is_empty()),
        "Provide at least one preference",
    )
}

// --- api keys ---

/// Null turns the dumps off; a positive number is how long each is kept.
fn dump_retention_seconds() -> Schema {
    number()
        .int()
        .positive()
        .at_most(RETENTION_MAX_SECONDS as f64)
        .nullable()
}

fn openai_responses_retention_seconds() -> Schema {
    union(vec![
        literal_number(0.0),
        number()
            .int()
            .at_least(OPENAI_RESPONSES_RETENTION_MIN_SECONDS as f64)
            .at_most(OPENAI_RESPONSES_RETENTION_MAX_SECONDS as f64)
            .multiple_of(OPENAI_RESPONSES_RETENTION_STEP_SECONDS as f64),
    ])
}

/// Where the raw key of a create or rotate comes from; not stored.
fn key_source_shape() -> Shape {
    vec![
        ("key_source", one_of(&KEY_SOURCES).optional()),
        ("custom_key", string().max_length(CUSTOM_API_KEY_MAX_LENGTH).optional()),
    ]
}

fn api_key_upstream_ids() -> Schema {
    array(string().min_length(1))
        .refine(all_different, "upstream_ids contains duplicates")
        .nullable()
        .optional()
}

fn early_stream_response_override() -> Schema {
    let protocols = STREAMING_HTTP_PROTOCOLS
        .into_iter()
        .map(|protocol| (protocol, boolean().optional()))
        .collect();
    tagged_union(
        "mode",
        vec![
            (
                "all",
                strict_object(vec![("mode", one_of(&["all"])), ("value", boolean())]),
            ),
            (
                "per-protocol",
                strict_object(vec![
                    ("mode", one_of(&["per-protocol"])),
                    ("protocols", strict_object(protocols)),
                ]),
            ),
        ],
    )
}

pub fn client_settings_overrides_body() -> Schema {
    strict_object(vec![
        ("randomizeUpstreams", boolean().optional()),
        (
            "openaiResponsesRetentionSeconds",
            openai_responses_retention_seconds().optional(),
        ),
        ("earlyStreamResponse", early_stream_response_override().optional()),
        (
            "streamItemSerialization",
            one_of(&STREAM_ITEM_SERIALIZATION_VALUES).optional(),
        ),
        ("openaiResponsesPingKeepAlive", boolean().optional()),
        (
            "anthropicMessagesCacheTtl",
            one_of(&ANTHROPIC_MESSAGES_CACHE_TTL_VALUES).optional(),
        ),
        (
            "codexAutoApprovalModels",
            array(string().refine(
                |value| value.as_str().is_some_and(is_valid_codex_auto_approval_pattern),
                "Enter a non-empty regular expression.",
            ))
            .optional(),
        ),
    ])
    .transform(|value| {
        let overrides: ClientSettingsOverrides =
            serde_json::from_value(value.unwrap_or_default()).map_err(|error| error.to_string())?;
        serde_json::to_value(normalize_client_settings_overrides(&overrides))
            .map(Some)
            .map_err(|error| error.to_string())
    })
}

pub fn create_key_body() -> Schema {
    let mut shape = vec![
        ("name", string().min_length(1)),
        ("enabled", boolean().optional()),
        ("upstream_ids", api_key_upstream_ids()),
        ("dump_retention_seconds", dump_retention_seconds().optional()),
        ("client_settings", client_settings_overrides_body().optional()),
    ];
    shape.extend(key_source_shape());
    object(shape)
}

pub fn rotate_key_body() -> Schema {
    object(key_source_shape())
}

pub fn update_key_body() -> Schema {
    object(vec![
        ("name", string().min_length(1).optional()),
        ("enabled", boolean().optional()),
        ("upstream_ids", api_key_upstream_ids()),
        ("dump_retention_seconds", dump_retention_seconds().optional()),
        ("client_settings", client_settings_overrides_body().optional()),
    ])
}

// --- upstreams ---

/// The kind comes from the stored record; one in the body lets the handler
/// refuse a change of kind by name. `config` may be a part, which the vendor
/// merges into the stored one.
pub fn update_upstream_body() -> Schema {
    object(vec![
        (
            "kind",
            string()
                .regex_or(r"^[a-z0-9][a-z0-9-]*$", "Invalid upstream kind")
                .optional(),
        ),
        ("name", string().min_length(1).optional()),
        ("enabled", boolean().optional()),
        (
            "usage_refresh_interval_minutes",
            number().int().non_negative().optional(),
        ),
        (
            "sort_order",
            never()
                .error("Use the upstream reorder endpoint to change sort_order.")
                .optional(),
        ),
        ("option_overrides", option_overrides().optional()),
        ("disabled_public_model_ids", disabled_public_model_ids().optional()),
        ("proxy_fallback_list", proxy_fallback_list().optional()),
        ("model_prefix", model_prefix().optional()),
        ("hue", upstream_hue().optional()),
        ("config", record(unknown()).optional()),
        ("manual_models", array(upstream_model()).optional()),
    ])
}

pub fn reorder_upstreams_body() -> Schema {
    strict_object(vec![
        ("expectedIds", array(string().min_length(1)).min_length(2)),
        ("ids", array(string().min_length(1)).min_length(2)),
    ])
    .refine(
        |body| is_reordering(body) && body["ids"] != body["expectedIds"],
        "Reordering must change the order while preserving exactly the same upstream IDs.",
    )
}

// --- proxies ---

/// At most ten minutes: a longer dial would hold up the whole fallback list.
fn dial_timeout_seconds() -> Schema {
    number().int().at_least(1.0).at_most(600.0)
}

fn proxy_name() -> Schema {
    string().min_length(1).max_length(200)
}

pub fn try_model_body() -> Schema {
    object(vec![("model", string().min_length(1)), ("kind", model_kind())])
}

pub fn create_proxy_body() -> Schema {
    object(vec![
        ("name", proxy_name()),
        ("url", string().min_length(1)),
        ("dial_timeout_seconds", dial_timeout_seconds().nullable().optional()),
    ])
}

pub fn update_proxy_body() -> Schema {
    object(vec![
        ("name", proxy_name().optional()),
        ("url", string().min_length(1).optional()),
        ("dial_timeout_seconds", dial_timeout_seconds().nullable().optional()),
    ])
}

pub fn test_proxy_body() -> Schema {
    object(vec![
        ("url", string().min_length(1)),
        ("dial_timeout_seconds", dial_timeout_seconds().nullable().optional()),
        ("anchor", one_of(&["ipify", "aws", "ident.me-v6"]).optional()),
    ])
}

/// Without `upstream_id` every backoff of the proxy is cleared.
pub fn reset_backoff_body() -> Schema {
    object(vec![("upstream_id", string().min_length(1).optional())])
}

pub fn proxy_options_query() -> Schema {
    object(vec![("upstream_id", string().min_length(1))])
}

pub fn upstream_options_query() -> Schema {
    object(vec![("view", one_of(&["key", "view", "all"]).optional())])
}

pub fn create_upstream_query() -> Schema {
    object(vec![("group", string().min_length(1).optional())])
}

// --- search config ---

pub fn web_search_config() -> Schema {
    let backend = || object(vec![("apiKey", string())]);
    object(vec![
        ("backend", one_of(&["disabled", "tavily", "microsoft-web-iq", "jina"])),
        ("tavily", backend()),
        ("microsoftWebIq", backend()),
        ("jina", backend()),
        (
            "passthroughOpenAiSearch",
            object(vec![
                ("enabled", boolean()),
                ("upstreamId", string()),
                ("model", string()),
            ]),
        ),
    ])
    .check(|config| {
        let passthrough = &config["passthroughOpenAiSearch"];
        let blank = |field: &str| passthrough[field].as_str().is_some_and(|text| trim(text).is_empty());
        let missing = match passthrough["enabled"] == true {
            false => return None,
            true if blank("upstreamId") => "Select an upstream",
            true if blank("model") => "Select a model",
            true => return None,
        };
        Some(missing.to_owned())
    })
}

// --- model aliases ---

/// A target's rules, which overlay the request's own values unchecked.
fn generation_alias_rules() -> Schema {
    let reasoning = strict_object(vec![
        ("effort", string().min_length(1).optional()),
        ("budget_tokens", number().int().non_negative().optional()),
        ("adaptive", boolean().optional()),
        ("summary", string().min_length(1).optional()),
    ])
    .refine(
        // Anthropic Messages has a budget only when thinking is not adaptive.
        |rules| !(rules["adaptive"] == true && rules.get("budget_tokens").is_some()),
        "reasoning.adaptive=true cannot be combined with reasoning.budget_tokens — adaptive mode auto-determines the budget",
    );
    strict_object(vec![
        ("reasoning", reasoning.optional()),
        ("verbosity", string().min_length(1).optional()),
        ("serviceTier", string().min_length(1).optional()),
    ])
}

/// `createAliasBody` and `updateAliasBody`.
pub fn alias_body() -> Schema {
    let rules_of_generation = generation_alias_rules();
    object(vec![
        ("name", string().min_length(1)),
        ("kind", model_kind()),
        ("selection", one_of(&["random", "first-available"])),
        ("display_name", string().min_length(1).nullable()),
        ("visible_in_models_list", boolean()),
        (
            "targets",
            array(object(vec![
                ("target_model_id", string().min_length(1)),
                ("rules", record(unknown())),
            ]))
            .min_length(1),
        ),
        (
            "announced_metadata",
            object(vec![
                ("limits", limits().optional()),
                ("generation", generation().optional()),
            ])
            .nullable(),
        ),
        ("sort_order", number().int().optional()),
    ])
    .check(move |alias| {
        let kind = alias["kind"].as_str().unwrap_or_default();
        for target in alias["targets"].as_array().into_iter().flatten() {
            let rules = &target["rules"];
            if kind == "generation" {
                if let Err(issue) = rules_of_generation.parse(Some(rules.clone())) {
                    return Some(issue.message);
                }
            } else if rules.as_object().is_some_and(|rules| !rules.is_empty()) {
                return Some(format!("rules must be empty for kind={kind}"));
            }
        }
        (kind != "generation" && alias["announced_metadata"].get("generation").is_some())
            .then(|| "announced_metadata.generation is only allowed for kind='generation' aliases".to_owned())
    })
}

// --- site settings ---

/// Trimmed, and null when nothing is left.
pub(crate) fn text_or_null(value: Option<Value>) -> Value {
    match value.as_ref().and_then(Value::as_str).map(trim) {
        None | Some("") => Value::Null,
        Some(text) => Value::from(text),
    }
}

/// A blank site name takes the override away; the default is the dashboard's.
/// An absent announcement leaves the stored one alone.
pub fn site_settings_body() -> Schema {
    object(vec![
        (
            "site_name",
            string()
                .check(|value| {
                    (floway_json::string::length(value.as_str()?) > 64)
                        .then(|| "site_name must be at most 64 characters".to_owned())
                })
                .nullish()
                .transform(|value| Ok(Some(text_or_null(value)))),
        ),
        (
            "announcement",
            string()
                .check(|value| {
                    (floway_json::string::length(value.as_str()?) > 4000)
                        .then(|| "announcement must be at most 4000 characters".to_owned())
                })
                .nullish()
                .transform(|value| Ok(value.map(|value| text_or_null(Some(value))))),
        ),
    ])
}

fn retention_days() -> Schema {
    number()
        .int()
        .at_least(1.0)
        .at_most(REQUEST_LOG_RETENTION_MAX_DAYS as f64)
}

pub fn request_log_settings_body() -> Schema {
    object(vec![
        ("enabled", boolean()),
        ("retention_days", retention_days().nullable()),
        ("record_ip", boolean()),
        ("user_max_range_days", retention_days()),
        ("user_export_enabled", boolean()),
    ])
}

/// `z.preprocess(Number, number)` of a query parameter; a blank one counts as
/// given without a value.
fn numeric_query(number: Schema) -> Schema {
    coerced_query(number, true)
}

fn coerced_query(number: Schema, without_blank: bool) -> Schema {
    unknown()
        .transform(move |value| {
            let text = match &value {
                Some(Value::String(text)) => text.as_str(),
                Some(_) => return Err("Invalid input: expected number, received NaN".to_owned()),
                None => "",
            };
            let refused = |received: &str| Err(format!("Invalid input: expected number, received {received}"));
            if text.is_empty() && without_blank {
                return refused("undefined");
            }
            match to_number(text) {
                number if number.is_nan() => refused("NaN"),
                number if number.is_infinite() && number > 0.0 => refused("Infinity"),
                number if number.is_infinite() => refused("-Infinity"),
                number => Ok(Some(js_number(number))),
            }
        })
        .pipe(number)
        .optional()
}

fn flag_query() -> Schema {
    one_of(&["true", "false"]).optional()
}

pub fn request_logs_list_query() -> Schema {
    object(vec![
        ("view", one_of(&["all", "self"]).optional()),
        ("start_ms", numeric_query(number().int().non_negative())),
        ("end_ms", numeric_query(number().int().non_negative())),
        ("user_id", numeric_query(positive_integer())),
        ("key_id", string().min_length(1).optional()),
        ("upstream_id", string().min_length(1).optional()),
        ("model", string().trim().max_length(200).optional()),
        ("operation", one_of(&REQUEST_LOG_OPERATIONS).optional()),
        ("outcome", one_of(&REQUEST_LOG_OUTCOMES).optional()),
        ("failures", flag_query()),
        ("q", string().trim().max_length(200).optional()),
        ("before", string().min_length(1).optional()),
        ("page", numeric_query(positive_integer())),
        ("limit", numeric_query(positive_integer().at_most(200.0))),
        ("include_facets", flag_query()),
    ])
}

pub fn dump_list_query() -> Schema {
    object(vec![
        ("limit", coerced_query(positive_integer().at_most(200.0), false)),
        ("before", string().min_length(1).optional()),
        ("q", string().trim().max_length(200).optional()),
        ("failures", flag_query()),
    ])
}

pub fn request_logs_cleanup_body() -> Schema {
    object(vec![
        ("before_ms", positive_integer()),
        ("limit", positive_integer().at_most(5000.0).optional()),
    ])
}

// --- data transfer ---

/// Raised whenever the export format changes.
pub const EXPORT_VERSION: u32 = 39;

pub fn import_body() -> Schema {
    object(vec![
        (
            "version",
            literal_number(f64::from(EXPORT_VERSION)).error(
                format!("version must be {EXPORT_VERSION} — older export formats are not supported; re-export from the current deployment"),
            ),
        ),
        (
            "mode",
            one_of(&["merge", "replace"]).error("mode must be 'merge' or 'replace'"),
        ),
        ("data", unknown().optional()),
    ])
}

pub fn export_query() -> Schema {
    object(vec![("include_performance", string().optional())])
}

// --- query strings of usage and performance ---

/// The handlers themselves say that `start` and `end` are missing.
fn usage_base_query() -> Shape {
    vec![
        ("start", string().optional()),
        ("end", string().optional()),
        ("key_id", string().optional()),
        ("include_key_metadata", string().optional()),
        ("include_user_metadata", string().optional()),
        (
            "view",
            one_of(&["all-by-user", "self-by-key"]).error("view must be 'all-by-user' or 'self-by-key'"),
        ),
    ]
}

pub fn token_usage_query() -> Schema {
    object(usage_base_query())
}

pub fn web_search_usage_query() -> Schema {
    let mut shape = usage_base_query();
    shape.push(("backend", string().optional()));
    object(shape)
}

/// `aliases=false` leaves the aliases out; `include_unlisted=true` adds what
/// can be asked for but is not listed.
pub fn models_query() -> Schema {
    object(vec![("aliases", flag_query()), ("include_unlisted", flag_query())])
}

pub fn model_availability_query() -> Schema {
    object(vec![("range", one_of(&["24h", "7d", "30d"]))])
}

pub fn leaderboard_query() -> Schema {
    object(vec![("range", one_of(&["24h", "7d", "30d", "all"]))])
}

/// Characters that take no room or turn the text around, by which one name
/// could pass for another.
fn is_unseen(char: char) -> bool {
    char.is_control()
        || matches!(char, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// The name to be shown, or null for an anonymous row.
pub fn leaderboard_membership_body() -> Schema {
    let name = string()
        .transform(|value| Ok(value.map(|value| Value::from(value.as_str().map_or("", trim)))))
        .refine(
            |name| {
                let name = name.as_str().unwrap_or_default();
                let length = name.encode_utf16().count();
                (1..=LEADERBOARD_NAME_MAX_LENGTH).contains(&length) && !name.contains(is_unseen)
            },
            "The name must have 1 to 32 visible characters.",
        );
    object(vec![("name", name.nullable())])
}

/// A filter given once or several times, as a list without blanks.
fn filter_values(item: Schema) -> Schema {
    union(vec![string(), array(string())])
        .transform(|value| {
            let values = match value {
                Some(Value::Array(values)) => values,
                other => other.into_iter().collect(),
            };
            let given = values.into_iter().filter(|value| value != "").collect();
            Ok(Some(Value::Array(given)))
        })
        .pipe(array(item))
        .optional()
}

fn filter_user_id() -> Schema {
    string().regex_or(r"^[1-9]\d*$", "filter_user_id must be a positive integer")
}

fn monitoring_overview_query(user_id: Schema) -> Shape {
    vec![
        ("start", string().optional()),
        ("end", string().optional()),
        (
            "bucket",
            custom(
                |value| value.as_str().is_some_and(is_metrics_bucket_granularity),
                "Invalid bucket granularity",
            )
            .optional(),
        ),
        ("timezone", string().optional()),
        ("timezone_offset_minutes", string().optional()),
        ("filter_model", filter_values(string())),
        ("filter_upstream", filter_values(string())),
        ("filter_user_id", filter_values(user_id)),
        ("filter_key_id", filter_values(string())),
    ]
}

pub fn token_usage_overview_query() -> Schema {
    // The synthetic user 0 stands for the records of deleted keys.
    let user_id = union(vec![one_of(&["0"]), filter_user_id()]);
    let mut shape = monitoring_overview_query(user_id);
    shape.extend([
        ("format", one_of(&["fixed-buckets"])),
        ("group_by", one_of(&["keyId", "userId", "model", "upstream"]).optional()),
        ("cursor", string().max_length(13).optional()),
    ]);
    object(shape)
}

pub fn performance_query() -> Schema {
    let dimension = || one_of(&["keyId", "userId", "model", "upstream", "operation", "runtimeLocation"]).optional();
    let mut shape = monitoring_overview_query(filter_user_id());
    shape.extend([
        ("group_by", dimension()),
        ("format", one_of(&["buckets"]).optional()),
        ("dimension", dimension()),
        ("cursor", string().max_length(13).optional()),
        ("filter_operation", filter_values(string())),
        ("filter_runtime_location", filter_values(string())),
    ]);
    object(shape)
}

pub fn upstream_metrics_query() -> Schema {
    let whole = |pattern: &'static str, number: Schema| {
        string()
            .regex(pattern)
            .transform(|value| {
                Ok(value
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(|text| js_number(to_number(text))))
            })
            .pipe(number)
    };
    object(vec![
        ("upstream_id", string().min_length(1)),
        ("start", whole(r"^-?\d+$", number().int())),
        ("end", whole(r"^-?\d+$", number().int())),
        ("step", whole(r"^\d+$", positive_integer())),
    ])
    .refine(
        |query| query["end"].as_i64() > query["start"].as_i64(),
        "Metrics interval end must be later than start",
    )
}
