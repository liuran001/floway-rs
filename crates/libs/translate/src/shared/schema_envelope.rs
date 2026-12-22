//! Port of `shared/tool-schema-envelope.ts`.
//!
//! Messages, GenerateContent and Chat Completions take a schema that combines
//! others anywhere but at the root of a tool's parameters. Such a schema goes
//! one level down, as the only property of the root.
//!
//! <https://platform.claude.com/docs/en/agents-and-tools/tool-use/implement-tool-use#specifying-client-tools>
//! <https://ai.google.dev/api/caching#FunctionDeclaration>
//! <https://developers.openai.com/api/docs/guides/structured-outputs#root-objects-must-not-be-anyof-and-must-be-an-object>

use std::collections::HashSet;

use floway_json::{Json, JsonObject, ObjectExt, SpilledTextError, json, json_object, parse};

use super::parse_object;
use crate::compose::Piece;
use crate::error::TranslateError;
use crate::ir::input::{AssistantItem, CallInput, RequestHeader, ToolKind};

pub(crate) const ENVELOPE_KEY: &str = "arguments";
const ENVELOPE_POINTER: &str = "#/properties/arguments";
const UNION_COMBINATORS: [&str; 2] = ["oneOf", "anyOf"];

fn has_root_combinator(schema: &JsonObject) -> bool {
    let is_list = |key: &&str| schema.get(*key).is_some_and(|value| value.as_array().is_some());
    ["oneOf", "anyOf", "allOf"].iter().any(is_list)
}

/// Rewrites the local references of a schema and those in it.
///
/// Subschema positions are those of draft 2020-12 and draft-07:
/// <https://json-schema.org/draft/2020-12/schema>
/// <https://json-schema.org/draft-07/schema>
fn map_references(
    node: &JsonObject,
    rebase: bool,
    on_reference: &mut dyn FnMut(&str) -> String,
) -> Result<JsonObject, TranslateError> {
    // A reference in a schema with its own $id is relative to that.
    let rebase = rebase && node.get("$id").and_then(Json::as_str).is_none();
    let mut visit = |value: &Json| match value.as_object() {
        Some(child) => map_references(child, rebase, on_reference).map(Json::from),
        None => Ok(value.clone()),
    };
    let mut out = JsonObject::with_capacity(node.len());
    for (keyword, value) in node {
        let value = match (keyword.as_str(), value) {
            ("$recursiveRef" | "$recursiveAnchor" | "$dynamicRef" | "$dynamicAnchor", _) => {
                return Err(TranslateError::input(
                    "Cannot translate a tool schema with a root combinator and dynamic recursive references.",
                ));
            }
            (
                "$defs" | "definitions" | "dependencies" | "dependentSchemas" | "patternProperties" | "properties",
                Json::Object(children),
            ) => {
                let child = |(name, child): (&String, _)| Ok((name.clone(), visit(child)?));
                children
                    .iter()
                    .map(child)
                    .collect::<Result<JsonObject, TranslateError>>()?
                    .into()
            }
            ("oneOf" | "anyOf" | "allOf" | "items" | "prefixItems", Json::Array(items)) => {
                items.iter().map(&mut visit).collect::<Result<Vec<_>, _>>()?.into()
            }
            (
                "additionalItems"
                | "additionalProperties"
                | "contains"
                | "contentSchema"
                | "else"
                | "if"
                | "items"
                | "not"
                | "propertyNames"
                | "then"
                | "unevaluatedItems"
                | "unevaluatedProperties",
                value,
            ) => visit(value)?,
            _ => value.clone(),
        };
        out.insert(keyword.clone(), value);
    }
    if let (true, Some(reference)) = (rebase, node.get("$ref").and_then(Json::as_str)) {
        out.set("$ref", on_reference(reference));
    }
    Ok(out)
}

fn rebase_reference(reference: &str) -> String {
    match reference.strip_prefix('#') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{ENVELOPE_POINTER}{rest}"),
        _ => reference.to_owned(),
    }
}

fn string_list(value: Option<&Json>) -> Option<&[Json]> {
    value?
        .as_array()
        .filter(|items| items.iter().all(|item| item.as_str().is_some()))
}

/// Adds the object type a branch had from the schema around it.
fn typed_branch(branch: &Json) -> Json {
    match branch.as_object() {
        Some(schema)
            if schema.get("$ref").and_then(Json::as_str).is_none()
                && !schema.contains_key("type")
                && !has_root_combinator(schema) =>
        {
            json!({ "type": "object", ..schema })
        }
        _ => branch.clone(),
    }
}

/// `pushObjectConstraintsIntoBranch`.
fn constrain_branch(branch: &Json, shared: &JsonObject) -> Json {
    if branch.as_bool() == Some(true) {
        return shared.clone().into();
    }
    let Some(schema) = branch.as_object() else {
        return branch.clone();
    };
    if schema.get("$ref").and_then(Json::as_str).is_some()
        || has_root_combinator(schema)
        || schema.get("type").is_some_and(|kind| kind.as_str() != Some("object"))
    {
        return json!({ "allOf": json!([shared.clone(), branch]) });
    }
    let own_properties = schema.get("properties").and_then(Json::as_object);
    let properties = match shared.get("properties").and_then(Json::as_object) {
        None => own_properties.cloned(),
        Some(properties) => {
            let mut merged = properties.clone();
            for (name, property) in own_properties.into_iter().flatten() {
                match merged.get(name) {
                    None => merged.set(name, property),
                    Some(known) if known != property => {
                        let both = json!({ "allOf": json!([known, property]) });
                        merged.set(name, both);
                    }
                    Some(_) => {}
                }
            }
            Some(merged)
        }
    };
    let lists = (string_list(shared.get("required")), string_list(schema.get("required")));
    let required = (lists.0.is_some() || lists.1.is_some()).then(|| {
        let mut names = Vec::<Json>::new();
        for name in lists.0.into_iter().chain(lists.1).flatten() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    });
    let additional =
        merge_additional_properties(shared.get("additionalProperties"), schema.get("additionalProperties"));
    let mut out = schema.clone();
    out.set("type", "object");
    if let Some(properties) = properties {
        out.set("properties", properties);
    }
    if let Some(required) = required {
        out.set("required", required);
    }
    if let Some(additional) = additional {
        out.set("additionalProperties", additional);
    }
    out.into()
}

fn merge_additional_properties(parent: Option<&Json>, child: Option<&Json>) -> Option<Json> {
    let (Some(parent), Some(child)) = (parent, child) else {
        return parent.or(child).cloned();
    };
    Some(match (parent.as_bool(), child.as_bool()) {
        (Some(false), _) | (_, Some(false)) => false.into(),
        (Some(true), _) => child.clone(),
        (_, Some(true)) => parent.clone(),
        _ if parent == child => parent.clone(),
        _ => json!({ "allOf": json!([parent, child]) }),
    })
}

/// `normalizeEnvelopedCombinator`. Endpoints backed by Gemini reject an `anyOf`
/// beside a `type` or `properties`, inside the envelope too, so these move into
/// what is combined.
/// <https://github.com/googleapis/python-genai/issues/1578>
fn normalize(schema: &JsonObject) -> Result<JsonObject, TranslateError> {
    let has_object_type = schema.get("type").and_then(Json::as_str) == Some("object");
    let properties = schema.get("properties").and_then(Json::as_object);
    let required = string_list(schema.get("required"));
    let has_additional = schema.contains_key("additionalProperties");

    let has_properties = properties.is_some_and(|properties| !properties.is_empty());
    let some_required = required.filter(|required| !required.is_empty());
    let constrains = has_properties || some_required.is_some() || has_additional;
    let has_all_of = schema.get("allOf").is_some_and(|value| value.as_array().is_some());
    let union = UNION_COMBINATORS.into_iter().find(|key| {
        let branches = schema.get(*key).and_then(Json::as_array);
        branches.is_some_and(|branches| !branches.is_empty())
    });
    let has_siblings = has_object_type || properties.is_some() || required.is_some() || has_additional;
    let normalizes = has_siblings && (!constrains || has_all_of || union.is_some());

    // References to the properties that move need a place to refer to.
    let definition = (normalizes && has_properties).then(|| {
        let taken = |key: &str| schema.get("$defs").is_some_and(|defs| defs.get(key).is_some());
        let base = "envelopedRootObject";
        if !taken(base) {
            return base.to_owned();
        }
        let mut names = (2..).map(|suffix| format!("{base}_{suffix}"));
        names.find(|name| !taken(name)).unwrap_or_default()
    });
    let mut refers_to_properties = false;
    let relocated = map_references(schema, true, &mut |reference| {
        if let Some(definition) = &definition
            && (reference == "#/properties" || reference.starts_with("#/properties/"))
        {
            refers_to_properties = true;
            return format!("{ENVELOPE_POINTER}/$defs/{definition}{}", &reference[1..]);
        }
        rebase_reference(reference)
    })?;
    if !normalizes {
        return Ok(relocated);
    }

    let shared = json_object! {
        "type": "object",
        "properties"?: relocated.get("properties").filter(|_| has_properties),
        "required"?: some_required.map(<[Json]>::to_vec),
        "additionalProperties"?: relocated.get("additionalProperties"),
    };
    let mut stripped = relocated.clone();
    stripped.retain(|key, _| {
        !(key == "type" && has_object_type
            || key == "properties" && properties.is_some()
            || key == "required" && required.is_some()
            || key == "additionalProperties")
    });
    if let Some(definition) = definition.filter(|_| refers_to_properties) {
        let mut definitions = match relocated.get("$defs") {
            Some(Json::Object(definitions)) => (**definitions).clone(),
            _ => JsonObject::new(),
        };
        definitions.set(&definition, shared.clone());
        stripped.set("$defs", definitions);
    }

    let branches = |key: &str| relocated.get(key).and_then(Json::as_array).unwrap_or_default();
    let combined = if has_all_of {
        let mut all: Vec<Json> = match has_object_type {
            true => branches("allOf").iter().map(typed_branch).collect(),
            false => branches("allOf").to_vec(),
        };
        if constrains {
            all.insert(0, shared.into());
        }
        Some(("allOf", all))
    } else {
        union.map(|union| {
            let branches = branches(union).iter();
            let branches = match (constrains, has_object_type) {
                (true, _) => branches.map(|branch| constrain_branch(branch, &shared)).collect(),
                (false, true) => branches.map(typed_branch).collect(),
                (false, false) => branches.cloned().collect(),
            };
            (union, branches)
        })
    };
    if let Some((key, branches)) = combined {
        stripped.set(key, branches);
    }
    Ok(stripped)
}

fn envelope_schema(schema: &JsonObject) -> Result<Json, TranslateError> {
    Ok(json!({
        "type": "object",
        "properties": json!({ "arguments": normalize(schema)? }),
        "required": json!([ENVELOPE_KEY]),
        "additionalProperties": false,
    }))
}

fn envelope_arguments(input: Option<&str>) -> Result<String, SpilledTextError> {
    let arguments = match input {
        None => json!({}),
        Some(input) => parse_object(input).unwrap_or_else(|_| json!({ "raw_arguments": input })),
    };
    json!({ "arguments": arguments }).stringify()
}

/// `unwrapToolArguments`: the arguments in an envelope, or what there is when
/// the model left it out, and whether they are an object from an envelope.
pub(crate) fn unwrap_arguments(wrapped: &str) -> Result<(String, bool), SpilledTextError> {
    Ok(
        match parse(wrapped).ok().as_ref().and_then(|value| value.get(ENVELOPE_KEY)) {
            Some(arguments) => (arguments.stringify()?, arguments.as_object().is_some()),
            None => (wrapped.to_owned(), false),
        },
    )
}

/// `envelopeRootToolSchemas`: returns the names of the functions it wrapped.
pub(crate) fn envelope_tools(
    request: &mut RequestHeader,
    pieces: &mut [Piece],
) -> Result<HashSet<String>, TranslateError> {
    let mut names = HashSet::new();
    for tool in &mut request.tools {
        let Some(Json::Object(schema)) = tool
            .parameters
            .as_ref()
            .filter(|_| tool.selector.kind == ToolKind::Function)
        else {
            continue;
        };
        if has_root_combinator(schema) {
            tool.parameters = Some(envelope_schema(schema)?);
            names.insert(tool.selector.name.clone());
        }
    }
    for piece in pieces {
        let Piece::Assistant(items) = piece else { continue };
        for item in items {
            if let AssistantItem::Call(call) = item
                && names.contains(&call.name)
                && let CallInput::Function(arguments) = &mut call.input
            {
                *arguments = Some(envelope_arguments(arguments.as_deref())?);
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `scripts/golden/tool-schemas.mts`.
    #[test]
    fn envelopes_are_those_of_typescript() {
        let vectors = match std::env::var("FLOWAY_TOOL_SCHEMA_VECTORS") {
            Ok(path) => std::fs::read_to_string(path).unwrap(),
            Err(_) => include_str!("../../tests/tool-schemas.generated.json").to_owned(),
        };
        let vectors = parse(&vectors).unwrap();
        let cases = |name: &str| vectors.get(name).and_then(Json::as_array).unwrap();
        let text = |value: &Json| value.as_str().unwrap().to_owned();
        for case in cases("enveloped") {
            let [schema, expected] = case.as_array().unwrap() else {
                panic!("a schema and its envelope")
            };
            let schema = text(schema);
            let ours = envelope_schema(parse(&schema).unwrap().as_object().unwrap());
            match (ours, expected.get("value")) {
                (Ok(envelope), Some(value)) => assert_eq!(envelope.stringify().unwrap(), text(value), "{schema}"),
                (Err(_), None) => assert!(expected.get("inputError").is_some()),
                (ours, _) => panic!("{ours:?} for {schema}"),
            }
        }
        for case in cases("unwrapped") {
            let [wrapped, expected] = case.as_array().unwrap() else {
                panic!("arguments and what is in them")
            };
            let (json, is_object) = unwrap_arguments(&text(wrapped)).unwrap();
            assert_eq!(json, text(expected.get("json").unwrap()));
            assert_eq!(Some(is_object), expected.get("objectArgument").and_then(Json::as_bool));
        }
    }
}
