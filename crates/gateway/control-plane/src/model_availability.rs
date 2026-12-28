//! How well the models a user may use have been answering. Of this server only.
//!
//! What counts is what the user could have been served by: the requests of
//! everyone, but only those to an upstream and a model there that the user may
//! use. Two users may so read different numbers for one model.
//!
//! Upstreams of one group count as one: whoever may use a model from any of
//! them is told how the whole group answered for it. So a model keeps its past
//! when the upstreams of its group are replaced, be they disabled or deleted.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::State;
use floway_gateway_access_control::UpstreamGroups;
use floway_gateway_catalog::{AddressableIdEntry, InternalModel};
use floway_gateway_contracts::performance::PerformanceMetric;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::monitoring::{ModelReadings, ModelReadingsQuery};
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_json::js_number;
use floway_upstream_shared::model_prefix::{AddressableForm, ModelPrefixConfig};
use indexmap::IndexMap;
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
fn behind<'e>(model: &InternalModel, entries: &HashMap<&str, &'e AddressableIdEntry>) -> Vec<&'e AddressableIdEntry> {
    let ids: Vec<&str> = match &model.aliased_from {
        None => vec![&model.id],
        Some(alias) => {
            let targets = alias.targets.iter();
            targets
                .filter_map(|target| target["target_model_id"].as_str())
                .collect()
        }
    };
    ids.into_iter().filter_map(|id| entries.get(id)).copied().collect()
}

/// An upstream of a group, whether it still serves anybody or not.
struct Member {
    id: String,
    /// Not known of one that is deleted.
    prefix: Option<ModelPrefixConfig>,
}

impl Member {
    fn by_group<'g>(repo: Ctx<'_>, groups: &'g UpstreamGroups) -> anyhow::Result<HashMap<&'g str, Vec<Self>>> {
        let stored = repo.upstreams().list()?.into_iter().map(|stored| stored.record);
        let mut prefixes: HashMap<_, _> = stored.map(|it| (it.id, it.model_prefix)).collect();
        let mut members: HashMap<&str, Vec<Self>> = HashMap::new();
        for (id, group) in groups {
            members.entry(group).or_default().push(Self {
                id: id.clone(),
                prefix: prefixes.remove(id).flatten(),
            });
        }
        Ok(members)
    }

    /// The ids it has itself for what goes by `public_id`.
    fn own_ids<'p>(&self, public_id: &'p str) -> impl Iterator<Item = &'p str> {
        let forms = match &self.prefix {
            None => &[AddressableForm::Unprefixed][..],
            Some(prefix) => &prefix.addressable,
        };
        forms.iter().filter_map(move |form| match (form, &self.prefix) {
            (AddressableForm::Prefixed, Some(prefix)) => public_id.strip_prefix(&*prefix.prefix),
            _ => Some(public_id),
        })
    }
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

/// Readings by the id of what they are of, in the order these come up.
#[derive(Default)]
struct Sums<'i>(IndexMap<&'i str, ModelReadings>);

impl<'i> Sums<'i> {
    fn add(&mut self, id: &'i str, readings: &ModelReadings) {
        if readings.requests() > 0 {
            self.0.entry(id).or_default().add(readings);
        }
    }

    fn wire(&self) -> Value {
        let row = |(id, readings): (&&str, &ModelReadings)| {
            let mut row = wire(readings);
            row["id"] = (*id).into();
            row
        };
        self.0.iter().map(row).collect()
    }
}

fn load(repo: Ctx<'_>, caller: &Caller, now_hour: &str, range: Range) -> anyhow::Result<Value> {
    let (slots, slot_hours) = range.slots();
    let end = shift_hour(now_hour, 1)?;
    let start = shift_hour(&end, -slots * slot_hours)?;
    let (surfaces, listed) = load_listed(repo, caller, &repo.model_aliases().list()?)?;
    let entries = surfaces.caller.iter().map(|entry| (&*entry.model.id, entry)).collect();
    let group_of = repo.upstream_groups().by_upstream()?;
    let members = Member::by_group(repo, &group_of)?;

    // One model of an upstream may go by several ids, and be counted once in
    // the total.
    let mut asked = Vec::new();
    let mut places = HashMap::new();
    let mut place = |upstream: &str, model: &str| {
        let key = (upstream.to_owned(), model.to_owned());
        *places.entry(key).or_insert_with_key(|key| {
            asked.push(key.clone());
            asked.len() - 1
        })
    };
    // The upstreams that the user may see; by them, the groups to tell of.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut models = Vec::with_capacity(listed.len());
    for model in listed {
        let mut at = BTreeSet::new();
        for entry in behind(&model, &entries) {
            let mut groups = BTreeSet::new();
            for contribution in &entry.contributions {
                let upstream = &contribution.upstream;
                at.insert(place(&upstream.id, &contribution.own.id));
                groups.extend(group_of.get(&upstream.id));
                if upstream.visible {
                    seen.insert(&upstream.id);
                }
            }
            for member in groups.into_iter().filter_map(|group| members.get(&**group)).flatten() {
                at.extend(member.own_ids(&entry.model.id).map(|own_id| place(&member.id, own_id)));
            }
        }
        models.push((model.id, at));
    }
    let found = repo.performance().query_model_readings(&ModelReadingsQuery {
        models: &asked,
        start: &start,
        end: &end,
        slot_hours,
    })?;

    let mut told_groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for upstream in &seen {
        if let Some(group) = group_of.get(*upstream) {
            told_groups.entry(group).or_default().push(upstream);
        }
    }
    let mut total = ModelReadings::default();
    found.iter().for_each(|readings| total.add(readings));
    let models = models.into_iter().filter_map(|(id, at)| {
        let mut all = ModelReadings::default();
        let mut upstreams = Sums::default();
        let mut groups = Sums::default();
        for at in at {
            all.add(&found[at]);
            let upstream = &*asked[at].0;
            match group_of.get(upstream) {
                Some(group) if told_groups.contains_key(&**group) => groups.add(group, &found[at]),
                None if seen.contains(upstream) => upstreams.add(upstream, &found[at]),
                _ => {}
            }
        }
        // Nothing is known of a model nobody asked.
        (all.requests() > 0).then(|| {
            let mut model = wire_with_slots(&all);
            model["id"] = id.into();
            model["upstreams"] = upstreams.wire();
            model["groups"] = groups.wire();
            model
        })
    });
    let models: Vec<_> = models.collect();
    let groups = repo.upstream_groups().list()?.into_iter().filter_map(|group| {
        let upstreams = told_groups.get(&*group.id)?;
        Some(json!({ "id": group.id, "name": group.name, "hue": group.hue, "upstreamIds": upstreams }))
    });
    Ok(json!({
        "start": start,
        "end": end,
        "slotHours": slot_hours,
        "total": wire_with_slots(&total),
        "groups": groups.collect::<Vec<_>>(),
        "models": models,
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
