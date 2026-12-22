//! Port of `upstreams/vertex/runtime/src/config.ts`.

use floway_json::string::trim;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

use crate::KIND;
use crate::credentials::VertexCredentials;
use crate::model_id::check_manual_model;

/// `VertexUpstreamConfig`, with its credentials as read.
pub struct VertexUpstreamConfig {
    /// The project in the paths of requests, billed for those of a user whose
    /// credentials name no other.
    pub project_id: String,
    /// `global`, a multi-region, or a region such as `us-east5`.
    pub location: String,
    /// The text of `credentials`, trimmed.
    pub credentials_text: String,
    pub credentials: VertexCredentials,
}

impl VertexUpstreamConfig {
    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        json!({ "projectId": self.project_id, "location": self.location, "credentials": self.credentials_text })
    }
}

pub fn malformed<T>(reason: impl std::fmt::Display) -> Result<T, ValidationError> {
    Err(ValidationError(format!("Malformed vertex upstream config: {reason}")))
}

fn is_lower_or_digit(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

/// `/^[a-z][a-z0-9-]*[a-z0-9]$/`. A location is one label of a host name.
fn is_label(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 1
        && bytes[0].is_ascii_lowercase()
        && is_lower_or_digit(bytes[bytes.len() - 1])
        && bytes.iter().all(|byte| is_lower_or_digit(*byte) || *byte == b'-')
}

/// A label of 6 to 30 characters, after the domain of a project that belongs to
/// one.
/// <https://cloud.google.com/resource-manager/docs/creating-managing-projects#identifiers>
fn is_project_id(id: &str) -> bool {
    let (is_domain, project) = match id.rsplit_once(':') {
        Some((domain, project)) => {
            let is_allowed = |byte: u8| is_lower_or_digit(byte) || matches!(byte, b'.' | b'-');
            (!domain.is_empty() && domain.bytes().all(is_allowed), project)
        }
        None => (true, id),
    };
    is_domain && is_label(project) && (6..=30).contains(&project.len())
}

fn optional_trimmed(config: &Map<String, Value>, key: &str) -> Result<Option<String>, ValidationError> {
    match config.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => {
            let text = trim(text);
            Ok((!text.is_empty()).then(|| text.to_owned()))
        }
        Some(_) => malformed(format_args!("{key} must be a string")),
    }
}

/// `parseVertexUpstreamConfig`.
pub fn parse_vertex_upstream_config(config: &Value) -> Result<VertexUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let Some(credentials_text) = optional_trimmed(config, "credentials")? else {
        return malformed("credentials is required");
    };
    let credentials = VertexCredentials::parse(&credentials_text)?;
    let Some(location) = optional_trimmed(config, "location")? else {
        return malformed("location is required");
    };
    if !is_label(&location) {
        return malformed(format_args!("location {location} is not a Vertex AI location"));
    }
    let project_id = optional_trimmed(config, "projectId")?;
    let Some(project_id) = project_id.or_else(|| credentials.project_id().map(str::to_owned)) else {
        return malformed("projectId is required when the credentials name no project");
    };
    if !is_project_id(&project_id) {
        return malformed(format_args!("projectId {project_id} is not a Google Cloud project id"));
    }
    Ok(VertexUpstreamConfig {
        project_id,
        location,
        credentials_text,
        credentials,
    })
}

/// `parseVertexUpstreamRecord`: the configuration of a record of this kind.
pub fn vertex_config(record: &UpstreamRecord) -> Result<VertexUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected vertex upstream record, got {}",
            record.kind
        )));
    }
    parse_vertex_upstream_config(&record.config)
}

/// `vertexStateSurvivesConfigChange`. The access token belongs to the
/// credentials, not to the location or the project.
pub fn state_survives_config_change(previous: &Value, next: &VertexUpstreamConfig) -> Result<bool, ValidationError> {
    Ok(parse_vertex_upstream_config(previous)?.credentials_text == next.credentials_text)
}

/// `validateVertexManualModels`.
pub fn validate_vertex_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let models = models_field(value, KIND)?;
    if models.is_empty() {
        return malformed("models must be a non-empty array");
    }
    // Decisions have a dialect of Vertex AI's own, which a target could only
    // contradict.
    if models
        .iter()
        .any(|model| model.kind == ModelKind::Decision && model.decision_target.is_some())
    {
        return malformed("decision target is not configurable on this upstream");
    }
    for model in &models {
        check_manual_model(model).or_else(|error| malformed(error.0))?;
    }
    Ok(models)
}
