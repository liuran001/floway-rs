//! Billed usage and web search usage. Port of `SqlUsageRepo` and
//! `SqlWebSearchUsageRepo` in `gateway/repo/src/sql.ts`.

use std::collections::HashMap;

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::usage_metrics::{
    UsageMetricRecord, UsageOverviewResult, UsageRecord, WebSearchUsageAction, WebSearchUsageRecord, usage_metric_rows,
};
use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_pricing::{BillingMetric, add_decimal_strings, parse_non_negative_decimal_string, parse_selector_key};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};
use serde_json::Value;

use crate::ctx::Ctx;
use crate::monitoring::{UsageOverviewQuery, query_usage_overview};
use crate::row::{Columns, Row};

/// `parseStoredMetric`: a stored metric row is a known metric with canonical
/// decimals.
pub(crate) fn parse_stored_metric(
    metric: &str,
    quantity: &str,
    unit_price: Option<&str>,
) -> anyhow::Result<BillingMetric> {
    let metric = BillingMetric::parse(&Value::from(metric), "usage.metric")?;
    let name = metric.as_str();
    let canonical_quantity = parse_non_negative_decimal_string(quantity, &format!("usage metric {name} quantity"))?;
    let canonical_unit_price = unit_price
        .map(|price| parse_non_negative_decimal_string(price, &format!("usage metric {name} unit price")))
        .transpose()?;
    if canonical_quantity != quantity {
        anyhow::bail!(
            "Stored usage metric {name} quantity must be canonical: {}",
            Value::from(quantity)
        );
    }
    if canonical_unit_price.as_deref() != unit_price {
        anyhow::bail!(
            "Stored usage metric {name} unit price must be canonical: {}",
            Value::from(unit_price)
        );
    }
    Ok(metric)
}

/// The columns that identify one usage bucket.
#[derive(PartialEq, Eq, Hash)]
struct Identity {
    key_id: String,
    model: String,
    /// The unique indexes treat NULL as the empty string.
    upstream: String,
    hour: String,
    pricing_selector: String,
}

/// `assembleUsageRecords`, in first-seen order.
#[derive(Default)]
struct Records(Vec<UsageRecord>, HashMap<Identity, usize>);

impl Records {
    /// The record of `row`'s bucket.
    fn entry(&mut self, row: &Row<'_>) -> anyhow::Result<&mut UsageRecord> {
        let upstream: Option<String> = row.get("upstream")?;
        let identity = Identity {
            key_id: row.get("key_id")?,
            model: row.get("model")?,
            upstream: upstream.clone().unwrap_or_default(),
            hour: row.get("hour")?,
            pricing_selector: row.get("pricing_selector")?,
        };
        let at = match self.1.get(&identity) {
            Some(at) => *at,
            None => {
                self.0.push(UsageRecord {
                    key_id: identity.key_id.clone(),
                    model: identity.model.clone(),
                    upstream,
                    hour: identity.hour.clone(),
                    pricing_selector: parse_selector_key(&identity.pricing_selector)?,
                    requests: 0,
                    metrics: Vec::new(),
                });
                self.1.insert(identity, self.0.len() - 1);
                self.0.len() - 1
            }
        };
        Ok(&mut self.0[at])
    }

    fn add_metric(&mut self, row: &Row<'_>) -> anyhow::Result<()> {
        let record = self.entry(row)?;
        let quantity: String = row.get("quantity")?;
        let unit_price: Option<String> = row.get("unit_price")?;
        let metric = parse_stored_metric(&row.get::<_, String>("metric")?, &quantity, unit_price.as_deref())?;
        if record.metrics.iter().any(|existing| existing.metric == metric) {
            anyhow::bail!("Duplicate stored usage metric: {}", metric.as_str());
        }
        record.metrics.push(UsageMetricRecord {
            metric,
            quantity,
            unit_price,
        });
        Ok(())
    }
}

pub struct Usage<'c>(pub(crate) Ctx<'c>);

impl Usage<'_> {
    /// Adds `record` to its bucket. The request counts even when its metrics
    /// are invalid.
    pub fn record(&self, record: &UsageRecord) -> anyhow::Result<()> {
        let selector = record.pricing_selector.key();
        let metrics = usage_metric_rows(record);
        let valid_rows = metrics.as_ref().map_or(&[][..], |rows| *rows);
        // A metric the integer upsert below left alone needs decimal addition.
        let mut inexact = Vec::new();
        self.0.atomic(|| {
            self.0.run(
                "INSERT INTO usage_requests (key_id, model, upstream, hour, pricing_selector, requests) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET requests = requests + excluded.requests",
                params![record.key_id, record.model, record.upstream, record.hour, selector, record.requests],
            )?;
            for row in valid_rows {
                // The text round trips reject lossy integer casts. Bounding the
                // sum keeps SQLite from promoting overflowing integer addition
                // to REAL.
                // https://sqlite.org/lang_expr.html
                let changes = self.0.run(
                    "INSERT INTO usage (key_id, model, upstream, hour, pricing_selector, metric, quantity, unit_price) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT DO UPDATE SET quantity = CAST(CAST(usage.quantity AS INTEGER) + CAST(excluded.quantity AS INTEGER) AS TEXT)
                     WHERE usage.quantity = CAST(CAST(usage.quantity AS INTEGER) AS TEXT)
                       AND excluded.quantity = CAST(CAST(excluded.quantity AS INTEGER) AS TEXT)
                       AND CAST(usage.quantity AS INTEGER) <= 9223372036854775807 - CAST(excluded.quantity AS INTEGER)",
                    params![
                        record.key_id,
                        record.model,
                        record.upstream,
                        record.hour,
                        selector,
                        row.metric.as_str(),
                        row.quantity,
                        row.unit_price,
                    ],
                )?;
                if changes == 0 {
                    inexact.push(row);
                }
            }
            Ok(())
        })?;
        metrics?;
        // Each metric on its own, after the rest is stored: one that cannot be
        // added loses only itself.
        let mut first_error = Ok(());
        for row in inexact {
            first_error = first_error.and(self.add_exact(record, &selector, row));
        }
        first_error
    }

    /// `addMetricWithCompareAndSwap`. The connection is held throughout, so
    /// the row cannot change between the read and the write.
    fn add_exact(&self, record: &UsageRecord, selector: &str, row: &UsageMetricRecord) -> anyhow::Result<()> {
        self.0.atomic(|| {
            let (rowid, stored) = self
                .0
                .first(
                    "SELECT rowid, quantity FROM usage WHERE key_id = ? AND model = ? AND COALESCE(upstream, '') = COALESCE(?, '') AND hour = ? AND pricing_selector = ? AND metric = ?",
                    params![record.key_id, record.model, record.upstream, record.hour, selector, row.metric.as_str()],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )?
                .ok_or_else(|| anyhow::anyhow!("usage metric {} conflicts with no stored row", row.metric.as_str()))?;
            let quantity = add_decimal_strings(&stored, &row.quantity)?;
            self.0.run("UPDATE usage SET quantity = ? WHERE rowid = ?", params![quantity, rowid])?;
            Ok(())
        })
    }

    fn select(&self, where_sql: &str, binds: &[SqlValue]) -> anyhow::Result<Vec<UsageRecord>> {
        let mut records = Records::default();
        let mut stmt = self.0.conn.prepare_cached(&format!(
            "SELECT key_id, model, upstream, hour, pricing_selector, metric, quantity, unit_price FROM usage{where_sql} ORDER BY rowid"
        ))?;
        let mut rows = stmt.query(params_from_iter(binds))?;
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            records.add_metric(&row)?;
        }
        let mut stmt = self.0.conn.prepare_cached(&format!(
            "SELECT key_id, model, upstream, hour, pricing_selector, requests FROM usage_requests{where_sql}"
        ))?;
        let mut rows = stmt.query(params_from_iter(binds))?;
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            records.entry(&row)?.requests = row.get("requests")?;
        }
        let mut records = records.0;
        records.sort_by(|left, right| locale_compare(&left.hour, &right.hour));
        Ok(records)
    }

    /// How often each model of each upstream has been asked since the hour
    /// `start`, by the ID of the upstream and that of the model.
    pub fn requests_by_model(&self, start: &str) -> anyhow::Result<HashMap<(String, String), i64>> {
        let mut stmt = self.0.conn.prepare_cached(
            "SELECT upstream, model, SUM(requests) FROM usage_requests
             WHERE hour >= ? AND upstream IS NOT NULL GROUP BY upstream, model",
        )?;
        let rows = stmt.query_map([start], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The records of `[start, end)`, only those of `key_ids` when given.
    pub fn query(&self, key_ids: Option<&[String]>, start: &str, end: &str) -> anyhow::Result<Vec<UsageRecord>> {
        let mut binds: Vec<SqlValue> = Vec::with_capacity(3);
        let keys = match key_ids {
            Some(key_ids) => {
                binds.push(serde_json::to_string(key_ids)?.into());
                "key_id IN (SELECT CAST(value AS TEXT) FROM json_each(?)) AND "
            }
            None => "",
        };
        binds.extend([start.to_owned().into(), end.to_owned().into()]);
        self.select(&format!(" WHERE {keys}hour >= ? AND hour < ?"), &binds)
    }

    pub fn query_overview(&self, query: &UsageOverviewQuery) -> anyhow::Result<Vec<UsageOverviewResult>> {
        query_usage_overview(&self.0, query)
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<UsageRecord>> {
        self.select("", &[])
    }

    /// Replaces the record's bucket.
    pub fn set(&self, record: &UsageRecord) -> anyhow::Result<()> {
        let selector = record.pricing_selector.key();
        let metrics = usage_metric_rows(record)?;
        self.0.atomic(|| {
            self.0.run(
                "DELETE FROM usage WHERE key_id = ? AND model = ? AND COALESCE(upstream, '') = COALESCE(?, '') AND hour = ? AND pricing_selector = ?",
                params![record.key_id, record.model, record.upstream, record.hour, selector],
            )?;
            for row in metrics {
                self.0.run(
                    "INSERT INTO usage (key_id, model, upstream, hour, pricing_selector, metric, quantity, unit_price) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        record.key_id,
                        record.model,
                        record.upstream,
                        record.hour,
                        selector,
                        row.metric.as_str(),
                        row.quantity,
                        row.unit_price,
                    ],
                )?;
            }
            self.0.run(
                "INSERT INTO usage_requests (key_id, model, upstream, hour, pricing_selector, requests) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET requests = excluded.requests",
                params![record.key_id, record.model, record.upstream, record.hour, selector, record.requests],
            )?;
            Ok(())
        })
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0.run("DELETE FROM usage", [])?;
            self.0.run("DELETE FROM usage_requests", [])?;
            Ok(())
        })
    }
}

/// The optional filters of [`WebSearchUsage::query`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchUsageFilter {
    pub backend: Option<WebSearchBackendName>,
    pub key_id: Option<String>,
    pub action: Option<WebSearchUsageAction>,
}

/// `toWebSearchUsageRecord`.
fn to_web_search_usage_record(row: &Row<'_>) -> anyhow::Result<WebSearchUsageRecord> {
    let action = match row.get::<_, String>("action")?.as_str() {
        "search" => WebSearchUsageAction::Search,
        "fetch_page" => WebSearchUsageAction::FetchPage,
        other => anyhow::bail!("Invalid search usage action: {other}"),
    };
    Ok(WebSearchUsageRecord {
        backend: row.get::<_, String>("backend")?.parse()?,
        key_id: row.get("key_id")?,
        action,
        hour: row.get("hour")?,
        requests: row.get("requests")?,
    })
}

pub struct WebSearchUsage<'c>(pub(crate) Ctx<'c>);

impl WebSearchUsage<'_> {
    fn upsert(&self, record: &WebSearchUsageRecord, requests: &str) -> anyhow::Result<()> {
        self.0.run(
            &format!(
                "INSERT INTO search_usage (backend, key_id, action, hour, requests) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (backend, key_id, action, hour) DO UPDATE SET requests = {requests}"
            ),
            params![
                record.backend.as_str(),
                record.key_id,
                record.action.as_str(),
                record.hour,
                record.requests
            ],
        )?;
        Ok(())
    }

    /// Adds to the stored count.
    pub fn record(&self, record: &WebSearchUsageRecord) -> anyhow::Result<()> {
        self.upsert(record, "requests + excluded.requests")
    }

    /// Replaces the stored count.
    pub fn set(&self, record: &WebSearchUsageRecord) -> anyhow::Result<()> {
        self.upsert(record, "excluded.requests")
    }

    fn select(&self, where_sql: &str, binds: &[SqlValue]) -> anyhow::Result<Vec<WebSearchUsageRecord>> {
        let mut stmt = self.0.conn.prepare_cached(&format!(
            "SELECT backend, key_id, action, hour, requests FROM search_usage{where_sql} ORDER BY hour"
        ))?;
        let mut rows = stmt.query(params_from_iter(binds))?;
        let mut records = Vec::new();
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            records.push(to_web_search_usage_record(&row)?);
        }
        Ok(records)
    }

    /// The records of `[start, end)`. An empty key id does not filter.
    pub fn query(
        &self,
        filter: &WebSearchUsageFilter,
        start: &str,
        end: &str,
    ) -> anyhow::Result<Vec<WebSearchUsageRecord>> {
        let mut where_sql = " WHERE hour >= ? AND hour < ?".to_owned();
        let mut binds: Vec<SqlValue> = vec![start.to_owned().into(), end.to_owned().into()];
        let filters = [
            ("backend", filter.backend.map(WebSearchBackendName::as_str)),
            ("key_id", filter.key_id.as_deref().filter(|key_id| !key_id.is_empty())),
            ("action", filter.action.map(WebSearchUsageAction::as_str)),
        ];
        for (column, value) in filters {
            if let Some(value) = value {
                where_sql.push_str(&format!(" AND {column} = ?"));
                binds.push(value.to_owned().into());
            }
        }
        self.select(&where_sql, &binds)
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<WebSearchUsageRecord>> {
        self.select("", &[])
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM search_usage", [])?;
        Ok(())
    }
}
