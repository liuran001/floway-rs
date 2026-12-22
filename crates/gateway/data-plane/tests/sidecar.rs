//! Sidecars as the TypeScript codec seals them (scripts/golden/sidecar.mts):
//! read alike, and sealed again to the same text. Histories that a client
//! began with the Node server go on with this one, and the other way round.

use floway_gateway_data_plane::pipelines::chat::sidecar::{SidecarDomain, Sidecars};
use floway_json::{Json, json, parse};
use floway_translate::SidecarValue;

const DOMAINS: [SidecarDomain; 3] = [
    SidecarDomain::TranslatedAssistantTurn,
    SidecarDomain::OpenAIResponsesHostedToolCall,
    SidecarDomain::GeminiGenerateContentHostedToolCall,
];

/// The marks of the generator's `spell`.
fn spell(value: SidecarValue) -> Json {
    match value {
        SidecarValue::Null => Json::Null,
        SidecarValue::Bool(value) => value.into(),
        SidecarValue::Number(value) => value.into(),
        SidecarValue::Text(value) => value.into(),
        SidecarValue::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            json!({ "$bytes": hex })
        }
        SidecarValue::Array(items) => items.into_iter().map(spell).collect::<Vec<_>>().into(),
        SidecarValue::Map(entries) => Json::object(entries.into_iter().map(|(key, value)| (key, spell(value)))),
        SidecarValue::Tagged(tag, value) => json!({ "$tag": json!([tag, spell(*value)]) }),
    }
}

fn unspell(value: &Json) -> SidecarValue {
    match value {
        Json::Null => SidecarValue::Null,
        Json::Bool(value) => SidecarValue::Bool(*value),
        Json::Number(value) => SidecarValue::Number(value.clone()),
        Json::Text(_) => SidecarValue::Text(value.as_str().unwrap().into()),
        Json::Array(items) => SidecarValue::Array(items.iter().map(unspell).collect()),
        Json::Object(entries) => {
            if let Some([tag, value]) = value.get("$tag").and_then(Json::as_array) {
                return SidecarValue::Tagged(tag.as_index().unwrap(), Box::new(unspell(value)));
            }
            if let Some(hex) = value.get("$bytes").and_then(Json::as_str) {
                let byte = |at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
                return SidecarValue::Bytes((0..hex.len()).step_by(2).map(byte).collect());
            }
            let entries = entries.iter().map(|(key, value)| (key.clone(), unspell(value)));
            SidecarValue::Map(entries.collect())
        }
    }
}

#[test]
fn sidecars_of_either_server_are_the_same() {
    let vectors = match std::env::var("FLOWAY_SIDECAR_VECTORS") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("sidecar.generated.json").to_owned(),
    };
    let vectors = parse(&vectors).unwrap();
    let list = |name: &str| vectors.get(name).and_then(Json::as_array).unwrap().to_vec();
    let sidecars: Vec<_> = list("secrets")
        .iter()
        .map(|secret| Sidecars::new(secret.as_str().unwrap()).unwrap())
        .collect();
    let cases = list("cases");
    assert!(!cases.is_empty());
    for case in &cases {
        let at = |name: &str| case.get(name).unwrap();
        let index = |name: &str| usize::try_from(at(name).as_index().unwrap()).unwrap();
        let (secret, domain) = (index("secret"), index("domain"));
        let codec = sidecars[secret].codec(DOMAINS[domain]);
        let sealed = at("sealed").as_str().unwrap();
        let payload = at("payload").stringify().unwrap();

        assert_eq!(
            codec.encode(unspell(at("payload"))).unwrap(),
            sealed,
            "sealing {payload}"
        );
        let read = codec
            .decode(sealed)
            .unwrap()
            .unwrap_or_else(|| panic!("reading {payload}"));
        assert_eq!(spell(read).stringify().unwrap(), at("read").stringify().unwrap());

        let elsewhere = sidecars[secret].codec(DOMAINS[(domain + 1) % 3]);
        assert!(elsewhere.decode(sealed).unwrap().is_none());
        let stranger = sidecars[1 - secret].codec(DOMAINS[domain]);
        assert!(stranger.decode(sealed).unwrap().is_none());
    }
    for stranger in list("strangers") {
        let read = sidecars[0].codec(DOMAINS[0]).decode(stranger.as_str().unwrap());
        assert!(read.unwrap().is_none());
    }
}
