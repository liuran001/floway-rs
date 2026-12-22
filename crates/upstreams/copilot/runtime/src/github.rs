//! What Floway asks GitHub itself, rather than Copilot. Port of
//! `github-host.ts` and of the headers of `auth.ts` in
//! `upstreams/copilot/runtime/src`.

use floway_http::{FetchRequest, HttpHeaders};
use floway_json::string::trim;

use crate::headers::USER_AGENT;

const DOTCOM: &str = "github.com";
const GITHUB_API_VERSION: &str = "2025-04-01";

/// `normalizeGitHubHost`: `github.com`, or the host of an enterprise whose data
/// GitHub keeps in one region, `SUBDOMAIN.ghe.com`. Its API is at
/// `api.SUBDOMAIN.ghe.com`.
/// <https://github.com/github/docs/blob/d19b6951e376efb7bd26fd1c0369158d1641d139/content/admin/data-residency/about-github-enterprise-cloud-with-data-residency.md#L96-L104>
pub fn normalize_github_host(host: &str) -> Option<String> {
    let host = trim(host).to_lowercase();
    let is_tenant = |name: &str| {
        let is_plain = |char: char| char.is_ascii_lowercase() || char.is_ascii_digit();
        (1..=63).contains(&name.len())
            && name.chars().all(|char| is_plain(char) || char == '-')
            && name.starts_with(is_plain)
            && name.ends_with(is_plain)
    };
    (host == DOTCOM || host.strip_suffix(".ghe.com").is_some_and(is_tenant)).then_some(host)
}

/// `githubApiOrigin`, of a host that is normalized.
fn api_origin(host: &str) -> String {
    format!("https://api.{host}")
}

/// What asks the internal endpoint `path` about the seat of a GitHub token.
/// VS Code's Copilot Chat leaves out its `editor-*` headers here, as they
/// belong to requests to Copilot.
pub fn internal_request(host: &str, path: &str, github_token: &str) -> FetchRequest {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("token {github_token}"));
    headers.set("accept", "application/json");
    headers.set("user-agent", USER_AGENT);
    headers.set("x-github-api-version", GITHUB_API_VERSION);
    headers.set("x-vscode-user-agent-library-version", "electron-fetch");
    FetchRequest {
        url: format!("{}/copilot_internal/{path}", api_origin(host)),
        method: "GET".to_owned(),
        headers: headers.to_request(),
        body: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_hosts_of_github() {
        for (host, normal) in [
            (" GitHub.com\n", Some("github.com")),
            ("Acme-1.ghe.com", Some("acme-1.ghe.com")),
            ("a.ghe.com", Some("a.ghe.com")),
            ("-a.ghe.com", None),
            ("a-.ghe.com", None),
            (".ghe.com", None),
            ("a.b.ghe.com", None),
            ("api.github.com", None),
            ("a.ghe.com.example", None),
        ] {
            assert_eq!(normalize_github_host(host).as_deref(), normal, "{host}");
        }
        assert!(normalize_github_host(&format!("{}.ghe.com", "a".repeat(63))).is_some());
        assert!(normalize_github_host(&format!("{}.ghe.com", "a".repeat(64))).is_none());
    }
}
