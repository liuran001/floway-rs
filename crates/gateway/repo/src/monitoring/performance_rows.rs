//! The stored performance rows of a time range, as both performance queries
//! read them.

use std::collections::{BTreeSet, HashMap};

use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::performance::{
    PerformanceDimensionValues, PerformanceGroupBy, PerformanceMetric, PerformanceOverviewFilters,
};
use floway_gateway_contracts::usage_metrics::USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Row, params_from_iter};

use super::columns::{Column, PerId, key_owners, passes};
use super::{range_binds, safe_count, scoped_range, sorted_code_units};
use crate::ctx::Ctx;

/// Who asks for which rows.
pub(super) struct Selection<'q> {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: &'q [i64],
    pub visible_upstreams: &'q [String],
    pub hides_upstreams: bool,
    pub start: &'q str,
    pub end: &'q str,
    pub owned_keys_only: bool,
    pub filters: &'q PerformanceOverviewFilters,
}

impl Selection<'_> {
    fn range(&self) -> Vec<SqlValue> {
        range_binds(self.actor_user_id, self.start, self.end, self.owned_keys_only)
    }
}

/// Every dimension that has values, in the order of the numbers of a row.
pub(super) const DIMENSIONS: [PerformanceGroupBy; 6] = [
    PerformanceGroupBy::KeyId,
    PerformanceGroupBy::UserId,
    PerformanceGroupBy::Model,
    PerformanceGroupBy::Upstream,
    PerformanceGroupBy::Operation,
    PerformanceGroupBy::RuntimeLocation,
];

/// Requests counted, of one row or of many.
#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub requests: i64,
    pub errors: i64,
    pub ttft_samples: i64,
    pub tpot_samples: i64,
    pub neutral: i64,
}

impl Counts {
    pub fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.errors += other.errors;
        self.ttft_samples += other.ttft_samples;
        self.tpot_samples += other.tpot_samples;
        self.neutral += other.neutral;
    }

    /// Fails for counts JavaScript could not hold exactly.
    pub fn check(&self, what: &str) -> anyhow::Result<()> {
        for (count, label) in [
            (self.requests, "requests"),
            (self.errors, "errors"),
            (self.ttft_samples, "TTFT samples"),
            (self.tpot_samples, "TPOT samples"),
            (self.neutral, "neutral requests"),
        ] {
            safe_count(count, &format!("{what} {label}"))?;
        }
        Ok(())
    }
}

/// One stored summary the actor may see, by the numbers of its values.
pub(super) struct Summary {
    pub hour: usize,
    key: usize,
    /// `None` once the key is gone.
    user: Option<usize>,
    model: usize,
    upstream: usize,
    operation: usize,
    runtime_location: usize,
    pub is_owned: bool,
    /// Whether the filters let it through.
    pub passes: bool,
    pub counts: Counts,
}

impl Summary {
    /// Its value on a dimension; every row has the same one on none.
    pub fn value(&self, dimension: PerformanceGroupBy) -> Option<usize> {
        match dimension {
            PerformanceGroupBy::None => Some(0),
            PerformanceGroupBy::KeyId => Some(self.key),
            PerformanceGroupBy::UserId => self.user,
            PerformanceGroupBy::Model => Some(self.model),
            PerformanceGroupBy::Upstream => Some(self.upstream),
            PerformanceGroupBy::Operation => Some(self.operation),
            PerformanceGroupBy::RuntimeLocation => Some(self.runtime_location),
        }
    }
}

/// Bounds of the histograms, each pair under a number.
#[derive(Default)]
pub(super) struct Bounds {
    index: HashMap<(PerformanceMetric, i64), usize>,
    pub all: Vec<(PerformanceMetric, i64, Option<i64>)>,
}

impl Bounds {
    fn id(&mut self, metric: PerformanceMetric, lower: i64, upper: Option<i64>) -> anyhow::Result<usize> {
        let at = *self.index.entry((metric, lower)).or_insert_with(|| {
            self.all.push((metric, lower, upper));
            self.all.len() - 1
        });
        if self.all[at].2 != upper {
            anyhow::bail!("performance_buckets rows disagree on histogram bounds");
        }
        Ok(at)
    }
}

/// The columns that rows are told apart by.
const COORDINATE: &str = "hour, key_id, model, upstream, operation, runtime_location";

#[derive(Default)]
pub(super) struct PerformanceRows {
    pub hours: Column,
    keys: Column,
    users: Column,
    models: Column,
    upstreams: Column,
    operations: Column,
    runtime_locations: Column,
    /// Where the summary of a coordinate is; `None` for one the actor may not see.
    index: HashMap<[usize; 6], Option<usize>>,
    pub summaries: Vec<Summary>,
}

#[derive(Clone, Copy)]
struct UpstreamFacts {
    /// The number of what it is called; hidden ones share one.
    shown: usize,
    is_visible: bool,
    passes: bool,
}

#[derive(Clone, Copy)]
struct KeyFacts {
    user: Option<usize>,
    is_owned: bool,
    is_visible: bool,
    passes: bool,
}

impl PerformanceRows {
    /// Reads the summaries, the actor's own hours first of all: `each_hour` is
    /// told of every hour in the range.
    pub fn read(
        ctx: &Ctx<'_>,
        selection: &Selection<'_>,
        mut each_hour: impl FnMut(usize, &str) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        let mut this = Self::default();
        let owners = key_owners(ctx)?;
        let filters = selection.filters;
        let mut key_facts: PerId<KeyFacts> = PerId::default();
        let mut hours: PerId<()> = PerId::default();
        let mut model_passes: PerId<bool> = PerId::default();
        let mut upstream_facts: PerId<UpstreamFacts> = PerId::default();
        let mut operation_passes: PerId<bool> = PerId::default();
        let mut runtime_passes: PerId<bool> = PerId::default();
        let mut stmt = ctx.conn.prepare_cached(&format!(
            "/* performance-summaries */
SELECT {COORDINATE}, requests, ttft_samples_ok, errors_with_output, errors_no_output, neutral, tpot_samples
FROM performance_summary WHERE {}",
            scoped_range("performance_summary", selection.owned_keys_only)
        ))?;
        let mut rows = stmt.query(params_from_iter(selection.range()))?;
        while let Some(row) = rows.next()? {
            let coordinate = this.coordinate(row)?;
            let [hour, key, model, upstream, operation, runtime_location] = coordinate;
            hours.get(hour, || each_hour(hour, this.hours.name(hour)))?;
            let key_name = this.keys.name(key);
            let facts = key_facts.get(key, || {
                let owner = owners.get(key_name).copied();
                Ok(KeyFacts {
                    user: owner.map(|user_id| this.users.id(&user_id.to_string())),
                    is_owned: owner == Some(selection.actor_user_id),
                    is_visible: selection.is_admin
                        || owner.is_some_and(|user_id| selection.visible_user_ids.contains(&user_id)),
                    passes: passes(&filters.key_ids, key_name)
                        && (filters.user_ids.is_empty()
                            || owner.is_some_and(|user_id| filters.user_ids.contains(&user_id))),
                })
            })?;
            let upstream_facts = upstream_facts.get(upstream, || {
                let name = this.upstreams.name(upstream);
                let is_visible = selection.visible_upstreams.iter().any(|known| known == name);
                let shown = match is_visible || !selection.hides_upstreams {
                    true => upstream,
                    false => this.upstreams.id(USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE),
                };
                Ok(UpstreamFacts {
                    shown,
                    is_visible,
                    passes: passes(&filters.upstreams, this.upstreams.name(shown)),
                })
            })?;
            if !facts.is_visible && !upstream_facts.is_visible {
                this.index.insert(coordinate, None);
                continue;
            }
            let passes = facts.passes
                && upstream_facts.passes
                && model_passes.get(model, || Ok(passes(&filters.models, this.models.name(model))))?
                && operation_passes.get(operation, || {
                    Ok(passes(&filters.operations, this.operations.name(operation)))
                })?
                && runtime_passes.get(runtime_location, || {
                    Ok(passes(
                        &filters.runtime_locations,
                        this.runtime_locations.name(runtime_location),
                    ))
                })?;
            let [requests, ttft_samples_ok, with_output, no_output, neutral, tpot_samples]: [i64; 6] = [
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
            ];
            this.index.insert(coordinate, Some(this.summaries.len()));
            this.summaries.push(Summary {
                hour,
                key,
                user: facts.user,
                model,
                upstream: upstream_facts.shown,
                operation,
                runtime_location,
                is_owned: facts.is_owned,
                passes,
                counts: Counts {
                    requests,
                    errors: with_output + no_output,
                    ttft_samples: ttft_samples_ok + with_output,
                    tpot_samples,
                    neutral,
                },
            });
        }
        Ok(this)
    }

    fn coordinate(&mut self, row: &Row<'_>) -> anyhow::Result<[usize; 6]> {
        Ok([
            self.hours.id(row.get_ref(0)?.as_str()?),
            self.keys.id(row.get_ref(1)?.as_str()?),
            self.models.id(row.get_ref(2)?.as_str()?),
            self.upstreams.id(row.get_ref(3)?.as_str()?),
            self.operations.id(row.get_ref(4)?.as_str()?),
            self.runtime_locations.id(row.get_ref(5)?.as_str()?),
        ])
    }

    /// Hands every counted histogram bucket to `add`: whose it is, the number
    /// of its bounds and its count.
    pub fn read_histograms(
        &mut self,
        ctx: &Ctx<'_>,
        selection: &Selection<'_>,
        mut add: impl FnMut(&Summary, usize, i64),
    ) -> anyhow::Result<Bounds> {
        let mut bounds = Bounds::default();
        let mut stmt = ctx.conn.prepare_cached(&format!(
            "/* performance-histograms */
SELECT {COORDINATE}, metric, lower, upper, count FROM performance_buckets WHERE {}",
            scoped_range("performance_buckets", selection.owned_keys_only)
        ))?;
        let mut rows = stmt.query(params_from_iter(selection.range()))?;
        // The buckets of a summary come one after the other.
        let mut last = None;
        while let Some(row) = rows.next()? {
            let coordinate = self.coordinate(row)?;
            let found = match last {
                Some((same, found)) if same == coordinate => found,
                _ => *self
                    .index
                    .get(&coordinate)
                    .ok_or_else(|| anyhow::anyhow!("performance_buckets row has no matching summary"))?,
            };
            last = Some((coordinate, found));
            let Some(summary) = found.map(|at| &self.summaries[at]).filter(|summary| summary.passes) else {
                continue;
            };
            let metric = match row.get_ref(6)?.as_str()? {
                "ttft_ms" => PerformanceMetric::TtftMs,
                "tpot_us" => PerformanceMetric::TpotUs,
                other => anyhow::bail!("performance_buckets row has an unknown metric: {other}"),
            };
            add(summary, bounds.id(metric, row.get(7)?, row.get(8)?)?, row.get(9)?);
        }
        Ok(bounds)
    }

    /// What a number of [`Summary::value`] stands for.
    pub fn name(&self, dimension: PerformanceGroupBy, value: usize) -> &str {
        let column = match dimension {
            PerformanceGroupBy::None => return "all",
            PerformanceGroupBy::KeyId => &self.keys,
            PerformanceGroupBy::UserId => &self.users,
            PerformanceGroupBy::Model => &self.models,
            PerformanceGroupBy::Upstream => &self.upstreams,
            PerformanceGroupBy::Operation => &self.operations,
            PerformanceGroupBy::RuntimeLocation => &self.runtime_locations,
        };
        column.name(value)
    }
}

/// The values visible rows have on every dimension, counted or not.
#[derive(Default)]
pub(super) struct Facets([Vec<bool>; 6]);

impl Facets {
    pub fn add(&mut self, summary: &Summary) {
        for (seen, dimension) in self.0.iter_mut().zip(DIMENSIONS) {
            if dimension == PerformanceGroupBy::KeyId && !summary.is_owned {
                continue;
            }
            let Some(value) = summary.value(dimension) else {
                continue;
            };
            if seen.len() <= value {
                seen.resize(value + 1, false);
            }
            seen[value] = true;
        }
    }

    /// The names per dimension, in byte order as SQLite's.
    pub fn names(&self, rows: &PerformanceRows) -> anyhow::Result<[BTreeSet<String>; 6]> {
        let mut names: [BTreeSet<String>; 6] = Default::default();
        for ((seen, names), dimension) in self.0.iter().zip(&mut names).zip(DIMENSIONS) {
            for (value, _) in seen.iter().enumerate().filter(|(_, is_seen)| **is_seen) {
                let name = rows.name(dimension, value);
                if dimension == PerformanceGroupBy::Operation {
                    name.parse::<PerformanceOperation>()?;
                }
                names.insert(name.to_owned());
            }
        }
        Ok(names)
    }

    /// The names as the overview lists them.
    pub fn sorted(&self, rows: &PerformanceRows) -> anyhow::Result<PerformanceDimensionValues> {
        let [key_ids, user_ids, models, upstreams, operations, runtime_locations] = self.names(rows)?;
        let mut user_ids = user_ids.iter().map(|id| id.parse()).collect::<Result<Vec<i64>, _>>()?;
        user_ids.sort_unstable();
        Ok(PerformanceDimensionValues {
            models: sorted_code_units(models),
            upstreams: sorted_code_units(upstreams),
            operations: sorted_code_units(operations),
            runtime_locations: sorted_code_units(runtime_locations),
            user_ids,
            key_ids: sorted_code_units(key_ids),
        })
    }
}
