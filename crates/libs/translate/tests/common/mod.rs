//! What the tests of golden vectors share.

#![allow(dead_code)] // no test uses all of it

use std::borrow::Cow;

use floway_json::{Json, JsonObject, json, json_object, parse};
use floway_translate::{Ambient, TranslateError};

/// The vectors in the file that the variable names, or the checked in ones.
pub fn vectors(variable: &str, checked_in: &str) -> Json {
    let text = match std::env::var(variable) {
        Ok(path) => Cow::Owned(std::fs::read_to_string(path).expect("the file named is there")),
        Err(_) => Cow::Borrowed(checked_in),
    };
    parse(&text).expect("the vectors are JSON")
}

/// The time and the random bytes the generator has.
pub const AMBIENT: Ambient = Ambient {
    random: |bytes| {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (index * 17 + 1) as u8;
        }
    },
    now: || 1_700_000_000,
};

pub fn text<'j>(value: &'j Json, key: &str) -> &'j str {
    value.get(key).and_then(Json::as_str).unwrap()
}

pub fn list<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap()
}

pub fn describe(error: &TranslateError) -> JsonObject {
    match error {
        TranslateError::Input(error) => json_object! { "inputError": json!({
            "message": error.message.as_str(),
            "param"?: error.param.as_deref(),
            "code"?: error.code.as_deref(),
        }) },
        // Each engine has its own words for malformed JSON.
        TranslateError::Json(_) => json_object! { "error": "SyntaxError" },
        error if error.to_string().contains("JSON at") => json_object! { "error": "SyntaxError" },
        // As are its words for a state no stream should lead to.
        error if error.to_string().contains("output IR") => json_object! { "error": "output IR" },
        error => json_object! { "error": error.to_string() },
    }
}

/// Any error will do where TypeScript runs into a member of nothing.
pub fn told_like(mut actual: Json, expected: &Json) -> Json {
    let has_crashed = expected.get("error").and_then(Json::as_str) == Some("crash");
    if let Some(actual) = actual.as_object_mut()
        && has_crashed
        && (actual.shift_remove("error").is_some() || actual.shift_remove("inputError").is_some())
    {
        actual.insert("error".into(), "crash".into());
    }
    actual
}

/// Where two values first differ.
fn difference(actual: &Json, expected: &Json, path: &mut String) -> Option<String> {
    let length = path.len();
    let mut within = |key: String, actual: &Json, expected: &Json| {
        path.push_str(&key);
        let found = difference(actual, expected, path);
        path.truncate(length);
        found
    };
    match (actual, expected) {
        (Json::Object(actual), Json::Object(expected)) if actual.keys().eq(expected.keys()) => expected
            .iter()
            .find_map(|(key, value)| within(format!(".{key}"), &actual[key], value)),
        (Json::Array(actual), Json::Array(expected)) if !actual.is_empty() && !expected.is_empty() => {
            let found = expected.iter().zip(actual.iter()).enumerate();
            let mut found = found.map(|(index, (expected, actual))| within(format!("[{index}]"), actual, expected));
            found.find_map(|found| found).or_else(|| {
                let rest = |items: &[Json]| items.get(actual.len().min(expected.len())).map(spelled);
                (actual.len() != expected.len()).then(|| {
                    format!(
                        "{path}: {} and {} items, then {:?} and {:?}",
                        actual.len(),
                        expected.len(),
                        rest(actual),
                        rest(expected)
                    )
                })
            })
        }
        _ => {
            let (actual, expected) = (spelled(actual), spelled(expected));
            (actual != expected).then(|| format!("{path}:\n  is       {actual}\n  expected {expected}"))
        }
    }
}

pub fn spelled(value: &Json) -> String {
    value.stringify().unwrap()
}

/// Enough to see the kinds of a mistake in vectors other than the checked in.
const SHOWN: usize = 10_000;

#[derive(Default)]
pub struct Failures(Vec<String>);

impl Failures {
    pub fn check(&mut self, name: &str, actual: &Json, expected: &Json) -> bool {
        let difference = difference(actual, expected, &mut String::new());
        let same = difference.is_none();
        self.0
            .extend(difference.map(|difference| format!("{name}{difference}")));
        same
    }

    pub fn finish(self, checked: usize) {
        assert!(checked > 0, "there are no cases");
        let shown: String = self
            .0
            .iter()
            .take(SHOWN)
            .map(|failure| format!("\n{failure}"))
            .collect();
        assert!(self.0.is_empty(), "{} of {checked} differ:{shown}", self.0.len());
    }
}
