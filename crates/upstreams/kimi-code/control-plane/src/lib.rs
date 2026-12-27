//! Port of Floway's `upstreams/kimi-code/control-plane`.

use anyhow::Result;
use floway_schema::{Shape, object, one_of, string};
use floway_upstream_control_plane::actions::{Action, ActionContext, ActionResult, DraftBody, refused};
use floway_upstream_control_plane::schemas::record_only_body;
use floway_upstream_control_plane::{Secrets, Serialized, UpstreamControlPlane, has_secret, picked};
use floway_upstream_kimi_code::{
    KIND, KimiCodeUpstreamState, ProbeKind, kimi_code_config, parse_kimi_code_upstream_config, refresh,
    state_survives_config_change,
};
use floway_upstream_shared::record::UpstreamRecord;
use futures_util::future::join;
use serde_json::{Map, Value, json};

pub struct KimiCodeControlPlane;

impl UpstreamControlPlane for KimiCodeControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("region", one_of(&["china", "overseas"])),
            ("apiKey", string().min_length(1)),
        ]);
        vec![("config", config)]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(kimi_code_config(record)?.to_config())
    }

    fn state_survives_config_change(&self, previous: &Value, next: &Value) -> Result<bool> {
        let next = parse_kimi_code_upstream_config(next)?;
        Ok(state_survives_config_change(previous, &next)?)
    }

    fn shared_config(&self, config: &Map<String, Value>) -> Option<Map<String, Value>> {
        Some(picked(config, &["region"]))
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = kimi_code_config(record)?;
        Ok(Serialized {
            config: match secrets {
                Secrets::Shown => config.to_config(),
                Secrets::Hidden => {
                    json!({ "region": config.region.as_str(), "apiKeySet": has_secret(&config.api_key) })
                }
            },
            state: match &record.state {
                Value::Null => Value::Null,
                state => KimiCodeUpstreamState::read(state)?.to_value(),
            },
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "region": "china", "apiKey": "" }),
            state: Value::Null,
        }
    }

    fn actions(&self) -> Vec<Action> {
        vec![Action::new("/usage", record_only_body(), usage)]
    }
}

/// Reads the usage and the account of the form's key. A reading of the saved
/// key is kept too.
async fn usage(context: ActionContext, DraftBody { record }: DraftBody) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, "Upstream is not a Kimi Code upstream"));
    }
    let config = parse_kimi_code_upstream_config(&record.config).map_err(|error| refused(400, error))?;
    let fetcher = context.fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id));
    let fetcher = fetcher.await.map_err(|error| refused(400, error))?;
    let probe = |kind| refresh(kind, &record.id, &config, &*fetcher, &*context.repo, None);
    let (usage, account) = join(probe(ProbeKind::Usage), probe(ProbeKind::Account)).await;
    let usage = usage.map_err(|error| refused(502, error))?;
    let account_error = account
        .as_ref()
        .err()
        .map(|error| error.to_string().replace(&config.api_key, "[redacted]"));
    Ok(json!({
        "observation": usage.to_value(),
        "account": account.ok().map(|account| account.to_value()),
        "accountError": account_error,
    }))
}
