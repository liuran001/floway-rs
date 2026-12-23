//! Schemas for the JSON bodies and query strings of the control plane, in the
//! terms Floway's TypeScript declares them with zod 4. A [`Schema`] shapes a
//! value (unknown fields dropped, texts trimmed, fields in schema order) or
//! names the first issue zod would report, in zod's words, since that text is
//! what the API answers.
//!
//! zod collects every issue; the API only ever shows the first one, so parsing
//! stops there. The one place where later issues matter is a union, which
//! reports a member's own issue only when it is the only member whose value got
//! past its type; [`Issue::aborted`] keeps that apart.
//!
//! <https://github.com/colinhacks/zod/blob/v4.6.6/packages/zod/src/v4/core/schemas.ts>
//! <https://github.com/colinhacks/zod/blob/v4.6.6/packages/zod/src/v4/locales/en.ts>

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

use floway_json::number::token_value;
use floway_json::string::{length, trim};
use floway_json::{js_number, js_number_string};
use serde_json::{Map, Value};

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// What a schema rejects a value for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub message: String,
    /// The value is not of the schema's type at all, so its checks do not run.
    aborted: bool,
    /// Raised by the schema itself, not by one inside it.
    own: bool,
}

impl Issue {
    fn of_type(message: String) -> Self {
        Self {
            message,
            aborted: true,
            own: true,
        }
    }

    /// An issue of a check: the value has the right type.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
            own: true,
        }
    }

    fn inner(mut self) -> Self {
        self.own = false;
        self
    }
}

type Parse = dyn Fn(Option<Value>) -> Result<Option<Value>, Issue> + Send + Sync;

/// `ZodType`. `None` stands for `undefined`: an absent field.
#[derive(Clone)]
pub struct Schema {
    parse: Arc<Parse>,
    /// `optin`: the field may be absent.
    accepts_absence: bool,
    /// `optout`: an absent field stays absent, whatever the schema says of it.
    keeps_absence: bool,
}

/// `parsedType`.
fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn expected(name: &str, value: Option<&Value>) -> Issue {
    Issue::of_type(format!("Invalid input: expected {name}, received {}", type_name(value)))
}

fn quoted(values: &[&str], separator: &str) -> String {
    let mut out = String::new();
    for (index, value) in values.iter().enumerate() {
        let _ = write!(out, "{}\"{value}\"", if index == 0 { "" } else { separator });
    }
    out
}

fn printed(number: f64) -> String {
    js_number_string(number).unwrap_or_else(|| "NaN".to_owned())
}

/// What a length check calls the value and its parts.
fn sizing(value: &Value) -> Option<(&'static str, &'static str, usize)> {
    match value {
        Value::String(text) => Some(("string", "characters", length(text))),
        Value::Array(items) => Some(("array", "items", items.len())),
        _ => None,
    }
}

impl Schema {
    fn new(parse: impl Fn(Option<Value>) -> Result<Option<Value>, Issue> + Send + Sync + 'static) -> Self {
        Self {
            parse: Arc::new(parse),
            accepts_absence: false,
            keeps_absence: false,
        }
    }

    /// `safeParse`.
    pub fn parse(&self, value: Option<Value>) -> Result<Option<Value>, Issue> {
        (self.parse)(value)
    }

    fn with(self, parse: impl Fn(Option<Value>) -> Result<Option<Value>, Issue> + Send + Sync + 'static) -> Self {
        Self {
            parse: Arc::new(parse),
            ..self
        }
    }

    /// `{ error: message }` of the schema itself: the words for a value of
    /// another type.
    pub fn error(self, message: impl Into<String>) -> Self {
        let message = message.into();
        let inner = Arc::clone(&self.parse);
        self.with(move |value| {
            inner(value).map_err(|issue| match issue.own {
                true => Issue {
                    message: message.clone(),
                    ..issue
                },
                false => issue,
            })
        })
    }

    /// `.check`: `check` names what is wrong with a value of the right type.
    pub fn check(self, check: impl Fn(&Value) -> Option<String> + Send + Sync + 'static) -> Self {
        let inner = Arc::clone(&self.parse);
        self.with(move |value| {
            let parsed = inner(value)?;
            match parsed.as_ref().and_then(&check) {
                Some(message) => Err(Issue::new(message)),
                None => Ok(parsed),
            }
        })
    }

    /// `.refine`.
    pub fn refine(self, holds: impl Fn(&Value) -> bool + Send + Sync + 'static, message: &'static str) -> Self {
        self.check(move |value| (!holds(value)).then(|| message.to_owned()))
    }

    /// `.transform`; a message is an issue. An absent value is transformed too.
    pub fn transform(
        self,
        transform: impl Fn(Option<Value>) -> Result<Option<Value>, String> + Send + Sync + 'static,
    ) -> Self {
        let inner = Arc::clone(&self.parse);
        let mut schema = self.with(move |value| transform(inner(value)?).map_err(Issue::new));
        schema.keeps_absence = false;
        schema
    }

    /// `.pipe`.
    pub fn pipe(self, next: Schema) -> Self {
        let inner = Arc::clone(&self.parse);
        let keeps_absence = next.keeps_absence;
        let mut schema = self.with(move |value| next.parse(inner(value)?));
        schema.keeps_absence = keeps_absence;
        schema
    }

    /// `.exactOptional` and, for JSON, which has no `undefined`, `.optional`.
    pub fn optional(self) -> Self {
        let inner = Arc::clone(&self.parse);
        let mut schema = self.with(move |value| match value {
            None => Ok(None),
            Some(_) => inner(value),
        });
        schema.accepts_absence = true;
        schema.keeps_absence = true;
        schema
    }

    /// `.nullable`.
    pub fn nullable(self) -> Self {
        let inner = Arc::clone(&self.parse);
        self.with(move |value| match value {
            Some(Value::Null) => Ok(value),
            _ => inner(value),
        })
    }

    /// `.nullish`.
    pub fn nullish(self) -> Self {
        self.nullable().optional()
    }

    /// `.min` of a text or a list.
    pub fn min_length(self, least: usize) -> Self {
        self.check(move |value| {
            let (origin, unit, length) = sizing(value)?;
            (length < least).then(|| format!("Too small: expected {origin} to have >={least} {unit}"))
        })
    }

    /// `.max` of a text or a list.
    pub fn max_length(self, most: usize) -> Self {
        self.check(move |value| {
            let (origin, unit, length) = sizing(value)?;
            (length > most).then(|| format!("Too big: expected {origin} to have <={most} {unit}"))
        })
    }

    /// `.min` of a number.
    pub fn at_least(self, least: f64) -> Self {
        self.check(move |value| {
            (number_of(value)? < least).then(|| format!("Too small: expected number to be >={}", printed(least)))
        })
    }

    /// `.max` of a number.
    pub fn at_most(self, most: f64) -> Self {
        self.check(move |value| {
            (number_of(value)? > most).then(|| format!("Too big: expected number to be <={}", printed(most)))
        })
    }

    pub fn non_negative(self) -> Self {
        self.at_least(0.0)
    }

    pub fn positive(self) -> Self {
        self.check(|value| (number_of(value)? <= 0.0).then(|| "Too small: expected number to be >0".to_owned()))
    }

    /// `.multipleOf` of a whole number.
    pub fn multiple_of(self, divisor: f64) -> Self {
        self.check(move |value| {
            (number_of(value)? % divisor != 0.0)
                .then(|| format!("Invalid number: must be a multiple of {}", printed(divisor)))
        })
    }

    /// `.int`.
    pub fn int(self) -> Self {
        let inner = Arc::clone(&self.parse);
        self.with(move |value| {
            let parsed = inner(value)?;
            let Some(number) = parsed.as_ref().and_then(number_of) else {
                return Ok(parsed);
            };
            if number.fract() != 0.0 {
                Err(expected("int", parsed.as_ref()))
            } else if number > MAX_SAFE_INTEGER {
                Err(Issue::new("Too big: expected int to be <=9007199254740991"))
            } else if number < -MAX_SAFE_INTEGER {
                Err(Issue::new("Too small: expected int to be >=-9007199254740991"))
            } else {
                Ok(parsed)
            }
        })
    }

    /// `.trim`.
    pub fn trim(self) -> Self {
        let inner = Arc::clone(&self.parse);
        self.with(move |value| {
            Ok(inner(value)?.map(|value| match value {
                Value::String(text) => Value::String(trim(&text).to_owned()),
                other => other,
            }))
        })
    }

    /// `.regex` without a message of its own; `source` as it stands between the
    /// slashes of a literal.
    pub fn regex(self, source: &'static str) -> Self {
        let pattern = compiled(source);
        self.check(move |value| {
            (!pattern.find(value.as_str()?).is_some()).then(|| format!("Invalid string: must match pattern /{source}/"))
        })
    }

    /// `.regex(pattern, message)`.
    pub fn regex_or(self, source: &'static str, message: &'static str) -> Self {
        let pattern = compiled(source);
        self.check(move |value| (!pattern.find(value.as_str()?).is_some()).then(|| message.to_owned()))
    }
}

fn compiled(source: &str) -> regress::Regex {
    regress::Regex::new(source).expect("the patterns of schemas are valid")
}

fn number_of(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => Some(token_value(number)),
        _ => None,
    }
}

pub fn string() -> Schema {
    Schema::new(|value| match value {
        Some(Value::String(_)) => Ok(value),
        _ => Err(expected("string", value.as_ref())),
    })
}

/// `z.number()`; a parsed number prints as JavaScript prints it.
pub fn number() -> Schema {
    Schema::new(|value| match &value {
        Some(Value::Number(number)) => match js_number(token_value(number)) {
            Value::Null => Err(expected("number", None)),
            number => Ok(Some(number)),
        },
        _ => Err(expected("number", value.as_ref())),
    })
}

pub fn boolean() -> Schema {
    Schema::new(|value| match value {
        Some(Value::Bool(_)) => Ok(value),
        _ => Err(expected("boolean", value.as_ref())),
    })
}

/// `z.unknown()`: any value there is.
pub fn unknown() -> Schema {
    Schema::new(Ok)
}

/// `z.never()`.
pub fn never() -> Schema {
    Schema::new(|value| Err(expected("never", value.as_ref())))
}

/// `z.literal` of one text or `z.enum` of several.
pub fn one_of(values: &[&'static str]) -> Schema {
    let message = match values {
        [value] => format!("Invalid input: expected \"{value}\""),
        _ => format!("Invalid option: expected one of {}", quoted(values, "|")),
    };
    let values = values.to_vec();
    Schema::new(move |value| match value.as_ref().and_then(Value::as_str) {
        Some(text) if values.contains(&text) => Ok(value),
        _ => Err(Issue::of_type(message.clone())),
    })
}

/// `z.literal` of a number.
pub fn literal_number(number: f64) -> Schema {
    Schema::new(move |value| match value.as_ref().and_then(number_of) {
        Some(given) if given == number => Ok(Some(js_number(number))),
        _ => Err(Issue::of_type(format!("Invalid input: expected {}", printed(number)))),
    })
}

/// `z.literal(true)`.
pub fn literal_true() -> Schema {
    Schema::new(|value| match value {
        Some(Value::Bool(true)) => Ok(value),
        _ => Err(Issue::of_type("Invalid input: expected true".to_owned())),
    })
}

/// `z.null()`.
pub fn null() -> Schema {
    Schema::new(|value| match value {
        Some(Value::Null) => Ok(value),
        _ => Err(expected("null", value.as_ref())),
    })
}

/// `z.custom(holds, message)`.
pub fn custom(holds: impl Fn(&Value) -> bool + Send + Sync + 'static, message: &'static str) -> Schema {
    Schema::new(move |value| match &value {
        Some(given) if holds(given) => Ok(value),
        _ => Err(Issue::new(message)),
    })
}

pub fn array(item: Schema) -> Schema {
    Schema::new(move |value| match value {
        Some(Value::Array(items)) => {
            let parsed: Result<Vec<Value>, Issue> = items
                .into_iter()
                .map(|value| Ok(item.parse(Some(value))?.unwrap_or(Value::Null)))
                .collect();
            Ok(Some(Value::Array(parsed.map_err(Issue::inner)?)))
        }
        _ => Err(expected("array", value.as_ref())),
    })
}

/// `z.record(z.string(), item)`.
pub fn record(item: Schema) -> Schema {
    Schema::new(move |value| match value {
        Some(Value::Object(entries)) => {
            let mut parsed = Map::new();
            for (key, value) in entries {
                if key != "__proto__"
                    && let Some(value) = item.parse(Some(value)).map_err(Issue::inner)?
                {
                    parsed.insert(key, value);
                }
            }
            Ok(Some(Value::Object(parsed)))
        }
        _ => Err(expected("record", value.as_ref())),
    })
}

/// The fields of an object, in the order they are checked and written.
pub type Shape = Vec<(&'static str, Schema)>;

#[derive(Clone, Copy, PartialEq)]
enum Unknown {
    Dropped,
    Refused,
    Kept,
}

fn object_with(shape: Shape, unknown: Unknown) -> Schema {
    Schema::new(move |value| {
        let Some(Value::Object(mut entries)) = value else {
            return Err(expected("object", value.as_ref()));
        };
        let mut parsed = Map::new();
        for (key, schema) in &shape {
            let given = entries.shift_remove(*key);
            let absent = given.is_none();
            if absent && schema.accepts_absence && schema.keeps_absence {
                continue;
            }
            let value = schema.parse(given).map_err(Issue::inner)?;
            if absent && !schema.accepts_absence {
                return Err(expected("nonoptional", None).inner());
            }
            if let Some(value) = value {
                parsed.insert((*key).to_owned(), value);
            }
        }
        match unknown {
            Unknown::Dropped => {}
            Unknown::Kept => {
                entries.shift_remove("__proto__");
                parsed.extend(entries);
            }
            Unknown::Refused if entries.is_empty() => {}
            Unknown::Refused => {
                let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                let plural = if keys.len() > 1 { "s" } else { "" };
                return Err(Issue::new(format!("Unrecognized key{plural}: {}", quoted(&keys, ", "))));
            }
        }
        Ok(Some(Value::Object(parsed)))
    })
}

/// `z.object(shape)`: other fields are dropped.
pub fn object(shape: Shape) -> Schema {
    object_with(shape, Unknown::Dropped)
}

/// `z.object(shape).strict()`: other fields are refused.
pub fn strict_object(shape: Shape) -> Schema {
    object_with(shape, Unknown::Refused)
}

/// `z.object(shape).loose()`: other fields are kept, after the known ones.
pub fn loose_object(shape: Shape) -> Schema {
    object_with(shape, Unknown::Kept)
}

pub fn union(members: Vec<Schema>) -> Schema {
    Schema::new(move |value| {
        let mut reached = Vec::new();
        for member in &members {
            match member.parse(value.clone()) {
                Ok(parsed) => return Ok(parsed),
                Err(issue) if !issue.aborted => reached.push(issue),
                Err(_) => {}
            }
        }
        match (reached.pop(), reached.is_empty()) {
            (Some(issue), true) => Err(issue),
            _ => Err(Issue::of_type("Invalid input".to_owned())),
        }
    })
}

/// `z.discriminatedUnion(tag, members)`; the names are the tag's values.
pub fn tagged_union(tag: &'static str, members: Vec<(&'static str, Schema)>) -> Schema {
    let names: Vec<String> = members.iter().map(|(name, _)| format!("'{name}'")).collect();
    let refused = format!("Invalid discriminator value. Expected {}", names.join(" | "));
    Schema::new(move |value| {
        let Some(Value::Object(entries)) = &value else {
            return Err(expected("object", value.as_ref()));
        };
        let name = entries.get(tag).and_then(Value::as_str);
        match members.iter().find(|(member, _)| Some(*member) == name) {
            Some((_, member)) => member.parse(value),
            None => Err(Issue::of_type(refused.clone())),
        }
    })
}

/// Whether no value occurs twice: `new Set(values).size === values.length`.
pub fn all_different(values: &Value) -> bool {
    let items = values.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut seen = HashSet::new();
    items.iter().all(|item| seen.insert(item.to_string()))
}

/// `Array.from(new Set(values))`.
pub fn without_repeats(values: Option<Value>) -> Option<Value> {
    let Some(Value::Array(mut items)) = values else {
        return values;
    };
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.to_string()));
    Some(Value::Array(items))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(schema: &Schema, value: Value) -> String {
        schema.parse(Some(value)).expect_err("the value is refused").message
    }

    #[test]
    fn objects_check_fields_in_order_and_unknown_ones_last() {
        let schema = strict_object(vec![
            ("a", string().min_length(1)),
            ("b", number().int().positive().optional()),
        ]);
        assert_eq!(
            schema
                .parse(Some(json!({ "b": 2, "a": "x" })))
                .unwrap()
                .unwrap()
                .to_string(),
            r#"{"a":"x","b":2}"#
        );
        assert_eq!(
            message(&schema, json!({ "z": 1 })),
            "Invalid input: expected string, received undefined"
        );
        assert_eq!(
            message(&schema, json!({ "a": "x", "b": 0, "z": 1 })),
            "Too small: expected number to be >0"
        );
        assert_eq!(
            message(&schema, json!({ "a": "x", "z": 1, "y": 2 })),
            r#"Unrecognized keys: "z", "y""#
        );
    }

    #[test]
    fn a_union_shows_the_issue_of_the_only_member_of_the_right_type() {
        let schema = union(vec![literal_number(0.0), number().int().at_least(60.0)]);
        assert_eq!(message(&schema, json!(5)), "Too small: expected number to be >=60");
        assert_eq!(message(&schema, json!(5.5)), "Invalid input");
        assert_eq!(message(&schema, json!("5")), "Invalid input");
    }
}
