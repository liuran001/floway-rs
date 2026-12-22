//! The resolver against the TypeScript one (`scripts/golden/access.mts`).

use std::collections::HashSet;

use floway_gateway_access_control::*;
use serde_json::{Map, Value, json};

fn told(resolution: &AccessResolution) -> Value {
    let decisions = resolution.decisions.iter().map(|decisions| {
        let permissions = decisions.permissions.iter().map(|(permission, decision)| {
            let by = match decision {
                PermissionDecision::Effective => 0,
                PermissionDecision::Overridden { by } => by.id,
            };
            (permission.name().to_owned(), json!(by))
        });
        json!([decisions.record_id, permissions.collect::<Map<_, _>>()])
    });
    json!({
        "values": resolution.values,
        "records": resolution.records.iter().map(|record| record.id).collect::<Vec<_>>(),
        "decisions": decisions.collect::<Vec<_>>(),
    })
}

fn sorted(ids: &HashSet<String>) -> Vec<&String> {
    let mut ids: Vec<_> = ids.iter().collect();
    ids.sort();
    ids
}

#[test]
fn resolves_like_the_typescript_server() {
    let vectors = match std::env::var("FLOWAY_ACCESS_VECTORS") {
        Ok(file) => std::fs::read_to_string(file).unwrap(),
        Err(_) => include_str!("access.generated.json").to_owned(),
    };
    let cases: Vec<Value> = serde_json::from_str(&vectors).unwrap();
    assert!(cases.len() > 50);
    for (at, case) in cases.iter().enumerate() {
        let records: Vec<AccessRecord> = serde_json::from_value(case["records"].clone()).unwrap();
        let evaluation = AccessEvaluation {
            target_groups: serde_json::from_value(case["targetGroups"].clone()).unwrap(),
            subject_user_id: case.get("subjectUserId").and_then(Value::as_i64),
        };
        let resolver = AccessResolver::new(records.clone()).unwrap();
        for check in case["checks"].as_array().unwrap() {
            let scope: AccessScope = serde_json::from_value(check["scope"].clone()).unwrap();
            let requirement = &check["requirement"];
            let requirement = match requirement.get("level") {
                Some(level) => AccessRequirement::Edit(serde_json::from_value(level.clone()).unwrap()),
                None => AccessRequirement::Flag(
                    AccessPermission::from_name(requirement["permission"].as_str().unwrap()).unwrap(),
                ),
            };
            let resolution = resolver.resolve(&scope, &evaluation);
            assert_eq!(told(&resolution), check["resolution"], "case {at}: {scope:?}");
            let satisfied = resolver.satisfies(&scope, requirement, &evaluation);
            assert_eq!(satisfied, check["satisfied"], "case {at}: {scope:?} {requirement:?}");
            let is_admin = check["isAdmin"].as_bool().unwrap();
            let effective = resolve_effective_assignments(records.clone(), &scope, &evaluation, is_admin).unwrap();
            assert_eq!(told(&effective), check["effective"], "case {at}: {scope:?}");
        }
        let plan = resolver.plan_model_use(&evaluation);
        let plan = json!({
            "globalAllowed": plan.global_allowed,
            "candidateUpstreamIds": sorted(&plan.candidate_upstream_ids),
            "deniedUpstreamIds": sorted(&plan.denied_upstream_ids),
            "upstreamsWithModelRules": sorted(&plan.upstreams_with_model_rules),
            "upstreamsWithModelGrants": sorted(&plan.upstreams_with_model_grants),
        });
        assert_eq!(plan, case["plan"], "case {at}");
    }
}
