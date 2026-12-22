//! Replays `lowering.generated.json`, the vectors `scripts/golden/lowering.mts`
//! draws from the TypeScript implementation. `FLOWAY_LOWERING_VECTORS` names
//! another file of them.

mod common;

use common::{AMBIENT, Failures, describe, list, text, told_like};
use floway_json::{Json, json_object};
use floway_platform::FileStore;
use floway_translate::TranslateError;
use floway_translate::lowering::{
    StreamRestorer, lower_agent_messages, lower_chat_custom_tools, lower_responses_custom_tools,
    lower_standalone_tool_outputs,
};

type Lowered = Option<(Json, Option<Box<dyn StreamRestorer>>)>;

fn lower(kind: &str, payload: &Json, files: &FileStore) -> Result<Lowered, TranslateError> {
    fn boxed(restorer: impl StreamRestorer + 'static) -> Option<Box<dyn StreamRestorer>> {
        Some(Box::new(restorer))
    }
    Ok(match kind {
        "chatCustomTools" => {
            lower_chat_custom_tools(payload, files)?.map(|(payload, restorer)| (payload, boxed(restorer)))
        }
        "responsesCustomTools" => {
            lower_responses_custom_tools(payload, files, AMBIENT)?.map(|(payload, restorer)| (payload, boxed(restorer)))
        }
        "agentMessages" => lower_agent_messages(payload)?.map(|payload| (payload, None)),
        "standaloneToolOutputs" => lower_standalone_tool_outputs(payload)?.map(|payload| (payload, None)),
        kind => panic!("no such lowering: {kind}"),
    })
}

#[test]
fn lowers_and_restores() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = common::vectors("FLOWAY_LOWERING_VECTORS", include_str!("lowering.generated.json"));
    let vectors = vectors.as_array().unwrap();
    let mut failures = Failures::default();
    for (index, case) in vectors.iter().enumerate() {
        let name = format!("{index} {}", text(case, "kind"));
        let lowered = lower(text(case, "kind"), case.get("payload").unwrap(), &files);
        let result = match &lowered {
            Ok(None) => Json::Null,
            Ok(Some((payload, _))) => json_object! { "payload": payload }.into(),
            Err(error) => describe(error).into(),
        };
        let expected = case.get("result").unwrap();
        if !failures.check(&format!("{name} result"), &told_like(result, expected), expected) {
            continue;
        }
        let Ok(Some((_, Some(mut restorer)))) = lowered else {
            continue;
        };
        // TypeScript may fail on the way; Rust does not.
        let expected = list(case, "events");
        for (at, expected) in expected.iter().enumerate() {
            let mut out = Vec::new();
            match list(case, "upstream").get(at) {
                Some(event) => restorer.push(event.clone(), &mut out),
                None => restorer.flush(&mut out),
            }
            if !failures.check(&format!("{name} event {at}"), &out.into(), expected) {
                break;
            }
        }
    }
    failures.finish(vectors.len());
}

/// Stored Responses items come with their long texts in files.
#[test]
fn lowers_spilled_texts() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = common::vectors("FLOWAY_LOWERING_VECTORS", include_str!("lowering.generated.json"));
    let mut failures = Failures::default();
    let mut checked = 0;
    let cases = vectors.as_array().unwrap().iter().enumerate();
    for (index, case) in cases.filter(|(_, case)| text(case, "kind") != "chatCustomTools") {
        let payload = common::spill_input(case.get("payload").unwrap(), &files);
        checked += usize::from(payload.contains_lazy_text());
        let result = match lower(text(case, "kind"), &payload, &files) {
            Ok(None) => Json::Null,
            Ok(Some((payload, _))) => json_object! { "payload": common::unspill(&payload, &files) }.into(),
            Err(error) => describe(&error).into(),
        };
        let expected = case.get("result").unwrap();
        let name = format!("{index} {}", text(case, "kind"));
        failures.check(&name, &told_like(result, expected), expected);
    }
    assert!(checked > 0, "no text was spilled");
    failures.finish(checked);
}
