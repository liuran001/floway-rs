//! Port of `gateway/runtime/__tests__/middleware/auth_test.ts`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::routing::{any, get};
use axum::{Json, Router};
use floway_gateway_repo::api_keys::{ApiKey, ApiKeyUpdate};
use floway_gateway_repo::users::User;
use floway_gateway_repo::{MigrationSource, Repo, SqlDatabase, SystemRepoEnv, apply_migrations};
use floway_gateway_runtime::auth::{Auth, AuthFailureReason, Caller, control_plane_auth};
use floway_gateway_runtime::internal_errors;
use floway_platform::FileStore;
use http::{HeaderMap, HeaderName, StatusCode};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ADMIN_KEY: &str = "real-admin";
const KEY: &str = "raw_alice";
const LOGIN_HINT: &str = "ADMIN_KEY is only valid via the x-floway-admin-key header on control-plane routes or POST /auth/login (leave username blank).";

struct Fixture {
    repo: Repo,
    _files: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .await
        .unwrap();
    let files = tempfile::tempdir().unwrap();
    let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), Arc::new(SystemRepoEnv));
    repo.call(|repo| {
        repo.users().save(&alice(), None)?;
        repo.api_keys().save(&ApiKey {
            id: "key_alice".into(),
            user_id: 2,
            name: "Alice".into(),
            key: KEY.into(),
            server_secret: "a".repeat(64),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            last_used_at: None,
            enabled: true,
            upstream_ids: Some(vec!["up_b".into(), "up_a".into()]),
            deleted_at: None,
            dump_retention_seconds: None,
        })
    })
    .await
    .unwrap();
    Fixture { repo, _files: files }
}

fn alice() -> User {
    User {
        id: 2,
        username: "alice".into(),
        password_hash: None,
        is_admin: false,
        enabled: Some(true),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        deleted_at: None,
        password_change_required: None,
    }
}

type Headers<'a> = &'a [(&'static str, &'a str)];

fn header_map(headers: Headers<'_>) -> HeaderMap {
    headers
        .iter()
        .map(|(name, value)| (HeaderName::from_static(name), value.parse().unwrap()))
        .collect()
}

impl Fixture {
    fn auth(&self) -> Auth {
        Auth::new(self.repo.clone(), Some(ADMIN_KEY), true)
    }

    async fn session(&self, user_id: i64) -> String {
        let create = move |repo: floway_gateway_repo::Ctx<'_>| repo.sessions().create(user_id, None);
        self.repo.call(create).await.unwrap().id
    }

    async fn has_session(&self, id: &str) -> bool {
        let id = id.to_owned();
        let found = self
            .repo
            .call(move |repo| repo.sessions().get_by_id_and_touch(&id))
            .await;
        found.unwrap().is_some()
    }

    async fn control(&self, path: &str, headers: Headers<'_>) -> (StatusCode, Value) {
        control(self.auth(), path, headers).await
    }

    /// The reason and message a data-plane request is refused with.
    async fn data(&self, uri: &str, headers: Headers<'_>) -> Option<(AuthFailureReason, &'static str)> {
        let uri = uri.parse().unwrap();
        let answer = self.auth().data_plane(&header_map(headers), &uri).await.unwrap();
        answer.err().map(|failure| (failure.reason, failure.message))
    }

    async fn edit(&self, enabled: Option<bool>) {
        self.repo
            .call(move |repo| {
                let user = User { enabled, ..alice() };
                repo.users().save(&user, None)
            })
            .await
            .unwrap();
    }
}

async fn control(auth: Auth, path: &str, headers: Headers<'_>) -> (StatusCode, Value) {
    let inspect = |caller: Caller| async move {
        Json(json!({
            "userId": caller.user.id,
            "isAdmin": caller.user.is_admin,
            "authMethod": caller.method(),
            "sessionId": caller.session_id(),
            "upstreamIds": caller.upstream_ids(),
        }))
    };
    let app = Router::new()
        .route("/inspect", get(inspect))
        .fallback(any(|| async { Json(json!("ok")) }))
        .layer(axum::middleware::from_fn_with_state(auth, control_plane_auth))
        .route("/open", get(inspect))
        .layer(axum::middleware::from_fn(internal_errors));
    let mut request = Request::get(path).body(Body::empty()).unwrap();
    *request.headers_mut() = header_map(headers);
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

fn refused(message: &str) -> (StatusCode, Value) {
    (StatusCode::UNAUTHORIZED, json!({ "error": message }))
}

fn ok() -> (StatusCode, Value) {
    (StatusCode::OK, json!("ok"))
}

#[tokio::test]
async fn admin_key_as_an_api_key_is_refused_with_a_hint() {
    let f = fixture().await;
    assert_eq!(
        f.control("/api/keys", &[("x-api-key", ADMIN_KEY)]).await,
        refused(LOGIN_HINT)
    );
    assert_eq!(
        f.data("/v1/chat/completions", &[("x-api-key", ADMIN_KEY)]).await,
        Some((AuthFailureReason::AdminKeyLoginOnly, LOGIN_HINT))
    );
}

#[tokio::test]
async fn each_credential_names_its_caller() {
    let f = fixture().await;
    let session = f.session(1).await;
    let who = |id: i64, admin: bool, method: &str, session: Option<&str>, upstreams: Value| {
        let body = json!({
            "userId": id, "isAdmin": admin, "authMethod": method, "sessionId": session, "upstreamIds": upstreams,
        });
        (StatusCode::OK, body)
    };
    assert_eq!(
        f.control("/inspect", &[("x-floway-admin-key", ADMIN_KEY)]).await,
        who(1, true, "admin-key", None, Value::Null)
    );
    assert_eq!(
        f.control("/inspect", &[("x-floway-session", &session)]).await,
        who(1, true, "session", Some(&session), Value::Null)
    );
    assert_eq!(
        f.control("/inspect", &[("x-api-key", KEY)]).await,
        who(2, false, "api-key", None, json!(["up_b", "up_a"]))
    );
    // A route outside the middleware has no caller to give.
    assert_eq!(f.control("/open", &[]).await.0, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn data_plane_takes_only_api_keys() {
    let f = fixture().await;
    let session = f.session(1).await;
    let reason = async |headers: Headers<'_>| f.data("/v1/models", headers).await.map(|(reason, _)| reason);
    assert_eq!(
        f.data("/v1/models", &[]).await,
        Some((AuthFailureReason::MissingCredentials, "Missing API key."))
    );
    assert_eq!(
        reason(&[("x-floway-session", &session), ("x-api-key", KEY)]).await,
        Some(AuthFailureReason::SessionNotAllowed)
    );
    assert_eq!(
        reason(&[("x-floway-admin-key", ""), ("x-api-key", KEY)]).await,
        Some(AuthFailureReason::AdminKeyNotAllowed)
    );
    assert_eq!(
        reason(&[("x-api-key", "other")]).await,
        Some(AuthFailureReason::InvalidApiKey)
    );
    assert_eq!(reason(&[("x-floway-session", ""), ("x-api-key", KEY)]).await, None);
}

#[tokio::test]
async fn api_keys_are_found_in_order_past_empty_sources() {
    let f = fixture().await;
    let refusal = async |uri: &str, headers: Headers<'_>| f.data(uri, headers).await.map(|(reason, _)| reason);
    let bearer = format!("bearer  {KEY}");
    assert_eq!(
        refusal("/x", &[("x-api-key", ""), ("authorization", &bearer)]).await,
        None
    );
    assert_eq!(refusal("/x", &[("authorization", KEY)]).await, None);
    assert_eq!(
        refusal("/x", &[("x-goog-api-key", KEY), ("authorization", "Bearer x")]).await,
        None
    );
    assert_eq!(refusal("/x?a=1&key=%20raw%5Falice+", &[("x-api-key", "x")]).await, None);
    assert_eq!(refusal("/x?key=+", &[("x-api-key", KEY)]).await, None);
    assert_eq!(
        refusal("/x?key=x", &[("x-api-key", KEY)]).await,
        Some(AuthFailureReason::InvalidApiKey)
    );
    assert_eq!(
        refusal("/x", &[("x-api-key", "x"), ("x-goog-api-key", KEY)]).await,
        Some(AuthFailureReason::InvalidApiKey)
    );
    // "Bearer" with nothing after it is not the scheme, but a key by that name.
    assert_eq!(
        refusal("/x", &[("authorization", "Bearer")]).await,
        Some(AuthFailureReason::InvalidApiKey)
    );
}

#[tokio::test]
async fn sessions_in_the_query_only_open_the_dump_stream() {
    let f = fixture().await;
    let session = f.session(1).await;
    let query = |path: &str| format!("{path}?session={session}");
    assert_eq!(f.control(&query("/api/dump/keys/key_1/stream"), &[]).await, ok());
    for path in [
        "/api/dump/keys/key_1",
        "/api/dump/keys//stream",
        "/api/dump/keys/a/b/stream",
        "/x/api/dump/keys/a/stream",
    ] {
        assert_eq!(f.control(&query(path), &[]).await, refused("Unauthorized"), "{path}");
    }
    // An empty header still takes the place of the query.
    let empty = [("x-floway-session", "")];
    assert_eq!(
        f.control(&query("/api/dump/keys/key_1/stream"), &empty).await,
        refused("Unauthorized")
    );
}

#[tokio::test]
async fn sessions_of_deleted_and_disabled_users_end() {
    let f = fixture().await;
    let session = f.session(2).await;
    let headers = [("x-floway-session", session.as_str())];
    assert_eq!(f.control("/api/keys", &headers).await, ok());

    f.edit(Some(false)).await;
    assert_eq!(f.control("/api/keys", &headers).await, refused("Account is disabled"));
    assert!(!f.has_session(&session).await);
    assert_eq!(
        f.data("/v1/models", &[("x-api-key", KEY)]).await,
        Some((AuthFailureReason::UserDisabled, "User account is disabled."))
    );

    f.edit(Some(true)).await;
    assert_eq!(f.data("/v1/models", &[("x-api-key", KEY)]).await, None);

    let session = f.session(2).await;
    f.repo.call(|repo| repo.users().soft_delete(2)).await.unwrap();
    assert_eq!(
        f.control("/api/keys", &[("x-floway-session", &session)]).await,
        refused("Invalid session")
    );
    assert!(!f.has_session(&session).await);
}

#[tokio::test]
async fn disabled_keys_are_refused_after_their_owner_is_checked() {
    let f = fixture().await;
    let set = async |enabled| {
        let update = ApiKeyUpdate {
            enabled: Some(enabled),
            ..ApiKeyUpdate::default()
        };
        f.repo
            .call(move |repo| repo.api_keys().update("key_alice", &update))
            .await
            .unwrap();
    };
    set(false).await;
    assert_eq!(
        f.control("/api/keys", &[("x-api-key", KEY)]).await,
        refused("API key is disabled.")
    );
    assert_eq!(
        f.data("/v1/models", &[("x-api-key", KEY)]).await,
        Some((AuthFailureReason::ApiKeyDisabled, "API key is disabled."))
    );
    f.repo
        .call(|repo| {
            repo.conn
                .execute("UPDATE users SET deleted_at = 'x' WHERE id = 2", [])?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        f.data("/v1/models", &[("x-api-key", KEY)]).await,
        Some((AuthFailureReason::InvalidApiKey, "Invalid API key."))
    );
}

#[tokio::test]
async fn admin_key_rules_when_it_is_unset() {
    let f = fixture().await;
    assert_eq!(
        f.control("/x", &[("x-floway-admin-key", "fake")]).await,
        refused("Invalid admin key")
    );
    // Present but empty is still the admin key, and a wrong one.
    assert_eq!(
        f.control("/x", &[("x-floway-admin-key", ""), ("x-api-key", KEY)]).await,
        refused("Invalid admin key")
    );
    for admin_key in [None, Some("")] {
        let auth = |production| Auth::new(f.repo.clone(), admin_key, production);
        let presented = [("x-floway-admin-key", "")];
        assert_eq!(control(auth(false), "/x", &presented).await, ok());
        assert_eq!(control(auth(false), "/x", &[]).await, refused("Unauthorized"));
        assert_eq!(
            control(auth(true), "/x", &presented).await,
            refused("Invalid admin key")
        );
    }
}

#[tokio::test]
async fn a_missing_seed_admin_is_a_failure() {
    let f = fixture().await;
    f.repo.call(|repo| repo.users().soft_delete(1)).await.unwrap();
    let (status, body) = f.control("/x", &[("x-floway-admin-key", ADMIN_KEY)]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["error"]["message"],
        "ADMIN_KEY auth: seed admin (user 1) is missing"
    );
}
