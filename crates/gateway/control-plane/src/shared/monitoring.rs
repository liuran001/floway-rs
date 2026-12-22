//! What the pages of usage and performance share. Port of
//! `gateway/control-plane/src/shared/monitoring-overview.ts`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use floway_gateway_access_control::{AccessPermission, AccessRequirement, AccessScope};
use floway_gateway_contracts::compare_api_keys_by_name;
use floway_gateway_contracts::metrics::{METRICS_HOUR_MS, MetricsHourError, parse_metrics_hour};
use floway_gateway_contracts::metrics_time::{BucketGranularity, MetricsZone, metrics_hour_key};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::monitoring::{OverviewBucket, OverviewBucketId};
use floway_gateway_repo::upstreams::StoredUpstreamMeta;
use floway_gateway_repo::users::User;
use floway_json::string::compare_code_units;
use floway_json::to_number;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::access_control::check::check_many;
use crate::http::{Fault, bad_request, not_found};

/// The part of a query that says which time is asked for.
#[derive(Debug, Deserialize)]
pub struct WindowQuery {
    start: Option<String>,
    end: Option<String>,
    bucket: Option<String>,
    timezone: Option<String>,
    timezone_offset_minutes: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Window {
    pub start: String,
    pub end: String,
    pub bucket: BucketGranularity,
    pub time_zone: Option<MetricsZone>,
    pub timezone_offset_minutes: f64,
}

pub const MISSING_RANGE: &str = "start and end query parameters are required (e.g. 2026-03-09T00)";

impl WindowQuery {
    pub fn read(self) -> Result<Window, Fault> {
        let given = |hour: Option<String>| hour.filter(|hour| !hour.is_empty());
        let (Some(start), Some(end)) = (given(self.start), given(self.end)) else {
            return Err(bad_request(MISSING_RANGE));
        };
        let hour = |text: &str| {
            parse_metrics_hour(text)
                .map_err(|_| bad_request("start and end must be valid UTC hours (e.g. 2026-03-09T00)"))
        };
        if hour(&start)? >= hour(&end)? {
            return Err(bad_request("end must be later than start"));
        }
        let timezone_offset_minutes = to_number(self.timezone_offset_minutes.as_deref().unwrap_or("0"));
        if !(-1440.0..=1440.0).contains(&timezone_offset_minutes) {
            return Err(bad_request("timezone_offset_minutes must be between -1440 and 1440"));
        }
        let time_zone = self.timezone.as_deref().map(|name| {
            let zone = MetricsZone::named(name);
            zone.ok_or_else(|| bad_request("timezone must be an IANA time zone"))
        });
        let bucket = self.bucket.as_deref().and_then(BucketGranularity::parse);
        Ok(Window {
            start,
            end,
            bucket: bucket.unwrap_or(BucketGranularity::Hours(1)),
            time_zone: time_zone.transpose()?,
            timezone_offset_minutes,
        })
    }
}

pub fn shift_hour(hour: &str, count: i64) -> Result<String, MetricsHourError> {
    Ok(metrics_hour_key(parse_metrics_hour(hour)? + count * METRICS_HOUR_MS))
}

/// Which hours are read, for a client that may already have the earlier ones.
#[derive(Debug)]
pub struct Slices {
    pub scan_start: String,
    pub window_end: String,
    /// Where the client goes on the next time: the hours before do not change.
    pub cursor: String,
    /// The client has to forget what it has.
    pub reset: bool,
    /// Buckets that are not whole and are read by the hour.
    pub hourly_buckets: Vec<OverviewBucketId>,
}

impl Slices {
    pub fn plan(
        window: &Window,
        now_hour: &str,
        previous: Option<&str>,
        bucket: &OverviewBucket,
    ) -> Result<Self, MetricsHourError> {
        let (start, end) = (window.start.as_str(), window.end.as_str());
        let (last, next) = (shift_hour(now_hour, -1)?, shift_hour(now_hour, 1)?);
        let window_end = end.min(&next).max(start);
        let cursor = window_end.min(&last);
        let resumed = previous.filter(|previous| *previous <= cursor);
        let scan_start = resumed.map_or(start, |previous| previous.max(start));
        let mut hourly_buckets = Vec::new();
        for hour in [Some(last.as_str()), Some(now_hour), resumed.map(|_| scan_start)]
            .into_iter()
            .flatten()
        {
            if (scan_start..window_end).contains(&hour) {
                let id = bucket.id(hour)?;
                if !hourly_buckets.contains(&id) {
                    hourly_buckets.push(id);
                }
            }
        }
        Ok(Self {
            scan_start: scan_start.to_owned(),
            window_end: window_end.to_owned(),
            cursor: cursor.to_owned(),
            reset: resumed.is_none(),
            hourly_buckets,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.scan_start >= self.window_end
    }
}

/// Who asks, and what they may see.
pub struct Identity {
    pub actor: Arc<User>,
    pub owned_keys: Vec<ApiKey>,
    pub upstreams: Vec<StoredUpstreamMeta>,
    pub users: Vec<User>,
    pub visible_user_ids: HashSet<i64>,
    pub visible_upstreams: HashSet<String>,
}

impl Identity {
    pub fn load(repo: Ctx<'_>, actor: Arc<User>) -> anyhow::Result<Self> {
        let owned_keys = repo.api_keys().list_by_user_id_including_deleted(actor.id)?;
        let users = repo.users().list_including_deleted()?;
        let upstreams = repo.upstreams().list_meta()?;
        let users_checks = users.iter().map(|user| {
            let target = AccessScope::User { user_id: user.id };
            (target, AccessRequirement::Flag(AccessPermission::UserViewStats))
        });
        let upstream_checks = upstreams.iter().map(|upstream| {
            let upstream_id = upstream.id.clone();
            let requirement = AccessRequirement::Flag(AccessPermission::UpstreamView);
            (AccessScope::Upstream { upstream_id }, requirement)
        });
        let checks: Vec<_> = users_checks.chain(upstream_checks).collect();
        let allowed = check_many(repo, &actor, &checks)?;
        let (of_users, of_upstreams) = allowed.split_at(users.len());
        let visible_users = users.iter().zip(of_users).filter(|(_, allowed)| **allowed);
        let visible_upstreams = upstreams.iter().zip(of_upstreams).filter(|(_, allowed)| **allowed);
        Ok(Self {
            visible_user_ids: visible_users.map(|(user, _)| user.id).collect(),
            visible_upstreams: visible_upstreams.map(|(upstream, _)| upstream.id.clone()).collect(),
            actor,
            owned_keys,
            upstreams,
            users,
        })
    }

    /// Refuses a filter by keys of others.
    pub fn check_key_filter(&self, key_ids: &[String]) -> Result<(), Fault> {
        let is_owned = |id: &String| self.owned_keys.iter().any(|key| key.id == *id);
        match key_ids.iter().all(is_owned) {
            true => Ok(()),
            false => Err(not_found("Unknown filter_key_id")),
        }
    }

    pub fn sorted_user_ids(&self) -> Vec<i64> {
        let mut ids: Vec<_> = self.visible_user_ids.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn sorted_upstream_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.visible_upstreams.iter().cloned().collect();
        ids.sort_unstable_by(|left, right| compare_code_units(left, right));
        ids
    }

    /// `scope` and `metadataVisibility`. The dashboard compares the scopes as
    /// texts.
    pub fn visibility(&self, owned_keys_only: bool) -> Map<String, Value> {
        let (user_ids, upstream_ids) = (self.sorted_user_ids(), self.sorted_upstream_ids());
        let mut key_ids: Vec<_> = self.owned_keys.iter().map(|key| key.id.as_str()).collect();
        key_ids.sort_unstable_by(|left, right| compare_code_units(left, right));
        let visibility = match (owned_keys_only, self.actor.is_admin) {
            (true, _) => json!("owned-keys"),
            (_, true) => json!("all"),
            _ => json!({ "userIds": user_ids, "upstreamIds": upstream_ids }),
        };
        object(json!({
            "scope": { "actorId": self.actor.id, "ownedKeyIds": key_ids, "visibility": visibility },
            "metadataVisibility": {
                "complete": self.actor.is_admin,
                "userIds": user_ids,
                "upstreamIds": upstream_ids,
            },
        }))
    }

    /// Who the visible users and those with one of the ids are.
    pub fn users_wire(&self, revealed: &[i64]) -> Vec<Value> {
        let mut users: Vec<_> = self.users.iter().collect();
        users.retain(|user| self.visible_user_ids.contains(&user.id) || revealed.contains(&user.id));
        users.sort_by_key(|user| user.id);
        let wire = |user: &User| json!({ "id": user.id, "username": user.username });
        users.into_iter().map(wire).collect()
    }

    pub fn keys_wire(&self) -> Vec<Value> {
        keys_wire(&self.owned_keys)
    }

    pub fn upstreams_wire(&self, revealed: &HashSet<String>) -> Vec<Value> {
        let mut upstreams: Vec<_> = self.upstreams.iter().collect();
        upstreams.retain(|upstream| self.visible_upstreams.contains(&upstream.id) || revealed.contains(&upstream.id));
        upstreams.sort_by(|left, right| floway_gateway_contracts::locale_compare(&left.id, &right.id));
        let wire =
            |upstream: &StoredUpstreamMeta| json!({ "id": upstream.id, "name": upstream.name, "hue": upstream.hue });
        upstreams.into_iter().map(wire).collect()
    }

    /// Whether a record of usage is visible.
    pub fn sees(&self, key_id: &str, upstream: Option<&str>, key_to_user: &HashMap<String, i64>) -> bool {
        self.actor.is_admin
            || (self.visible_user_ids).contains(key_to_user.get(key_id).unwrap_or(&0))
            || upstream.is_some_and(|id| self.visible_upstreams.contains(id))
    }

    /// The order of the actor's keys, by name.
    pub fn key_order(&self) -> KeyOrder<'_> {
        let names = self.owned_keys.iter().map(|key| (key.id.as_str(), key.name.as_str()));
        KeyOrder(names.collect())
    }
}

pub struct KeyOrder<'k>(HashMap<&'k str, &'k str>);

impl KeyOrder<'_> {
    pub fn compare(&self, left: &str, right: &str) -> Ordering {
        let name = |id| self.0.get(id).copied().unwrap_or(id);
        compare_api_keys_by_name(name(left), left, name(right), right)
    }

    pub fn sort(&self, ids: &mut [String]) {
        ids.sort_by(|left, right| self.compare(left, right));
    }
}

pub fn keys_wire(keys: &[ApiKey]) -> Vec<Value> {
    let mut keys: Vec<_> = keys.iter().collect();
    keys.sort_by(|left, right| compare_api_keys_by_name(&left.name, &left.id, &right.name, &right.id));
    let wire = |key: &ApiKey| json!({ "id": key.id, "name": key.name, "createdAt": key.created_at });
    keys.into_iter().map(wire).collect()
}

pub fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("made as an object"),
    }
}
