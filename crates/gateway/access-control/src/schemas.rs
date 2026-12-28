//! Port of `gateway/access-control/src/schemas.ts`.

use floway_schema::{Schema, boolean, number, object, one_of, strict_object, string, tagged_union};
use serde_json::Value;

use crate::types::{compile_model_regex, validate_access_record_input};

fn positive_integer() -> Schema {
    number().int().positive()
}

/// `accessPrincipalSchema`.
pub fn access_principal() -> Schema {
    tagged_union(
        "kind",
        vec![
            (
                "user",
                object(vec![("kind", one_of(&["user"])), ("id", positive_integer())]),
            ),
            (
                "group",
                object(vec![("kind", one_of(&["group"])), ("id", positive_integer())]),
            ),
        ],
    )
}

/// `modelPatternSchema`.
pub fn model_pattern() -> Schema {
    let pattern = |kind: &'static str| object(vec![("kind", one_of(&[kind])), ("value", string().min_length(1))]);
    tagged_union(
        "kind",
        vec![
            ("exact", pattern("exact")),
            (
                "regex",
                pattern("regex").check(|value| {
                    let source = value["value"].as_str().unwrap_or_default();
                    compile_model_regex(source).err().map(|error| error.0)
                }),
            ),
        ],
    )
}

type Members = Vec<(&'static str, Schema)>;

fn target_scopes() -> Members {
    vec![
        ("upstreams", object(vec![("kind", one_of(&["upstreams"]))])),
        (
            "upstream",
            object(vec![
                ("kind", one_of(&["upstream"])),
                ("upstreamId", string().min_length(1)),
            ]),
        ),
        (
            "upstreamModel",
            object(vec![
                ("kind", one_of(&["upstreamModel"])),
                ("upstreamId", string().min_length(1)),
                ("model", model_pattern()),
            ]),
        ),
        (
            "upstreamGroup",
            object(vec![
                ("kind", one_of(&["upstreamGroup"])),
                ("upstreamGroupId", string().min_length(1)),
            ]),
        ),
        (
            "upstreamGroupModel",
            object(vec![
                ("kind", one_of(&["upstreamGroupModel"])),
                ("upstreamGroupId", string().min_length(1)),
                ("model", model_pattern()),
            ]),
        ),
        ("users", object(vec![("kind", one_of(&["users"]))])),
        (
            "user",
            object(vec![("kind", one_of(&["user"])), ("userId", positive_integer())]),
        ),
        ("groups", object(vec![("kind", one_of(&["groups"]))])),
        (
            "group",
            object(vec![("kind", one_of(&["group"])), ("groupId", positive_integer())]),
        ),
    ]
}

/// `accessTargetScopeSchema`.
pub fn access_target_scope() -> Schema {
    tagged_union("kind", target_scopes())
}

/// `accessScopeSchema`: a target, or the subject's own account.
pub fn access_scope() -> Schema {
    let mut members = vec![("self", object(vec![("kind", one_of(&["self"]))]))];
    members.extend(target_scopes());
    tagged_union("kind", members)
}

/// `accessValuesSchema`.
pub fn access_values() -> Schema {
    strict_object(vec![
        ("Model.Use", boolean().optional()),
        ("Upstream.View", boolean().optional()),
        ("Upstream.Edit", one_of(&["off", "models", "full"]).optional()),
        ("Upstream.Create", boolean().optional()),
        ("User.ViewStats", boolean().optional()),
        ("Permission.View", boolean().optional()),
    ])
}

/// `accessRecordInputSchema`.
pub fn access_record_input() -> Schema {
    strict_object(vec![
        ("principal", access_principal()),
        ("scope", access_scope()),
        ("sortOrder", number().int().non_negative()),
        ("values", access_values()),
    ])
    .check(|record: &Value| match serde_json::from_value(record.clone()) {
        Ok(input) => validate_access_record_input(&input).err().map(|error| error.0),
        Err(error) => Some(error.to_string()),
    })
}
