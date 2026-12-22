//! Replays `decision.generated.json`, the vectors
//! `scripts/golden/decision.mts` draws from the TypeScript implementation.
//! `FLOWAY_DECISION_VECTORS` names another file of them.

mod common;

use common::{Failures, text};
use floway_json::{Json, JsonObject, json, json_object, parse};
use floway_protocols::common::{FileContent, HttpMultipartPart, PartValue, UploadedFile};
use floway_protocols::decision::DecisionProtocol;
use floway_translate::decision::{
    DecisionError, DecisionRequest, parse_decision_request, parse_decision_response, parse_system_one_multipart_request,
};

fn protocol(case: &Json, key: &str) -> DecisionProtocol {
    DecisionProtocol::from_name(text(case, key)).unwrap()
}

/// The parts of a case, whose files are texts of a character per byte.
fn parts(case: &Json) -> Vec<HttpMultipartPart> {
    let parts = case.get("parts").and_then(Json::as_array).unwrap().iter();
    let parts = parts.map(|part| {
        let string = |key: &str| part.get(key).and_then(Json::as_str).map(str::to_owned);
        let content_type = string("contentType");
        HttpMultipartPart {
            name: string("name").unwrap(),
            value: match string("bytes") {
                None => PartValue::Text(string("text").unwrap()),
                Some(bytes) => PartValue::File(UploadedFile {
                    name: "file".to_owned(),
                    media_type: content_type.clone().unwrap_or_else(|| "text/plain".to_owned()),
                    content: FileContent::Bytes(bytes.chars().map(|byte| byte as u8).collect::<Vec<_>>().into()),
                }),
            },
            content_type,
        }
    });
    parts.collect()
}

fn answered(case: &Json) -> JsonObject {
    let (upstream, client) = (protocol(case, "upstream"), protocol(case, "client"));
    let answer = case.get("answer").unwrap();
    let mut actual = json_object! { "upstream": upstream.as_str(), "client": client.as_str(), "answer": answer };
    match parse_decision_response(upstream, answer.as_object().unwrap()) {
        Err(error) => {
            actual.insert("error".into(), error.0.into());
        }
        Ok(response) => {
            let usage = json!({
                "inputTokens"?: response.usage.input_tokens,
                "cachedTokens"?: response.usage.cached_tokens,
                "cacheWriteTokens"?: response.usage.cache_write_tokens,
                "outputTokens"?: response.usage.output_tokens,
            });
            let result = match response.render(client) {
                Ok(body) => json!({ "value": body }),
                Err(error) => json!({ "error": error.0 }),
            };
            actual.extend(json_object! { "usage": usage, "result": result });
        }
    }
    actual
}

fn requested(case: &Json) -> JsonObject {
    let target = protocol(case, "target");
    let parsed: Result<DecisionRequest, DecisionError> = match case.get("body") {
        Some(body) => parse_decision_request(protocol(case, "source"), body),
        None => parse_system_one_multipart_request(&parts(case)),
    };
    let mut actual = json_object! {
        "source"?: case.get("source"),
        "target": target.as_str(),
        "body"?: case.get("body"),
        "parts"?: case.get("parts"),
    };
    match parsed {
        Err(error) => {
            actual.insert("error".into(), error.0.into());
        }
        Ok(request) => {
            let incompatibility = request.incompatibility(target);
            let payload = request.serialize(target, "other-model");
            assert_eq!(payload.is_err(), incompatibility.is_some());
            actual.extend(json_object! {
                "model": request.model.as_str(),
                "incompatibility": incompatibility.map_or(Json::Null, Json::from),
                "payload"?: payload.ok(),
            });
        }
    }
    actual
}

#[test]
fn decides_between_the_apis() {
    let vectors = common::vectors("FLOWAY_DECISION_VECTORS", include_str!("decision.generated.json"));
    let vectors = vectors.as_array().unwrap();
    let mut failures = Failures::default();
    for (index, case) in vectors.iter().enumerate() {
        let actual = match case.get("answer") {
            Some(_) => answered(case),
            None => requested(case),
        };
        failures.check(&index.to_string(), &actual.into(), case);
    }
    failures.finish(vectors.len());
}

/// JavaScript lists the keys "0" and "1" in their order wherever they stand.
#[test]
fn lists_levels_in_their_order() {
    let body = r#"{"answers":{"q":{"type":"score","score":1,"confidence":0.5,"probabilities":{"x":0,"1":0.50,"0":0.5},"legend":{"1":"b","0":"a"}}}}"#;
    let body = parse(body).unwrap();
    let response = parse_decision_response(DecisionProtocol::TypesafeSystemone, body.as_object().unwrap()).unwrap();
    let rendered = Json::from(response.render(DecisionProtocol::OpenAIDecisions).unwrap());
    let expected = r#"{"answers":[{"type":"score","name":"q","score":1,"confidence":0.5,"probabilities":[{"value":0,"label":"a","probability":0.5},{"value":1,"label":"b","probability":0.50},{"value":null,"probability":0}]}]}"#;
    assert_eq!(rendered.stringify().unwrap(), expected);
}

/// A level may be spelled `1.0`, which TypeScript refuses.
#[test]
fn reads_a_level_however_it_is_spelled() {
    let body = r#"{"answers":[{"type":"score","name":"q","score":1.0,"confidence":0.5,"probabilities":[{"value":1.0,"label":"b","probability":1.0}]}]}"#;
    let body = parse(body).unwrap();
    let response = parse_decision_response(DecisionProtocol::OpenAIDecisions, body.as_object().unwrap()).unwrap();
    let rendered = Json::from(response.render(DecisionProtocol::GeminiDecisions).unwrap());
    let expected = r#"{"answers":{"q":{"type":"score","score":1.0,"confidence":0.5,"probabilities":{"1":1.0},"legend":{"1":"b"}}}}"#;
    assert_eq!(rendered.stringify().unwrap(), expected);
}
