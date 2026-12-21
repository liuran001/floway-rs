//! Port of Floway's `libs/pricing`: exact decimal strings and model pricing.

pub mod decimal;
pub mod pricing;

pub use decimal::*;
pub use pricing::*;

/// A pricing failure, carrying the JS error class the TypeScript code throws
/// (`TypeError`, `RangeError`, `SyntaxError` or `Error`) and its exact message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PricingError {
    pub name: &'static str,
    pub message: String,
}

impl PricingError {
    pub(crate) fn type_error(message: String) -> Self {
        Self {
            name: "TypeError",
            message,
        }
    }

    pub(crate) fn range_error(message: String) -> Self {
        Self {
            name: "RangeError",
            message,
        }
    }

    pub(crate) fn syntax_error(message: String) -> Self {
        Self {
            name: "SyntaxError",
            message,
        }
    }

    pub(crate) fn error(message: String) -> Self {
        Self { name: "Error", message }
    }
}
