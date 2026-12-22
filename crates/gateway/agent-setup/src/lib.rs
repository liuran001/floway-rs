//! Agent Setup: the leases that installers fetch, and what the model lists of
//! the agents share with them. Mirrors `gateway/agent-setup/{shared,runtime}`
//! in the Floway TypeScript tree.

mod endpoint;
mod pi_thinking;
pub mod repository;

pub use endpoint::{InvalidAgentSetupEndpointError, normalize_agent_setup_endpoint};
pub use pi_thinking::{PI_THINKING_LEVELS, PiThinkingLevelMap, TooManyEffortsError};
pub use repository::*;

/// The provider id that agents know Floway by unless the operator names one.
pub const DEFAULT_AGENT_SETUP_PROVIDER: &str = "floway";

/// `agentSetupProviderSchema`.
pub fn is_agent_setup_provider(provider: &str) -> bool {
    let is_start = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let mut bytes = provider.bytes();
    provider.len() <= 64
        && bytes.next().is_some_and(is_start)
        && bytes.all(|byte| is_start(byte) || b"._-".contains(&byte))
}
