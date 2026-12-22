//! What Floway keeps of a Kimi Code account. Port of
//! `upstreams/kimi-code/shared/src/state.ts`.

use floway_json::js_number;
use serde_json::{Map, Value, json};

use crate::usage::read_kimi_code_usage;
use crate::validation::{Checked, number, object, refuse, string, string_or_empty};

/// `KimiCodeProbeEntry`: how something was last asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub attempted_at: f64,
    /// The last success, whatever failed since.
    pub observation: Option<Observation>,
    /// The last failure, unless a success followed.
    pub error: Option<String>,
}

/// `KimiCodeObservation`.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub fetched_at: f64,
    pub data: Value,
}

/// `KimiCodeUpstreamState`. The usage is kept as Kimi told it, the account as
/// [`read_kimi_code_account`] makes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KimiCodeUpstreamState {
    pub usage_probe: Option<Probe>,
    pub account_probe: Option<Probe>,
}

enum Field {
    Required,
    /// Empty, or 0, if it is not stated: an empty nickname is an answer.
    Text,
    Number,
    OptionalText,
    OptionalNumber,
}

/// `KimiCodeAccount`: the fields of a profile, as the vendor's own client reads
/// them, by their names there and here. Besides the id they may all be missing.
/// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-userinfo.ts#L1-L26>
const ACCOUNT: [(&str, &str, Field); 14] = [
    ("user_id", "userId", Field::Required),
    ("global_id", "globalId", Field::OptionalText),
    ("nickname", "nickname", Field::Text),
    ("status", "status", Field::Text),
    ("region", "region", Field::Text),
    ("user_level", "userLevel", Field::Number),
    ("user_level_name", "userLevelName", Field::Text),
    ("domain", "domain", Field::Number),
    ("domain_name", "domainName", Field::Text),
    ("goods_version", "goodsVersion", Field::OptionalNumber),
    ("username", "username", Field::OptionalText),
    ("email", "email", Field::OptionalText),
    ("bio", "bio", Field::OptionalText),
    ("avatar", "avatar", Field::OptionalText),
];
const PHONE: &str = "Kimi Code account.phone";
/// The fields after the phone.
const ACCOUNT_TIMES: [(&str, &str, Field); 2] = [
    ("created_time", "createdTime", Field::OptionalText),
    ("last_login_time", "lastLoginTime", Field::OptionalText),
];

fn stated(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

fn read_field(value: Option<&Value>, field: &Field, path: &str, is_told: bool) -> Checked<Value> {
    // What Floway kept states every field.
    let is_absent = stated(value).is_none();
    Ok(match field {
        Field::Required => string(value, path)?.into(),
        Field::Text if is_absent && is_told => "".into(),
        Field::Text => string_or_empty(value, path)?.into(),
        Field::Number if is_absent && is_told => 0.into(),
        Field::Number => js_number(number(value, path)?),
        Field::OptionalText | Field::OptionalNumber if is_absent => Value::Null,
        Field::OptionalText => string_or_empty(value, path)?.into(),
        Field::OptionalNumber => js_number(number(value, path)?),
    })
}

/// Reads `fields` of a profile that Kimi told, or that Floway kept.
fn read_fields(
    body: &Map<String, Value>,
    fields: &[(&str, &str, Field)],
    is_told: bool,
    account: &mut Map<String, Value>,
) -> Checked<()> {
    for (told, kept, field) in fields {
        let (name, path) = if is_told {
            (told, format!("Kimi Code /me.{told}"))
        } else {
            (kept, format!("Kimi Code account.{kept}"))
        };
        account.insert((*kept).to_owned(), read_field(body.get(*name), field, &path, is_told)?);
    }
    Ok(())
}

/// `readKimiCodeAccount`.
/// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-userinfo.ts#L100-L128>
pub fn read_kimi_code_account(value: Option<&Value>) -> Checked<Value> {
    let body = object(value, "Kimi Code /me")?;
    let mut account = Map::new();
    read_fields(body, &ACCOUNT, true, &mut account)?;
    let phone = match stated(body.get("phone")) {
        None => Value::Null,
        phone => {
            let phone = object(phone, PHONE)?;
            let part = |name: &str| match stated(phone.get(name)) {
                None => Ok(""),
                part => string_or_empty(part, &format!("{PHONE}.{name}")),
            };
            let (country_code, number) = (part("country_code")?, part("number")?);
            if country_code.is_empty() && number.is_empty() {
                Value::Null
            } else {
                json!({ "countryCode": country_code, "number": number })
            }
        }
    };
    account.insert("phone".to_owned(), phone);
    read_fields(body, &ACCOUNT_TIMES, true, &mut account)?;
    Ok(account.into())
}

/// `readPersistedAccount`.
fn read_kept_account(value: Option<&Value>) -> Checked<Value> {
    let body = object(value, "Kimi Code account")?;
    let mut account = Map::new();
    read_fields(body, &ACCOUNT, false, &mut account)?;
    let phone = match body.get("phone") {
        Some(Value::Null) => Value::Null,
        phone => {
            let phone = object(phone, PHONE)?;
            let part = |name: &str| string_or_empty(phone.get(name), &format!("{PHONE}.{name}"));
            json!({ "countryCode": part("countryCode")?, "number": part("number")? })
        }
    };
    account.insert("phone".to_owned(), phone);
    read_fields(body, &ACCOUNT_TIMES, false, &mut account)?;
    Ok(account.into())
}

/// `readProbe`.
fn read_probe(value: Option<&Value>, read: impl FnOnce(Option<&Value>) -> Checked<Value>) -> Checked<Option<Probe>> {
    if value.is_some_and(Value::is_null) {
        return Ok(None);
    }
    let probe = object(value, "Kimi Code probe")?;
    let observation = match probe.get("observation") {
        Some(Value::Null) => None,
        observation => Some(object(observation, "Kimi Code observation")?),
    };
    let error = match probe.get("error") {
        Some(Value::Null) => None,
        Some(Value::String(error)) => Some(error.clone()),
        _ => return refuse("Kimi Code probe.error", "must be a string or null"),
    };
    Ok(Some(Probe {
        attempted_at: number(probe.get("attemptedAt"), "Kimi Code probe.attemptedAt")?,
        observation: match observation {
            None => None,
            Some(observation) => Some(Observation {
                fetched_at: number(observation.get("fetchedAt"), "Kimi Code observation.fetchedAt")?,
                data: read(observation.get("data"))?,
            }),
        },
        error,
    }))
}

impl Probe {
    fn to_value(&self) -> Value {
        let observation = self.observation.as_ref();
        json!({
            "attemptedAt": js_number(self.attempted_at),
            "observation": observation.map(|observation| json!({
                "fetchedAt": js_number(observation.fetched_at),
                "data": observation.data,
            })),
            "error": self.error,
        })
    }
}

impl KimiCodeUpstreamState {
    /// `readKimiCodeUpstreamState`.
    pub fn read(raw: &Value) -> Checked<Self> {
        if raw.is_null() {
            return Ok(Self::default());
        }
        let state = object(Some(raw), "Kimi Code state")?;
        let is_unknown = |key: &&String| !matches!(key.as_str(), "usageProbe" | "accountProbe");
        if let Some(key) = state.keys().find(is_unknown) {
            return refuse("Kimi Code state", &format!("has unexpected key {key}"));
        }
        Ok(Self {
            usage_probe: read_probe(state.get("usageProbe"), |data| {
                read_kimi_code_usage(data)?;
                Ok(data.cloned().unwrap_or_default())
            })?,
            account_probe: read_probe(state.get("accountProbe"), read_kept_account)?,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "usageProbe": self.usage_probe.as_ref().map(Probe::to_value),
            "accountProbe": self.account_probe.as_ref().map(Probe::to_value),
        })
    }
}
