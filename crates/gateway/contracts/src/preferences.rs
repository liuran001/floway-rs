//! Dashboard preferences. Port of `gateway/contracts/src/preferences.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `QUOTA_DISPLAYS` (`upstreams/core/shared/src/metrics/display.ts`).
pub const QUOTA_DISPLAYS: [&str; 2] = ["remaining", "used"];

pub const SUPPORTED_LANGUAGES: [&str; 2] = ["en", "zh-Hans"];

pub const LEADERBOARD_NAME_MAX_LENGTH: usize = 32;

/// How an account appears on the public leaderboard. Of this server only: the
/// Node target passes over it, and drops it when it saves the preferences, so
/// that the account is off the leaderboard again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderboardMembership {
    /// The name to show, `None` for an anonymous row.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferences {
    pub quota_display: String,
    /// The dashboard language. `None` follows the browser, which is what an
    /// account that has never chosen a language reads.
    pub language: Option<String>,
    pub ui_text_editor: bool,
    /// Charts and tables grouped by model merge variants differing only by
    /// prefix or case.
    pub merge_model_variants: bool,
    /// Monitoring charts fold minor series of the active metric into Other.
    pub fold_small_series: bool,
    /// `None` for an account that has not joined the public leaderboard, and
    /// then left out, as the TypeScript server does not know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaderboard: Option<LeaderboardMembership>,
}

impl Default for UserPreferences {
    /// `defaultUserPreferences`.
    fn default() -> Self {
        Self {
            quota_display: "remaining".to_owned(),
            language: None,
            ui_text_editor: false,
            merge_model_variants: false,
            fold_small_series: false,
            leaderboard: None,
        }
    }
}

/// A preferences validation failure (`TypeError` in TypeScript).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidPreferences(pub String);

fn boolean_preference(
    record: &serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, InvalidPreferences> {
    match record.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(InvalidPreferences(format!("preferences.{key} must be a boolean"))),
    }
}

fn leaderboard_preference(value: Option<&Value>) -> Result<Option<LeaderboardMembership>, InvalidPreferences> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    match value.get("name") {
        Some(Value::Null) => Ok(Some(LeaderboardMembership { name: None })),
        Some(Value::String(name)) => Ok(Some(LeaderboardMembership {
            name: Some(name.clone()),
        })),
        _ => Err(InvalidPreferences(
            "preferences.leaderboard must have a name or null for one".to_owned(),
        )),
    }
}

/// `parseUserPreferences`: absent fields take their defaults; a present field
/// whose value this build does not know is corruption, so it fails.
pub fn parse_user_preferences(value: Option<&Value>) -> Result<UserPreferences, InvalidPreferences> {
    let defaults = UserPreferences::default();
    let record = match value {
        None | Some(Value::Null) => return Ok(defaults),
        Some(Value::Object(record)) => record,
        Some(_) => return Err(InvalidPreferences("preferences must be an object".to_owned())),
    };
    let quota_display = match record.get("quotaDisplay") {
        None => defaults.quota_display.clone(),
        Some(Value::String(s)) if QUOTA_DISPLAYS.contains(&s.as_str()) => s.clone(),
        Some(_) => {
            return Err(InvalidPreferences(format!(
                "preferences.quotaDisplay is not one of {}",
                QUOTA_DISPLAYS.join(", ")
            )));
        }
    };
    let language = match record.get("language") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if SUPPORTED_LANGUAGES.contains(&s.as_str()) => Some(s.clone()),
        Some(_) => {
            return Err(InvalidPreferences(format!(
                "preferences.language is not one of {}, null",
                SUPPORTED_LANGUAGES.join(", ")
            )));
        }
    };
    Ok(UserPreferences {
        quota_display,
        language,
        ui_text_editor: boolean_preference(record, "uiTextEditor", defaults.ui_text_editor)?,
        merge_model_variants: boolean_preference(record, "mergeModelVariants", defaults.merge_model_variants)?,
        fold_small_series: boolean_preference(record, "foldSmallSeries", defaults.fold_small_series)?,
        leaderboard: leaderboard_preference(record.get("leaderboard"))?,
    })
}

/// `serializeUserPreferences`.
pub fn serialize_user_preferences(preferences: &UserPreferences) -> String {
    serde_json::to_string(preferences).expect("preferences serialize")
}

/// `parseStoredUserPreferences`.
pub fn parse_stored_user_preferences(raw: &str, context: &str) -> Result<UserPreferences, InvalidPreferences> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| InvalidPreferences(format!("{context}: preferences is not valid JSON")))?;
    parse_user_preferences(Some(&value)).map_err(|e| InvalidPreferences(format!("{context}: {}", e.0)))
}
