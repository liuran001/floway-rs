//! Optional numbers in JSON as JavaScript reads and prints them, for
//! `#[serde(with = "js_number")]`.

use floway_json::{js_number, read_finite};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

pub fn serialize<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(js_number).serialize(serializer)
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Ok(read_finite(&Value::deserialize(deserializer)?))
}
