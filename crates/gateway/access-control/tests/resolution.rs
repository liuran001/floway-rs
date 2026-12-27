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
        let resolver = AccessResolver::new(records.clone(), UpstreamGroups::new()).unwrap();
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
            let effective =
                resolve_effective_assignments(records.clone(), UpstreamGroups::new(), &scope, &evaluation, is_admin)
                    .unwrap();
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

/// Rules about groups of upstreams, which the TypeScript server does not have.
mod upstream_groups {
    use super::*;

    fn access(rules: &[(Value, Value)]) -> AccessResolver {
        let records = rules.iter().enumerate().map(|(at, (scope, values))| AccessRecord {
            id: at as i64 + 1,
            principal: AccessPrincipal::User { id: 7 },
            scope: serde_json::from_value(scope.clone()).unwrap(),
            sort_order: at as i64,
            values: serde_json::from_value(values.clone()).unwrap(),
            created_at: String::new(),
            updated_at: String::new(),
        });
        let groups = [("a1", "a"), ("a2", "a"), ("b1", "b")];
        let groups = groups.map(|(upstream, group)| (upstream.to_owned(), group.to_owned()));
        AccessResolver::new(records.collect(), groups.into()).unwrap()
    }

    fn may_use(access: &AccessResolver, upstream: &str, model: &str) -> bool {
        let scope = AccessScope::UpstreamModel {
            upstream_id: upstream.to_owned(),
            model: ModelPattern::Exact {
                value: model.to_owned(),
            },
        };
        let requirement = AccessRequirement::Flag(AccessPermission::ModelUse);
        access.satisfies(&scope, requirement, &AccessEvaluation::default())
    }

    fn group(id: &str) -> Value {
        json!({ "kind": "upstreamGroup", "upstreamGroupId": id })
    }

    fn group_model(id: &str, pattern: &str) -> Value {
        let model = json!({ "kind": "regex", "value": pattern });
        json!({ "kind": "upstreamGroupModel", "upstreamGroupId": id, "model": model })
    }

    fn upstream(id: &str) -> Value {
        json!({ "kind": "upstream", "upstreamId": id })
    }

    fn uses(allowed: bool) -> Value {
        json!({ "Model.Use": allowed })
    }

    #[test]
    fn a_group_speaks_for_its_upstreams() {
        let access = access(&[(group("a"), uses(true))]);
        let allowed = ["a1", "a2", "b1", "alone"].map(|id| may_use(&access, id, "m"));
        assert_eq!(allowed, [true, true, false, false]);
        let plan = access.plan_model_use(&AccessEvaluation::default());
        assert!(!plan.global_allowed);
        assert_eq!(sorted(&plan.candidate_upstream_ids), ["a1", "a2"]);
    }

    #[test]
    fn a_group_outranks_all_upstreams_and_one_upstream_its_group() {
        let access = access(&[
            (json!({ "kind": "upstreams" }), uses(true)),
            (group("a"), uses(false)),
            (upstream("a2"), uses(true)),
        ]);
        let allowed = ["a1", "a2", "b1", "alone"].map(|id| may_use(&access, id, "m"));
        assert_eq!(allowed, [false, true, true, true]);
        let plan = access.plan_model_use(&AccessEvaluation::default());
        assert!(plan.global_allowed);
        assert_eq!(sorted(&plan.denied_upstream_ids), ["a1"]);
    }

    #[test]
    fn models_of_a_group() {
        let access = access(&[
            (group_model("a", "^gpt"), uses(true)),
            (group_model("a", "."), uses(false)),
            (upstream("a2"), uses(false)),
        ]);
        assert!(may_use(&access, "a1", "gpt-5"));
        assert!(!may_use(&access, "a1", "claude"));
        // Taken out of what its group is allowed.
        assert!(!may_use(&access, "a2", "gpt-5"));
        let plan = access.plan_model_use(&AccessEvaluation::default());
        assert_eq!(sorted(&plan.upstreams_with_model_rules), ["a1", "a2"]);
        assert_eq!(sorted(&plan.candidate_upstream_ids), ["a1", "a2"]);
    }
}
