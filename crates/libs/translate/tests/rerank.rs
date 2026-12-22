//! Replays `rerank.generated.json`, the vectors `scripts/golden/rerank.mts`
//! draws from the TypeScript implementation. `FLOWAY_RERANK_VECTORS` names
//! another file of them.

mod common;

use common::{Failures, text};
use floway_json::{Json, json, json_object};
use floway_protocols::rerank::RerankProtocol;
use floway_translate::rerank::{RerankError, RerankRequest, parse_rerank_request, parse_rerank_response};

fn answer(case: &Json, target: RerankProtocol, request: &RerankRequest) -> (Option<Json>, Json) {
    let describe = |error: RerankError| json!({ "error": error.0 });
    let response = match parse_rerank_response(target, case.get("answer").unwrap()) {
        Ok(response) => response,
        Err(error) => return (None, describe(error)),
    };
    let usage = json!({ "totalTokens"?: response.total_tokens, "searchUnits"?: response.search_units });
    let rendered = response.render(target, request);
    let rendered = rendered.map(|body| json!({ "value": body }));
    (Some(usage), rendered.unwrap_or_else(describe))
}

#[test]
fn reranks_between_the_apis() {
    let vectors = common::vectors("FLOWAY_RERANK_VECTORS", include_str!("rerank.generated.json"));
    let vectors = vectors.as_array().unwrap();
    let mut failures = Failures::default();
    for (index, case) in vectors.iter().enumerate() {
        let protocol = |key| RerankProtocol::from_name(text(case, key)).unwrap();
        let (source, target) = (protocol("source"), protocol("target"));
        let mut actual = json_object! {
            "source": source.as_str(),
            "target": target.as_str(),
            "body"?: case.get("body"),
        };
        match parse_rerank_request(source, case.get("body").unwrap()) {
            Err(error) => {
                actual.insert("error".into(), error.0.into());
            }
            Ok(request) => {
                let incompatibility = request.incompatibility(target);
                let payload = request.serialize(target, "other-model");
                assert_eq!(payload.is_err(), incompatibility.is_some());
                let (usage, result) = answer(case, target, &request);
                actual.extend(json_object! {
                    "model": request.model.as_str(),
                    "incompatibility": incompatibility.map_or(Json::Null, Json::from),
                    "payload"?: payload.ok(),
                    "answer"?: case.get("answer"),
                    "usage"?: usage,
                    "result": result,
                });
            }
        }
        failures.check(&index.to_string(), &actual.into(), case);
    }
    failures.finish(vectors.len());
}

#[test]
fn dashscope_has_no_clients() {
    let body = json!({ "model": "m", "query": "q", "documents": json!(["d"]) });
    let error = parse_rerank_request(RerankProtocol::DashscopeNative, &body).unwrap_err();
    assert_eq!(error.0, "dashscope-native is no protocol of clients");
}
