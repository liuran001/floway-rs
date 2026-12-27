//! Replays what the TypeScript control plane's zod schemas make of values
//! (`scripts/golden/control-schemas.mts`).

use floway_gateway_control_plane::schemas::*;
use floway_schema::Schema;
use floway_upstream_control_plane::schemas::{oauth_authorize_url_body, record_only_body};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Vector {
    schema: String,
    value: Value,
    parsed: Option<Value>,
    error: Option<String>,
}

fn schema(name: &str) -> Schema {
    match name {
        "authLoginBody" => auth_login_body(),
        "authLoginTwoFactorBody" => auth_login_two_factor_body(),
        "passkeyAuthOptionsBody" => passkey_auth_options_body(),
        "passkeyAuthVerifyBody" => passkey_auth_verify_body(),
        "passkeyRegisterVerifyBody" => passkey_register_verify_body(),
        "totpEnableBody" => totp_enable_body(),
        "totpDisableBody" => totp_disable_body(),
        "createUserBody" => create_user_body(),
        "updateUserBody" => update_user_body(),
        "createGroupBody" => create_group_body(),
        "updateGroupBody" => update_group_body(),
        "accessRecordBody" => access_record_body(),
        "resolveAccessBody" => resolve_access_body(),
        "reorderAccessRecordsBody" => reorder_access_records_body(),
        "reorderUpstreamsBody" => reorder_upstreams_body(),
        "changeOwnPasswordBody" => change_own_password_body(),
        "updateOwnPreferencesBody" => update_own_preferences_body(),
        "clientSettingsOverridesBody" => client_settings_overrides_body(),
        "createKeyBody" => create_key_body(),
        "updateKeyBody" => update_key_body(),
        "rotateKeyBody" => rotate_key_body(),
        "updateUpstreamBody" => update_upstream_body(),
        "createProxyBody" => create_proxy_body(),
        "updateProxyBody" => update_proxy_body(),
        "testProxyBody" => test_proxy_body(),
        "resetBackoffBody" => reset_backoff_body(),
        "proxyOptionsQuery" => proxy_options_query(),
        "upstreamOptionsQuery" => upstream_options_query(),
        "webSearchConfigSchema" => web_search_config(),
        "createAliasBody" => alias_body(),
        "siteSettingsBody" => site_settings_body(),
        "requestLogSettingsBody" => request_log_settings_body(),
        "requestLogsCleanupBody" => request_logs_cleanup_body(),
        "importBody" => import_body(),
        "recordOnlyBody" => record_only_body(),
        "oauthAuthorizeUrlBody" => oauth_authorize_url_body(),
        "requestLogsListQuery" => request_logs_list_query(),
        "exportQuery" => export_query(),
        "tokenUsageQuery" => token_usage_query(),
        "webSearchUsageQuery" => web_search_usage_query(),
        "modelsQuery" => models_query(),
        "tokenUsageOverviewQuery" => token_usage_overview_query(),
        "performanceQuery" => performance_query(),
        "upstreamMetricsQuery" => upstream_metrics_query(),
        _ => panic!("unknown schema {name}"),
    }
}

/// The engines word a broken pattern differently.
fn unworded(message: &str) -> &str {
    match message.starts_with("Invalid regular expression") {
        true => "Invalid regular expression",
        false => message,
    }
}

fn replay(vectors: &str) {
    let vectors: Vec<Vector> = serde_json::from_str(vectors).expect("the vectors are readable");
    assert!(!vectors.is_empty());
    let mut differences = Vec::new();
    for vector in vectors {
        let value = floway_json::parse_as_js(&vector.value.to_string()).expect("a value is JSON");
        let given = value.to_string();
        let expected = match (&vector.parsed, &vector.error) {
            (_, Some(error)) => format!("error: {}", unworded(error)),
            (parsed, None) => parsed.as_ref().map(Value::to_string).unwrap_or_default(),
        };
        let actual = match schema(&vector.schema).parse(Some(value)) {
            Ok(parsed) => parsed.map(|parsed| parsed.to_string()).unwrap_or_default(),
            // Rules about groups of upstreams are of this server only.
            Err(issue) => {
                format!("error: {}", unworded(&issue.message)).replace("'upstreamGroup' | 'upstreamGroupModel' | ", "")
            }
        };
        if actual != expected {
            differences.push(format!("{} {given}\n  - {expected}\n  + {actual}", vector.schema));
        }
    }
    assert!(
        differences.is_empty(),
        "{} differences\n{}",
        differences.len(),
        differences[..differences.len().min(40)].join("\n")
    );
}

#[test]
fn values_are_shaped_and_refused_alike() {
    replay(include_str!("schemas.generated.json"));
}

/// Vectors of another seed or size, for a check by hand.
#[test]
fn values_of_a_given_file_are_shaped_alike() {
    if let Ok(file) = std::env::var("FLOWAY_CONTROL_SCHEMA_VECTORS") {
        replay(&std::fs::read_to_string(file).expect("the vectors are readable"));
    }
}
