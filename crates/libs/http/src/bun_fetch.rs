//! The request head of Bun's `fetch`, which Claude Code reaches
//! `api.anthropic.com` with: the caller's lines in their order and case,
//! then `Connection: keep-alive`, `Host`, `Accept-Encoding` and, with a body,
//! `Content-Length`, each unless the caller gave one of that name. Bun's own
//! Accept and User-Agent never reached the wire in a capture, so none is made
//! up.
//! <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/claudecode/testdata/linux-2.1.346-cli-oauth-http.json>
//! <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L286-L313>

use crate::socket::normalize_dial_host;
use crate::tls::TlsClientProfile;

pub(crate) const CONTENT_LENGTH: &str = "Content-Length";

/// Whether a request to `host` goes out as Bun's `fetch` sends it: over TLS
/// to the host of [`TlsClientProfile::ClaudeCodeMessages`].
pub fn is_bun_fetch_target(host: &str, tls: bool) -> bool {
    tls && TlsClientProfile::for_host(normalize_dial_host(host)) == TlsClientProfile::ClaudeCodeMessages
}

/// The lines Bun adds behind the caller's, in this order.
pub(crate) fn own_lines(authority: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Connection", "keep-alive".to_owned()),
        ("Host", authority.to_owned()),
        ("Accept-Encoding", "gzip, deflate, br, zstd".to_owned()),
    ]
}

/// Puts `own` behind `lines` where the caller gave no line of that name,
/// and the body's length in the caller's Content-Length line or, named
/// `length_name`, last. `lines` holds at most one Content-Length line.
pub(crate) fn fill_in<V: From<String>>(
    lines: &mut Vec<(String, V)>,
    own: Vec<(&'static str, String)>,
    length: Option<u64>,
    length_name: &'static str,
) {
    let missing: Vec<_> = own
        .into_iter()
        .filter(|(name, _)| !lines.iter().any(|(given, _)| given.eq_ignore_ascii_case(name)))
        .collect();
    lines.extend(missing.into_iter().map(|(name, value)| (name.to_owned(), value.into())));
    let slot = lines
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    match (length, slot) {
        (Some(length), Some(slot)) => lines[slot].1 = length.to_string().into(),
        (Some(length), None) => lines.push((length_name.to_owned(), length.to_string().into())),
        (None, Some(slot)) => {
            lines.remove(slot);
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_messages_host_over_tls_is_bun() {
        assert!(is_bun_fetch_target("api.anthropic.com", true));
        assert!(is_bun_fetch_target("API.Anthropic.com.", true));
        assert!(!is_bun_fetch_target("api.anthropic.com", false));
        for host in ["platform.claude.com", "claude.ai", "example.com"] {
            assert!(!is_bun_fetch_target(host, true), "{host}");
        }
    }
}
