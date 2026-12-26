//! How well the models a user may use have been answering. Of this server only.
//!
//! What counts is what the user could have been served by: the requests of
//! everyone, but only those to an upstream and a model there that the user may
//! use. Two users may so read different numbers for one model.

use std::collections::{BTreeSet, HashMap};

use axum::extract::State;
use floway_gateway_catalog::{AddressableIdEntry, InternalModel, ModelContribution};
use floway_gateway_contracts::performance::PerformanceMetric;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::monitoring::{ModelReadings, ModelReadingsQuery};
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_json::js_number;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{Answer, Query, Service, checked, ok};
use crate::models::load_listed;
use crate::schemas;
use crate::shared::monitoring::shift_hour;

#[derive(Deserialize, Clone, Copy)]
enum Range {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl Range {
    /// How many slots, and the hours of each.
    fn slots(self) -> (i64, i64) {
        match self {
            Self::Day => (24, 1),
            Self::Week => (28, 6),
            Self::Month => (30, 24),
        }
    }
}

#[derive(Deserialize)]
pub struct AvailabilityQuery {
    range: Range,
}

checked! {
    AvailabilityQuery: schemas::model_availability_query(),
}

/// What stands behind the id of a listed model: for an alias, what its targets
/// stand for.
fn behind<'e>(model: &InternalModel, entries: &HashMap<&str, &'e AddressableIdEntry>) -> Vec<&'e ModelContribution> {
    let ids: Vec<&str> = match &model.aliased_from {
        None => vec![&model.id],
        Some(alias) => {
            let targets = alias.targets.iter();
            targets
                .filter_map(|target| target["target_model_id"].as_str())
                .collect()
        }
    };
    let entries = ids.into_iter().filter_map(|id| entries.get(id));
    entries.flat_map(|entry| &entry.contributions).collect()
}

fn wire(readings: &ModelReadings) -> Value {
    json!({
        "requests": readings.requests(),
        "errors": readings.errors(),
        "ttftMsP50": readings.median(PerformanceMetric::TtftMs).map(js_number),
        "tpotUsP50": readings.median(PerformanceMetric::TpotUs).map(js_number),
    })
}

fn wire_with_slots(readings: &ModelReadings) -> Value {
    let mut wire = wire(readings);
    wire["slots"] = json!(readings.slots);
    wire
}

fn load(repo: Ctx<'_>, caller: &Caller, now_hour: &str, range: Range) -> anyhow::Result<Value> {
    let (slots, slot_hours) = range.slots();
    let end = shift_hour(now_hour, 1)?;
    let start = shift_hour(&end, -slots * slot_hours)?;
    let (surfaces, listed) = load_listed(repo, caller, &repo.model_aliases().list()?)?;
    let entries = surfaces.caller.iter().map(|entry| (&*entry.model.id, entry)).collect();

    // One model of an upstream may go by several ids, and be counted once in
    // the total.
    let mut asked = Vec::new();
    let mut places = HashMap::new();
    let mut models = Vec::with_capacity(listed.len());
    for model in listed {
        let mut at = BTreeSet::new();
        for contribution in behind(&model, &entries) {
            let key = (&*contribution.upstream.id, &*contribution.own.id);
            at.insert(*places.entry(key).or_insert_with(|| {
                asked.push((key.0.to_owned(), key.1.to_owned(), contribution.upstream.visible));
                asked.len() - 1
            }));
        }
        models.push((model.id, at));
    }
    let pairs: Vec<_> = asked
        .iter()
        .map(|(upstream, model, _)| (upstream.clone(), model.clone()))
        .collect();
    let found = repo.performance().query_model_readings(&ModelReadingsQuery {
        models: &pairs,
        start: &start,
        end: &end,
        slot_hours,
    })?;

    let mut total = ModelReadings::default();
    found.iter().for_each(|readings| total.add(readings));
    let models = models.into_iter().filter_map(|(id, at)| {
        let mut all = ModelReadings::default();
        let mut upstreams: Vec<(&str, ModelReadings)> = Vec::new();
        for at in at {
            all.add(&found[at]);
            let (upstream, _, is_visible) = &asked[at];
            if !is_visible || found[at].requests() == 0 {
                continue;
            }
            match upstreams.iter_mut().find(|(id, _)| id == upstream) {
                Some((_, readings)) => readings.add(&found[at]),
                None => upstreams.push((upstream, found[at].clone())),
            }
        }
        // Nothing is known of a model nobody asked.
        (all.requests() > 0).then(|| {
            let mut model = wire_with_slots(&all);
            model["id"] = id.into();
            let upstreams = upstreams.iter().map(|(id, readings)| {
                let mut upstream = wire(readings);
                upstream["id"] = (*id).into();
                upstream
            });
            model["upstreams"] = upstreams.collect();
            model
        })
    });
    Ok(json!({
        "start": start,
        "end": end,
        "slotHours": slot_hours,
        "total": wire_with_slots(&total),
        "models": models.collect::<Vec<_>>(),
    }))
}

pub async fn overview(
    State(control_plane): Service,
    caller: Caller,
    Query(AvailabilityQuery { range }): Query<AvailabilityQuery>,
) -> Answer {
    let mut now_hour = iso_string(control_plane.repo.now_ms());
    now_hour.truncate(13);
    let overview = control_plane.call(move |repo| Ok(load(repo, &caller, &now_hour, range)?));
    ok(&overview.await?)
}
