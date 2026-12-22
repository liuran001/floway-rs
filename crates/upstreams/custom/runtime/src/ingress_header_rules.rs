//! Which of a client's headers an operator may pass on. Port of
//! `upstreams/custom/shared/src/ingress-header-rules.ts`.

use floway_json::string::trim;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressHeaderNameIssue {
    Invalid,
    AnthropicMessagesOwned,
    TransportOwned,
}

/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/3b45cd3b69c956ac63384fdb09ce1d8109f3fa80/src/resources/beta/beta.ts#L622-L635>
const ANTHROPIC_MESSAGES_OWNED: [&str; 1] = ["anthropic-beta"];

/// These belong to the connection between Floway and the upstream. The
/// metadata of the client's body misframes the one Floway writes; credentials
/// of Floway, cookies and what tells of the client's address would leak.
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-7.6.1>
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-11.7>
/// <https://www.rfc-editor.org/rfc/rfc7239.html>
/// <https://www.rfc-editor.org/rfc/rfc8586.html>
/// <https://www.rfc-editor.org/rfc/rfc6455.html#section-11.3>
/// <https://developers.cloudflare.com/fundamentals/reference/http-request-headers/>
/// <https://cloud.google.com/apis/docs/system-parameters>
/// <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/model-provider-info/src/lib.rs#L396-L408>
const TRANSPORT_OWNED: [&str; 31] = [
    "accept-encoding",
    "authorization",
    "cdn-loop",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "cookie",
    "expect",
    "forwarded",
    "host",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "proxy-authentication-info",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "true-client-ip",
    "upgrade",
    "x-api-key",
    "x-client-ip",
    "x-floway-admin-key",
    "x-floway-session",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-goog-api-key",
    "x-openai-actor-authorization",
    "x-real-ip",
];

const TRANSPORT_OWNED_PREFIXES: [&str; 3] = ["cf-", "sec-websocket-", "x-forwarded-"];

/// `customIngressHeaderNameIssue`.
pub fn ingress_header_name_issue(name: &str) -> Option<IngressHeaderNameIssue> {
    // https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.2
    let name = trim(name).to_lowercase();
    let is_token = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
    if name.is_empty() || !name.bytes().all(is_token) {
        return Some(IngressHeaderNameIssue::Invalid);
    }
    let name = name.as_str();
    if ANTHROPIC_MESSAGES_OWNED.contains(&name) {
        return Some(IngressHeaderNameIssue::AnthropicMessagesOwned);
    }
    let has_prefix = || TRANSPORT_OWNED_PREFIXES.iter().any(|prefix| name.starts_with(prefix));
    (TRANSPORT_OWNED.contains(&name) || has_prefix()).then_some(IngressHeaderNameIssue::TransportOwned)
}

/// `isCustomIngressHeaderValue`: a tab, visible ASCII or the bytes above it.
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-5.5>
pub fn is_ingress_header_value(value: &str) -> bool {
    value
        .chars()
        .all(|char| matches!(char, '\t' | ' '..='~' | '\u{80}'..='\u{ff}'))
}
