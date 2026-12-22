//! Port of `gateway/agent-setup/shared/src/endpoint.ts`.

use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidAgentSetupEndpointError(&'static str);

/// `normalizeAgentSetupEndpoint`: a base that paths are appended to.
pub fn normalize_agent_setup_endpoint(endpoint: &str) -> Result<String, InvalidAgentSetupEndpointError> {
    let refuse = |message| Err(InvalidAgentSetupEndpointError(message));
    let Ok(url) = Url::parse(endpoint) else {
        return refuse("The endpoint must be an absolute URL");
    };
    if !matches!(url.scheme(), "http" | "https") {
        return refuse("The endpoint must use HTTP or HTTPS");
    }
    let is_given = |part: Option<&str>| part.is_some_and(|part| !part.is_empty());
    if !url.username().is_empty() || is_given(url.password()) || is_given(url.query()) || is_given(url.fragment()) {
        return refuse("The endpoint must contain only an origin and path");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_origin_and_path() {
        let normalized = |endpoint| normalize_agent_setup_endpoint(endpoint).map_err(|error| error.to_string());
        assert_eq!(
            normalized(" HTTPS://Gw.Example:443/a/b// "),
            Ok("https://gw.example/a/b".into())
        );
        assert_eq!(normalized("http://gw.example/?"), Ok("http://gw.example/?".into()));
        for (endpoint, reason) in [
            ("gw.example", "The endpoint must be an absolute URL"),
            ("ftp://gw.example", "The endpoint must use HTTP or HTTPS"),
            (
                "https://u@gw.example",
                "The endpoint must contain only an origin and path",
            ),
            (
                "https://:p@gw.example",
                "The endpoint must contain only an origin and path",
            ),
            (
                "https://gw.example?a",
                "The endpoint must contain only an origin and path",
            ),
            (
                "https://gw.example#a",
                "The endpoint must contain only an origin and path",
            ),
        ] {
            assert_eq!(normalized(endpoint), Err(reason.into()), "{endpoint}");
        }
    }
}
