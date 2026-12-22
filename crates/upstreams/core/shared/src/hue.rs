//! The operator-chosen badge hue. Port of `upstreams/core/shared/src/hue.ts`.

use floway_json::{js_number_string, read_finite};
use serde_json::Value;

use crate::error::{ValidationError, js_typeof};

/// An OKLCH hue angle in degrees; valid hues are integers in `[0, 360)`.
pub const UPSTREAM_HUE_DEGREES: i64 = 360;

/// `normalizeUpstreamHue`: integers in `[0, 360)` pass; everything else,
/// including a float and a wrappable angle, is an error.
pub fn normalize_upstream_hue(value: &Value) -> Result<i64, ValidationError> {
    if !value.is_number() {
        return Err(ValidationError::new(format!(
            "upstreamHue must be a number, got {}",
            js_typeof(value)
        )));
    }
    let number = read_finite(value).unwrap_or(f64::INFINITY);
    if number.fract() != 0.0 || !(0.0..UPSTREAM_HUE_DEGREES as f64).contains(&number) {
        let shown = js_number_string(number).unwrap_or_else(|| "Infinity".to_owned());
        return Err(ValidationError::new(format!(
            "upstreamHue must be an integer in [0, {UPSTREAM_HUE_DEGREES}), got {shown}"
        )));
    }
    Ok(number as i64)
}
