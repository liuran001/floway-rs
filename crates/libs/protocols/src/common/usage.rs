//! Port of `common/usage.ts`: inclusive token counts into disjoint ones.

use floway_json::js_number_string;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TokenCountError(String);

impl TokenCountError {
    pub fn new(message: String) -> Self {
        Self(message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputTokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputTokens {
    pub output: u64,
    pub reasoning: u64,
}

/// `value` when it is a non-negative safe integer.
pub(crate) fn token_count(name: &str, value: f64) -> Result<u64, TokenCountError> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(&value) {
        return Ok(value as u64);
    }
    Err(TokenCountError(format!(
        "{name} must be a non-negative safe integer: {}",
        js_number_string(value).unwrap_or_else(|| value.to_string())
    )))
}

fn count(name: &str, value: Option<f64>) -> Result<u64, TokenCountError> {
    token_count(name, value.unwrap_or(0.0))
}

pub fn split_inclusive_input_tokens(
    input_tokens: f64,
    cache_read_tokens: Option<f64>,
    cache_write_tokens: Option<f64>,
) -> Result<InputTokens, TokenCountError> {
    let inclusive = count("input tokens", Some(input_tokens))?;
    let cache_read = count("cache-read tokens", cache_read_tokens)?;
    let cache_write = count("cache-write tokens", cache_write_tokens)?;
    let input = inclusive.checked_sub(cache_read + cache_write).ok_or_else(|| {
        TokenCountError(format!(
            "cache token counts exceed inclusive input tokens: {inclusive} - {cache_read} - {cache_write}"
        ))
    })?;
    Ok(InputTokens {
        input,
        cache_read,
        cache_write,
    })
}

pub fn split_inclusive_output_tokens(
    output_tokens: f64,
    reasoning_tokens: Option<f64>,
) -> Result<OutputTokens, TokenCountError> {
    let inclusive = count("output tokens", Some(output_tokens))?;
    let reasoning = count("reasoning tokens", reasoning_tokens)?;
    let output = inclusive.checked_sub(reasoning).ok_or_else(|| {
        TokenCountError(format!(
            "reasoning tokens exceed inclusive output tokens: {inclusive} - {reasoning}"
        ))
    })?;
    Ok(OutputTokens { output, reasoning })
}
