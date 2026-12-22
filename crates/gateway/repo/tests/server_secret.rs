//! Golden vectors from `gateway/repo/src/server-secret.ts` (`scripts/golden/server-secret.mts`).

use std::sync::Arc;

use floway_gateway_repo::server_secret::*;
use floway_gateway_repo::{Repo, SqlDatabase, SystemRepoEnv};
use floway_platform::FileStore;
use serde_json::Value;

#[test]
fn subkeys_match_typescript() {
    let golden: Value = serde_json::from_str(include_str!("server-secret.generated.json")).unwrap();
    let subkeys = golden["subkeys"].as_array().unwrap();
    assert_eq!(subkeys.len(), 4);
    for v in subkeys {
        let secret = v["secret"].as_str().unwrap();
        for (domain, field) in [
            (ServerSecretDomain::Affinity, "affinity"),
            (ServerSecretDomain::ResponsesContent, "responsesContent"),
            (ServerSecretDomain::Sidecar, "sidecar"),
        ] {
            let subkey = derive_server_secret_subkey(secret, domain).unwrap();
            assert_eq!(
                floway_json::encode_hex(&subkey),
                v[field].as_str().unwrap(),
                "{field} of {secret}"
            );
        }
    }
    for v in golden["invalid"].as_array().unwrap() {
        let error = parse_server_secret(v["secret"].as_str().unwrap(), "serverSecret").unwrap_err();
        assert_eq!(format!("TypeError: {error}"), v["error"].as_str().unwrap());
    }
}

#[tokio::test]
async fn generated_secrets_parse() {
    let files = tempfile::tempdir().unwrap();
    let repo = Repo::new(
        SqlDatabase::open_in_memory().unwrap(),
        FileStore::open(files.path()).unwrap(),
        Arc::new(SystemRepoEnv),
    );
    let (a, b) = repo
        .call(|repo| Ok((generate_server_secret(&repo), generate_server_secret(&repo))))
        .await
        .unwrap();
    assert!(parse_server_secret(&a, "serverSecret").is_ok());
    assert_ne!(a, b);
}
