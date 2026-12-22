//! What an account has used and what is left. Port of
//! `upstreams/ollama/shared/src`.

use anyhow::{Result, bail};
use floway_json::{date, read_finite};
use floway_upstream_runtime::services::UpstreamMetricObservation;
use serde_json::{Map, Value, json};

type Object = Map<String, Value>;

fn object<'v>(value: Option<&'v Value>, path: &str) -> Result<&'v Object> {
    match value.and_then(Value::as_object) {
        Some(object) => Ok(object),
        None => bail!("{path} must be an object"),
    }
}

/// The field `key` of the object at `path`.
struct Field<'v> {
    value: Option<&'v Value>,
    path: String,
}

fn field<'v>(object: &'v Object, path: &str, key: &str) -> Field<'v> {
    Field {
        value: object.get(key),
        path: format!("{path}.{key}"),
    }
}

impl<'v> Field<'v> {
    fn object(&self) -> Result<&'v Object> {
        object(self.value, &self.path)
    }

    fn number(&self) -> Result<f64> {
        match self.value.and_then(read_finite) {
            Some(number) => Ok(number),
            None => bail!("{} must be a finite number", self.path),
        }
    }

    fn string(&self) -> Result<&'v str> {
        match self.value.and_then(Value::as_str) {
            Some(text) if !text.is_empty() => Ok(text),
            _ => bail!("{} must be a nonempty string", self.path),
        }
    }

    fn timestamp(&self) -> Result<&'v str> {
        let text = self.string()?;
        match date::parse(text) {
            Some(_) => Ok(text),
            None => bail!("{} must be a timestamp", self.path),
        }
    }
}

/// `OllamaUsageWindow`.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    pub remaining_percent: f64,
    pub resets_at: String,
}

fn window(field: &Field<'_>) -> Result<UsageWindow> {
    let (body, path) = (field.object()?, &field.path);
    let remaining_percent = self::field(body, path, "remaining_percent").number()?;
    if !(0.0..=100.0).contains(&remaining_percent) {
        bail!("{path}.remaining_percent must be between 0 and 100");
    }
    Ok(UsageWindow {
        remaining_percent,
        resets_at: self::field(body, path, "resets_at").timestamp()?.to_owned(),
    })
}

/// What a plan includes. Its name (Pro and so on) does not tell which.
#[derive(Debug, Clone, PartialEq)]
pub enum Included {
    Credits {
        balance_usd: f64,
        allowance_usd: f64,
        from: String,
        until: String,
    },
    /// Plans from before there were credits.
    Legacy { session: UsageWindow, weekly: UsageWindow },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub range: String,
    pub scope: String,
    pub from: String,
    pub until: String,
    /// Requests of legacy plans have no costs, which is not the same as none.
    /// <https://github.com/ollama/ollama/blob/f864601538bd283dbcd011244db99e2760b125c1/docs/api/cloud-usage.mdx#L95-L99>
    pub usage_usd: Option<f64>,
}

/// `OllamaAccountUsage`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub included: Included,
    pub purchased_balance_usd: f64,
    pub activity: Activity,
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `readOllamaAccountUsage`: reads the bodies of `/api/usage` and
/// `/api/balance`, kept as `usage` and `balance`.
/// <https://github.com/ollama/ollama/blob/f864601538bd283dbcd011244db99e2760b125c1/docs/openapi.yaml#L1089-L1156>
pub fn read_account_usage(value: Option<&Value>) -> Result<AccountUsage> {
    const BALANCE: &str = "Ollama balance";
    const INCLUDED: &str = "Ollama balance.included";
    const PERIOD: &str = "Ollama balance.included.period";
    const USAGE: &str = "Ollama usage";
    let body = object(value, "Ollama account usage")?;
    let balance = object(body.get("balance"), BALANCE)?;
    let own = field(balance, BALANCE, "included").object()?;
    let has_credits = own.contains_key("balance_usd");
    let has_windows = own.contains_key("session") || own.contains_key("weekly");
    if has_credits == has_windows {
        bail!("Ollama balance.included must describe either credits or legacy limits");
    }
    let included = if has_credits {
        let period = field(own, INCLUDED, "period").object()?;
        Included::Credits {
            balance_usd: field(own, INCLUDED, "balance_usd").number()?,
            allowance_usd: field(own, INCLUDED, "allowance_usd").number()?,
            from: field(period, PERIOD, "from").timestamp()?.to_owned(),
            until: field(period, PERIOD, "until").timestamp()?.to_owned(),
        }
    } else {
        Included::Legacy {
            session: window(&field(own, INCLUDED, "session"))?,
            weekly: window(&field(own, INCLUDED, "weekly"))?,
        }
    };
    let purchased = field(balance, BALANCE, "purchased").object()?;
    let usage = object(body.get("usage"), USAGE)?;
    let totals = field(usage, USAGE, "totals").object()?;
    let requests = field(totals, "Ollama usage.totals", "request_count").number()?;
    if requests.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&requests) {
        bail!("Ollama usage.totals.request_count must be a nonnegative integer");
    }
    Ok(AccountUsage {
        included,
        purchased_balance_usd: field(purchased, "Ollama balance.purchased", "balance_usd").number()?,
        activity: Activity {
            range: field(usage, USAGE, "range").string()?.to_owned(),
            scope: field(usage, USAGE, "scope").string()?.to_owned(),
            from: field(usage, USAGE, "from").timestamp()?.to_owned(),
            until: field(usage, USAGE, "until").timestamp()?.to_owned(),
            usage_usd: match field(totals, "Ollama usage.totals", "usage_usd") {
                Field { value: None, .. } => None,
                stated => Some(stated.number()?),
            },
        },
    })
}

/// `ollamaMetrics`.
pub fn metrics(usage: &AccountUsage) -> Vec<UpstreamMetricObservation> {
    let metric = |name: &str, labels: Value, value: f64| UpstreamMetricObservation {
        name: name.to_owned(),
        labels,
        value,
    };
    let mut metrics = match &usage.included {
        Included::Credits {
            balance_usd,
            allowance_usd,
            ..
        } => vec![
            metric("balance.usd", json!({ "source": "included" }), *balance_usd),
            metric("allowance.usd", json!({ "source": "included" }), *allowance_usd),
        ],
        Included::Legacy { session, weekly } => [("session", session), ("weekly", weekly)]
            .into_iter()
            .map(|(name, window)| {
                let labels = json!({ "window": name });
                metric("quota.remaining_percent", labels, window.remaining_percent)
            })
            .collect(),
    };
    let purchased = json!({ "source": "purchased" });
    metrics.push(metric("balance.usd", purchased, usage.purchased_balance_usd));
    if let Some(cost) = usage.activity.usage_usd {
        metrics.push(metric(
            "activity.cost_usd",
            json!({ "range": usage.activity.range }),
            cost,
        ));
    }
    metrics
}
