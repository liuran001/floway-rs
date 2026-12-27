//! Which upstreams may answer a request for a model. Port of
//! `gateway/catalog/src/upstreams/resolution.ts`, with the groups of upstreams
//! that this server has: one may spread its requests at random.

use std::collections::HashMap;
use std::sync::Arc;

use floway_gateway_access_control::UpstreamGroups;
use floway_gateway_contracts::aliases::{AliasRules, AliasSelection};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::upstreams::ResolvedUpstreamModelMatch;
use floway_gateway_repo::users::User;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::UpstreamSnapshot;

use crate::addressable::ModelUse;
use crate::alias::targets_of;

#[derive(Debug, Clone)]
pub struct GatewayModelCandidate {
    pub upstream: Arc<UpstreamSnapshot>,
    pub model: Arc<UpstreamModel>,
    /// Those of the alias target the model was found through.
    pub rules: Option<Arc<AliasRules>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ModelQuery<'q> {
    pub subject: &'q User,
    /// `None` admits every upstream, in the configured order.
    pub upstream_ids: Option<&'q [String]>,
    pub randomize_upstreams: bool,
    pub model: &'q str,
    pub kind: ModelKind,
}

#[derive(Debug, Clone, Default)]
pub struct ModelCandidates {
    pub candidates: Vec<GatewayModelCandidate>,
    /// Whether the model exists for the caller, if only in another kind.
    pub saw_model: bool,
}

/// Fisher-Yates.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "lists are short, and the product is below their length"
)]
fn shuffle<T>(repo: Ctx<'_>, items: &mut [T]) {
    for last in (1..items.len()).rev() {
        // `Math.random()`: 53 random bits.
        let random = (u64::from_le_bytes(repo.random_bytes()) >> 11) as f64 / (1_u64 << 53) as f64;
        items.swap(last, (random * (last + 1) as f64) as usize);
    }
}

/// Lets the upstreams of each group in `random` trade places with one another,
/// so that the group keeps its place among the others.
fn shuffle_within_groups(repo: Ctx<'_>, random: &UpstreamGroups, upstreams: &mut [Vec<GatewayModelCandidate>]) {
    let mut places: HashMap<&String, Vec<usize>> = HashMap::new();
    for (place, upstream) in upstreams.iter().enumerate() {
        if let Some(group) = random.get(&upstream[0].upstream.id) {
            places.entry(group).or_default().push(place);
        }
    }
    for places in places.into_values() {
        let mut members: Vec<_> = places
            .iter()
            .map(|&place| std::mem::take(&mut upstreams[place]))
            .collect();
        shuffle(repo, &mut members);
        for (place, member) in places.into_iter().zip(members) {
            upstreams[place] = member;
        }
    }
}

/// `buildTargetCandidates`: the matches of one model id, those of an upstream
/// together.
fn add_candidates(
    repo: Ctx<'_>,
    query: &ModelQuery<'_>,
    random: &UpstreamGroups,
    snapshots: &mut HashMap<String, Arc<UpstreamSnapshot>>,
    matches: &[Match],
    rules: Option<&Arc<AliasRules>>,
    out: &mut ModelCandidates,
) {
    out.saw_model |= !matches.is_empty();
    let mut groups: Vec<Vec<GatewayModelCandidate>> = Vec::new();
    for found in matches.iter().filter(|found| found.model.kind == query.kind) {
        let record = &found.upstream;
        let snapshot = || Arc::new(UpstreamSnapshot::new(&record.record, record.version));
        let candidate = GatewayModelCandidate {
            upstream: snapshots.entry(record.id.clone()).or_insert_with(snapshot).clone(),
            model: found.model.clone(),
            rules: rules.cloned(),
        };
        match groups.iter_mut().find(|group| group[0].upstream.id == record.id) {
            Some(group) => group.push(candidate),
            None => groups.push(vec![candidate]),
        }
    }
    if query.randomize_upstreams {
        shuffle(repo, &mut groups);
    } else {
        shuffle_within_groups(repo, random, &mut groups);
    }
    for candidate in groups.into_iter().flatten() {
        let is_same = |known: &GatewayModelCandidate| {
            known.model.id == candidate.model.id
                && known.upstream.id == candidate.upstream.id
                && known.rules == candidate.rules
        };
        // Two targets of an alias may name one model.
        if rules.is_none() || !out.candidates.iter().any(is_same) {
            out.candidates.push(candidate);
        }
    }
}

struct Match {
    input_id: String,
    upstream: Arc<floway_gateway_repo::upstreams::StoredUpstreamRecord>,
    model: Arc<UpstreamModel>,
}

/// `enumerateModelCandidates`: what may answer, in the order to try.
pub fn enumerate_model_candidates(repo: Ctx<'_>, query: &ModelQuery<'_>) -> anyhow::Result<ModelCandidates> {
    let mut out = ModelCandidates::default();
    if query.upstream_ids.is_some_and(<[_]>::is_empty) {
        return Ok(out);
    }
    let alias = repo.model_aliases().get_by_name(query.model)?;
    let targets = alias.as_ref().map(targets_of).transpose()?;
    let targets = targets.map(|targets| {
        let targets = targets.into_iter();
        let mut targets: Vec<_> = targets
            .map(|target| (target.target_model_id, Arc::new(target.rules)))
            .collect();
        if alias
            .as_ref()
            .is_some_and(|alias| alias.selection == AliasSelection::Random)
        {
            shuffle(repo, &mut targets);
        }
        targets
    });
    let ids: Vec<String> = match &targets {
        None => vec![query.model.to_owned()],
        Some(targets) => targets.iter().map(|(id, _)| id.clone()).collect(),
    };
    let mut matches = repo.upstream_models().resolve(&ids, query.upstream_ids)?;
    if matches.is_empty() {
        return Ok(out);
    }
    if !query.subject.is_admin {
        let model_use = ModelUse::of(repo, query.subject)?;
        let mut allowed: HashMap<(String, String), bool> = HashMap::new();
        matches.retain(|found| {
            let key = (found.upstream.id.clone(), found.matched_input_id.clone());
            let allows = || model_use.allows(&found.upstream.id, &found.matched_input_id);
            *allowed.entry(key).or_insert_with(allows)
        });
    }
    if matches.is_empty() {
        return Ok(out);
    }
    if alias.is_some_and(|alias| alias.kind != query.kind) {
        out.saw_model = true;
        return Ok(out);
    }

    let matches = matches.into_iter().map(|found: ResolvedUpstreamModelMatch| Match {
        input_id: found.matched_input_id,
        upstream: found.upstream,
        model: Arc::new(found.model),
    });
    let random = repo.upstream_groups().random_by_upstream()?;
    let mut snapshots = HashMap::new();
    let Some(targets) = targets else {
        let matches: Vec<_> = matches.collect();
        add_candidates(repo, query, &random, &mut snapshots, &matches, None, &mut out);
        return Ok(out);
    };
    let mut by_id: HashMap<String, Vec<Match>> = HashMap::new();
    for found in matches {
        by_id.entry(found.input_id.clone()).or_default().push(found);
    }
    for (id, rules) in &targets {
        let matches = by_id.get(id).map_or(&[][..], Vec::as_slice);
        add_candidates(repo, query, &random, &mut snapshots, matches, Some(rules), &mut out);
    }
    Ok(out)
}
