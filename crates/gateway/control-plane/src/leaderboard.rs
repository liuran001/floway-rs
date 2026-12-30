//! The public leaderboard: what those who joined it have used, for everyone who
//! is signed in. Of this server only.
//!
//! Nobody is on it unless they say so themselves, under a name of their choice
//! or anonymously. No row says whose it is but to the account it is about.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_contracts::preferences::LeaderboardMembership;
use floway_gateway_contracts::usage_metrics::{UsageOverviewFilters, UsageOverviewRecord};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::monitoring::{OverviewBucket, UsageOverviewQuery};
use floway_gateway_runtime::{AuthMethod, Caller};
use floway_json::date::iso_string;
use floway_pricing::{BillingMetric, DecimalString, PricingError, add_decimal_strings, decimal_string_to_number};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::http::{Answer, Body, ControlPlane, Fault, Query, Service, atomically, checked, ok, refused};
use crate::schemas;
use crate::shared::monitoring::shift_hour;

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
enum Range {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[serde(rename = "all")]
    All,
}

impl Range {
    /// The first hour of what ends before `end`.
    fn start(self, end: &str) -> anyhow::Result<String> {
        let days = match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
            Self::All => return Ok("1970-01-01T00".to_owned()),
        };
        Ok(shift_hour(end, -24 * days)?)
    }

    /// For how many milliseconds what was read is told again. Everyone may ask,
    /// and reading takes the longer the more it is, in which the database has
    /// no one else served unless it has a write-ahead log.
    fn keeps_for(self) -> i64 {
        match self {
            Self::Day | Self::Week => 60_000,
            Self::Month | Self::All => 300_000,
        }
    }
}

#[derive(Deserialize)]
pub struct LeaderboardQuery {
    range: Range,
}

#[derive(Deserialize)]
pub struct MembershipBody(LeaderboardMembership);

checked! {
    LeaderboardQuery: schemas::leaderboard_query(),
    MembershipBody: schemas::leaderboard_membership_body(),
}

#[derive(Clone, Serialize)]
struct Usage {
    requests: i64,
    tokens: DecimalString,
    cost: Option<DecimalString>,
}

type UsageByUser = HashMap<i64, Usage>;

/// What everyone used, by range, with when it was read. Who is on the
/// leaderboard is read anew each time.
#[derive(Default)]
pub struct LeaderboardUsage(Mutex<HashMap<Range, (i64, Arc<UsageByUser>)>>);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    /// `None` for an anonymous one.
    name: Option<String>,
    is_self: bool,
    #[serde(flatten)]
    usage: Usage,
}

/// An API key stands for no one at a dashboard.
fn check_session(caller: &Caller) -> Result<(), Fault> {
    match caller.method() {
        AuthMethod::ApiKey => Err(refused(
            StatusCode::UNAUTHORIZED,
            "The leaderboard requires a signed-in dashboard session",
        )),
        _ => Ok(()),
    }
}

/// Those on the leaderboard. Disabled accounts are off it for as long.
fn members(repo: Ctx<'_>) -> anyhow::Result<HashMap<i64, LeaderboardMembership>> {
    let preferences = repo.user_preferences().list_all()?.into_iter();
    let mut joined: HashMap<_, _> = preferences
        .filter_map(|row| Some((row.user_id, row.preferences.leaderboard?)))
        .collect();
    if !joined.is_empty() {
        let users = repo.users().list()?.into_iter();
        let enabled: Vec<i64> = users
            .filter(|user| user.enabled != Some(false))
            .map(|user| user.id)
            .collect();
        joined.retain(|id, _| enabled.contains(id));
    }
    Ok(joined)
}

/// Nobody may go by the name of someone else, be it that of an account or one
/// on the leaderboard.
fn check_name(repo: Ctx<'_>, id: i64, name: &str) -> Result<(), Fault> {
    let name = name.to_lowercase();
    let users = repo.users().list()?.into_iter();
    let usernames = users.filter(|user| user.id != id).map(|user| user.username);
    let others = repo.user_preferences().list_all()?.into_iter();
    let shown = others
        .filter(|row| row.user_id != id)
        .filter_map(|row| row.preferences.leaderboard?.name);
    match usernames.chain(shown).any(|taken| taken.to_lowercase() == name) {
        true => Err(refused(StatusCode::CONFLICT, "That name is already taken.")),
        false => Ok(()),
    }
}

/// The tokens of a record as the dashboard adds them up: those of audio are
/// not among them.
fn tokens(record: &UsageOverviewRecord) -> Result<DecimalString, PricingError> {
    let mut counted = record.metrics.iter().filter(|row| match row.metric {
        BillingMetric::InputTokens
        | BillingMetric::InputCacheReadTokens
        | BillingMetric::InputCacheWriteTokens
        | BillingMetric::InputCacheWrite1hTokens
        | BillingMetric::InputImageTokens
        | BillingMetric::OutputTokens
        | BillingMetric::OutputImageTokens => true,
        BillingMetric::InputAudioTokens | BillingMetric::InputAudioSeconds | BillingMetric::RerankSearches => false,
    });
    counted.try_fold(DecimalString::from("0"), |sum, row| {
        add_decimal_strings(&sum, &row.quantity)
    })
}

/// What everyone used from `start` until `end`, whichever upstreams served it.
fn read_usage(repo: Ctx<'_>, start: String, end: String) -> anyhow::Result<UsageByUser> {
    let mut buckets = repo.usage().query_overview(&UsageOverviewQuery {
        actor_user_id: 0,
        is_admin: true,
        visible_user_ids: Vec::new(),
        visible_upstreams: Vec::new(),
        hides_upstreams: false,
        start,
        end,
        owned_keys_only: false,
        filters: UsageOverviewFilters::default(),
        bucket: OverviewBucket::All,
        hourly_buckets: Vec::new(),
    })?;
    // Of a single bucket at most.
    let used = buckets.pop().map(|bucket| bucket.axes.user_id).unwrap_or_default();
    let used = used.into_iter().map(|record| {
        let usage = Usage {
            requests: record.requests,
            tokens: tokens(&record)?,
            cost: record.cost,
        };
        Ok((record.group.parse()?, usage))
    });
    used.collect()
}

impl LeaderboardUsage {
    /// What everyone used in `range`, as of up to `range.keeps_for()` ago.
    async fn of(&self, control_plane: &ControlPlane, range: Range) -> Result<Arc<UsageByUser>, Fault> {
        // Held while reading, so that those who ask meanwhile wait for the
        // answer instead of asking the database too.
        let mut known = self.0.lock().await;
        let now = control_plane.repo.now_ms();
        if let Some((read_at, usage)) = known.get(&range)
            && (0..range.keeps_for()).contains(&(now - read_at))
        {
            return Ok(Arc::clone(usage));
        }
        let mut now_hour = iso_string(now);
        now_hour.truncate(13);
        let end = shift_hour(&now_hour, 1).map_err(anyhow::Error::from)?;
        let start = range.start(&end)?;
        let read = control_plane.repo.read(move |repo| read_usage(repo, start, end));
        let usage = Arc::new(read.await?);
        known.insert(range, (now, Arc::clone(&usage)));
        Ok(usage)
    }
}

/// The rows of those among `members` who used anything, best first.
fn entries(
    caller_id: i64,
    members: HashMap<i64, LeaderboardMembership>,
    usage: &UsageByUser,
) -> Result<Vec<Entry>, PricingError> {
    let mut ranked = Vec::with_capacity(members.len());
    for (user_id, member) in members {
        let Some(usage) = usage.get(&user_id) else { continue };
        let entry = Entry {
            name: member.name,
            is_self: user_id == caller_id,
            usage: usage.clone(),
        };
        ranked.push((decimal_string_to_number(&usage.tokens)?, entry));
    }
    // Never in the order of the accounts, which would tell something of them.
    ranked.sort_by(|(left, one), (right, other)| {
        let by_tokens = right.total_cmp(left);
        by_tokens
            .then_with(|| other.usage.requests.cmp(&one.usage.requests))
            .then_with(|| one.name.cmp(&other.name))
    });
    Ok(ranked.into_iter().map(|(_, entry)| entry).collect())
}

pub async fn get(
    State(control_plane): Service,
    caller: Caller,
    Query(LeaderboardQuery { range }): Query<LeaderboardQuery>,
) -> Answer {
    check_session(&caller)?;
    let id = caller.user.id;
    let usage = control_plane.leaderboard.of(&control_plane, range).await?;
    let board = control_plane.repo.read(move |repo| {
        let membership = repo.user_preferences().get(id)?.leaderboard;
        let entries = entries(id, members(repo)?, &usage)?;
        Ok(json!({ "membership": membership, "entries": entries }))
    });
    ok(&board.await?)
}

async fn save(control_plane: ControlPlane, caller: Caller, membership: Option<LeaderboardMembership>) -> Answer {
    check_session(&caller)?;
    let id = caller.user.id;
    let saved = control_plane.call(move |repo| {
        atomically(repo, || {
            if let Some(name) = membership.as_ref().and_then(|membership| membership.name.as_deref()) {
                check_name(repo, id, name)?;
            }
            let mut preferences = repo.user_preferences().get(id)?;
            preferences.leaderboard = membership;
            repo.user_preferences().save(id, &preferences)?;
            Ok(json!({ "membership": preferences.leaderboard }))
        })
    });
    ok(&saved.await?)
}

/// Joins the leaderboard, or changes the name there.
pub async fn join(
    State(control_plane): Service,
    caller: Caller,
    Body(MembershipBody(membership)): Body<MembershipBody>,
) -> Answer {
    save(control_plane, caller, Some(membership)).await
}

pub async fn leave(State(control_plane): Service, caller: Caller) -> Answer {
    save(control_plane, caller, None).await
}
