//! Invitation codes, which the TypeScript implementation does not have.

use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::{Body, to_bytes};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{Answer, Exchange, Sent, Server};

const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400;

struct Site {
    server: Server,
    router: Router,
}

impl Site {
    async fn new() -> Self {
        let mut server = Server::new(Vec::new()).await;
        server.world.now.store(NOW, Ordering::Relaxed);
        let env = [
            ("ADMIN_KEY", "secret"),
            ("RUNTIME_LOCATION", "LOCAL"),
            ("OAUTH_DEFAULT_GROUP", "Newcomers"),
            ("GITHUB_OAUTH_CLIENT_ID", "id"),
            ("GITHUB_OAUTH_CLIENT_SECRET", "hidden"),
        ];
        let router = server.router(&env.map(|(name, value)| (name.to_owned(), value.to_owned())).into());
        Self { server, router }
    }

    async fn send(&self, method: &str, path: &str, header: (&str, &str), body: Value) -> (u16, Value) {
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header(header.0, header.1)
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn admin(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.send(method, path, ("x-floway-admin-key", "secret"), body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    async fn visitor(&self, path: &str, body: Value) -> (u16, Value) {
        self.send("POST", path, ("accept", "application/json"), body).await
    }

    async fn code(&self, max_uses: Value, valid_for_seconds: Value, allows_reactivation: bool) -> Value {
        let body = json!({
            "maxUses": max_uses,
            "validForSeconds": valid_for_seconds,
            "allowsReactivation": allows_reactivation,
        });
        self.admin("POST", "/api/invitation-codes", body).await
    }

    async fn register(&self, username: &str, code: &Value) -> (u16, Value) {
        let body = json!({ "username": username, "password": "pass", "invitationCode": code["code"] });
        self.visitor("/auth/register", body).await
    }

    async fn log_in(&self, username: &str) -> (u16, Value) {
        let body = json!({ "username": username, "password": "pass" });
        self.visitor("/auth/login", body).await
    }

    async fn disable(&self, id: &Value) {
        self.admin("PATCH", &format!("/api/users/{id}"), json!({ "enabled": false }))
            .await;
    }

    async fn reactivate(&self, refusal: &Value, code: &Value) -> (u16, Value) {
        let body = json!({ "challengeToken": refusal["challengeToken"], "invitationCode": code["code"] });
        self.visitor("/auth/reactivate", body).await
    }

    async fn settle(&self, enabled: bool, invitation_required: bool) {
        let settings = json!({ "enabled": enabled, "invitationRequired": invitation_required });
        self.admin("PUT", "/api/registration", settings).await;
    }

    async fn sign_in_with_github(&self, id: i64) -> (u16, Value) {
        let exchange = |method: &str, url: &str, body: String| Exchange {
            sent: Sent {
                url: url.to_owned(),
                method: method.to_owned(),
                ..Sent::default()
            },
            answer: Answer {
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: Some(body),
                ..Answer::default()
            },
        };
        self.server.outside.script.lock().unwrap().extend([
            exchange(
                "POST",
                "https://github.com/login/oauth/access_token",
                r#"{"access_token":"token"}"#.to_owned(),
            ),
            exchange(
                "GET",
                "https://api.github.com/user",
                json!({ "id": id, "login": "octo" }).to_string(),
            ),
        ]);
        let request = http::Request::get("/api/oauth/github/start")
            .header("host", "floway.example")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let location = response.headers()["location"].to_str().unwrap();
        let state = location.split("state=").nth(1).unwrap().split('&').next().unwrap();
        let path = format!("/api/oauth/github?code=code&state={state}");
        self.send("GET", &path, ("accept", "application/json"), Value::Null)
            .await
    }

    /// Goes on where signing in by OAuth asked for a code, without one if
    /// `code` is null.
    async fn register_by_oauth(&self, asked: &Value, code: Value) -> (u16, Value) {
        let mut body = json!({ "challengeToken": asked["challengeToken"] });
        if !code.is_null() {
            body["invitationCode"] = code;
        }
        self.visitor("/auth/register/oauth", body).await
    }

    async fn group(&self, name: &str) -> Value {
        let group = self
            .admin("POST", "/api/groups", json!({ "name": name, "hue": 10 }))
            .await;
        group["id"].clone()
    }

    /// The groups of an account, and the scopes and values of its own rules in
    /// their order.
    async fn access_of(&self, username: &str) -> (Value, Value) {
        let users = self.admin("GET", "/api/users", Value::Null).await;
        let mut users = users.as_array().unwrap().iter();
        let user = users.find(|user| user["username"] == username).unwrap();
        assert_eq!(user["isAdmin"], false, "{user}");
        let records = self.admin("GET", "/api/access-records", Value::Null).await;
        let records = records.as_array().unwrap().iter();
        let own = json!({ "kind": "user", "id": user["id"] });
        let mut own: Vec<&Value> = records.filter(|record| record["principal"] == own).collect();
        own.sort_by_key(|record| record["sortOrder"].as_i64());
        let rule = |record: &&Value| json!({ "scope": record["scope"], "values": record["values"] });
        (user["groupIds"].clone(), own.iter().map(rule).collect())
    }

    /// The uses and the users of the code, as administrators see them.
    async fn used(&self, code: &Value) -> (i64, i64) {
        let codes = self.admin("GET", "/api/invitation-codes", Value::Null).await;
        let known = codes.as_array().unwrap().iter().find(|known| known["id"] == code["id"]);
        let count = |name: &str| known.unwrap()[name].as_i64().unwrap();
        (count("useCount"), count("userCount"))
    }

    fn later(&self, seconds: i64) {
        self.server.world.now.fetch_add(seconds * 1000, Ordering::Relaxed);
    }
}

#[track_caller]
fn assert_refused(answer: &(u16, Value), status: u16, code: &str) {
    assert_eq!((answer.0, &answer.1["code"]), (status, &json!(code)), "{}", answer.1);
}

#[tokio::test]
async fn a_visitor_registers() {
    let site = Site::new().await;
    let group = site
        .admin("POST", "/api/groups", json!({ "name": "Newcomers", "hue": 10 }))
        .await;
    let code = site.code(json!(1), Value::Null, false).await;
    let letters = code["code"].as_str().unwrap();
    assert_eq!(letters.len(), 14, "{letters}");
    assert_eq!((&code["maxUses"], &code["expiresAt"]), (&json!(1), &Value::Null));

    let typed = json!({ "code": format!(" {} ", letters.to_lowercase()) });
    let (status, session) = site.register("alice", &typed).await;
    assert_eq!(status, 201, "{session}");
    assert_eq!(session["user"]["isAdmin"], false);
    let token = session["token"].as_str().unwrap();
    let (status, me) = site
        .send("GET", "/auth/me", ("x-floway-session", token), Value::Null)
        .await;
    assert_eq!((status, &me["user"]["username"]), (200, &json!("alice")));
    let (_, keys) = site
        .send("GET", "/api/keys", ("x-floway-session", token), Value::Null)
        .await;
    assert_eq!(keys.as_array().unwrap().len(), 1, "{keys}");
    assert_eq!(site.log_in("alice").await.0, 200);

    let users = site.admin("GET", "/api/users", Value::Null).await;
    let alice = users
        .as_array()
        .unwrap()
        .iter()
        .find(|user| user["username"] == "alice");
    assert_eq!(alice.unwrap()["groupIds"], json!([group["id"]]), "{users}");

    assert_eq!(site.used(&code).await, (1, 1));
    assert_refused(&site.register("bob", &code).await, 400, "invitation_code_used_up");
    let unknown = json!({ "code": "NOPE-NOPE" });
    // Whether the name is taken is for those who have a code.
    assert_refused(&site.register("alice", &unknown).await, 400, "invitation_code_invalid");
    let another = site.code(json!(3), Value::Null, false).await;
    assert_refused(&site.register("ALICE", &another).await, 400, "username_taken");
    assert_eq!(site.used(&another).await, (0, 0));
}

#[tokio::test]
async fn a_code_that_serves_once_serves_one_of_many() {
    let site = Site::new().await;
    let code = site.code(json!(2), Value::Null, false).await;
    let names = ["a", "b", "c", "d", "e", "f"];
    let answers = futures_util::future::join_all(names.map(|name| site.register(name, &code))).await;
    let registered = answers.iter().filter(|(status, _)| *status == 201).count();
    assert_eq!(registered, 2, "{answers:?}");
    for answer in answers.iter().filter(|(status, _)| *status != 201) {
        assert_refused(answer, 400, "invitation_code_used_up");
    }
    assert_eq!(site.used(&code).await, (2, 2));
    let users = site.admin("GET", "/api/users", Value::Null).await;
    assert_eq!(users.as_array().unwrap().len(), 3, "{users}");
}

#[tokio::test]
async fn administrators_keep_codes() {
    let site = Site::new().await;
    let body = json!({ "code": "Welcome-2027", "maxUses": null, "validForSeconds": DAY, "allowsReactivation": false });
    let code = site.admin("POST", "/api/invitation-codes", body.clone()).await;
    assert_eq!(code["expiresAt"], "2027-01-16T08:00:00.000Z");
    let mut same = body;
    same["code"] = json!("WELCOME-2027");
    let key = ("x-floway-admin-key", "secret");
    let taken = site.send("POST", "/api/invitation-codes", key, same).await;
    assert_refused(&taken, 400, "invitation_code_taken");
    for (field, value) in [
        ("code", json!("a b")),
        ("maxUses", json!(0)),
        ("validForSeconds", json!(-1)),
    ] {
        let mut wrong = json!({ "maxUses": 1, "validForSeconds": null, "allowsReactivation": false });
        wrong[field] = value;
        assert_eq!(
            site.send("POST", "/api/invitation-codes", key, wrong).await.0,
            400,
            "{field}"
        );
    }

    assert_eq!(site.register("alice", &code).await.0, 201);
    site.later(DAY);
    assert_refused(&site.register("bob", &code).await, 400, "invitation_code_expired");

    let path = format!("/api/invitation-codes/{}", code["id"].as_str().unwrap());
    // Counted from when the code was made, not from now.
    let longer = site.admin("PATCH", &path, json!({ "validForSeconds": 2 * DAY })).await;
    assert_eq!(longer["expiresAt"], "2027-01-17T08:00:00.000Z");
    assert_eq!((&longer["useCount"], &longer["maxUses"]), (&json!(1), &Value::Null));
    assert_eq!(site.register("bob", &code).await.0, 201);
    let limited = site
        .admin("PATCH", &path, json!({ "maxUses": 2, "validForSeconds": null }))
        .await;
    assert_eq!((&limited["expiresAt"], &limited["maxUses"]), (&Value::Null, &json!(2)));
    assert_refused(&site.register("carol", &code).await, 400, "invitation_code_used_up");

    site.admin("DELETE", &path, Value::Null).await;
    assert_eq!(site.send("DELETE", &path, key, Value::Null).await.0, 404);
    assert_eq!(site.send("PATCH", &path, key, json!({ "maxUses": 9 })).await.0, 404);
    assert_refused(&site.register("carol", &code).await, 400, "invitation_code_invalid");

    let (_, session) = site.log_in("alice").await;
    let alice = ("x-floway-session", session["token"].as_str().unwrap());
    assert_eq!(
        site.send("GET", "/api/invitation-codes", alice, Value::Null).await.0,
        403
    );
    let anyone = ("accept", "application/json");
    assert_eq!(
        site.send("GET", "/api/invitation-codes", anyone, Value::Null).await.0,
        401
    );
}

#[tokio::test]
async fn a_disabled_account_comes_back() {
    let site = Site::new().await;
    let plain = site.code(Value::Null, Value::Null, false).await;
    let (_, session) = site.register("alice", &plain).await;
    let id = &session["user"]["id"];
    site.disable(id).await;

    // No code could help, so none is asked for.
    let refusal = json!({ "error": "This account has been disabled." });
    assert_eq!(site.log_in("alice").await, (403, refusal.clone()));

    let code = site.code(json!(2), Value::Null, true).await;
    let wrong = json!({ "username": "alice", "password": "wrong" });
    let (status, answer) = site.visitor("/auth/login", wrong).await;
    assert_eq!((status, &answer["challengeToken"]), (401, &Value::Null));
    let offer = site.log_in("alice").await;
    assert_refused(&offer, 403, "account_disabled");
    let answer = site.reactivate(&offer.1, &plain).await;
    assert_refused(&answer, 400, "invitation_code_not_for_reactivation");
    // A mistake does not cost the attempt.
    let (status, session) = site.reactivate(&offer.1, &code).await;
    assert_eq!((status, &session["user"]["username"]), (200, &json!("alice")));
    assert_eq!(site.log_in("alice").await.0, 200);
    assert_refused(&site.reactivate(&offer.1, &code).await, 400, "sign_in_expired");
    assert_eq!(site.used(&code).await, (1, 1));

    // Disabled again, the same code does not undo it, though it has a use left.
    site.disable(id).await;
    assert_eq!(site.log_in("alice").await, (403, refusal.clone()));
    let another = site.code(json!(1), Value::Null, true).await;
    let offer = site.log_in("alice").await;
    let answer = site.reactivate(&offer.1, &code).await;
    assert_refused(&answer, 400, "invitation_code_already_used");

    // Re-enabled by an administrator meanwhile, it costs no use.
    site.admin("PATCH", &format!("/api/users/{id}"), json!({ "enabled": true }))
        .await;
    assert_eq!(site.reactivate(&offer.1, &another).await.0, 200);
    assert_eq!(site.used(&another).await, (0, 0));

    site.disable(id).await;
    let offer = site.log_in("alice").await;
    site.later(6 * 60);
    assert_refused(&site.reactivate(&offer.1, &another).await, 400, "sign_in_expired");

    site.admin("PATCH", &format!("/api/users/{id}"), json!({ "isAdmin": true }))
        .await;
    assert_eq!(site.log_in("alice").await, (403, refusal));
}

#[tokio::test]
async fn two_factors_are_still_asked_for() {
    let site = Site::new().await;
    let code = site.code(Value::Null, Value::Null, true).await;
    let (_, session) = site.register("alice", &code).await;
    let id = &session["user"]["id"];
    site.server
        .sql(format!(
            "INSERT INTO user_totp (user_id, secret, confirmed_at, last_used_step, created_at)
             VALUES ({id}, 'JBSWY3DPEHPK3PXP', '2027-01-15T08:00:00.000Z', 0, '2027-01-15T08:00:00.000Z')"
        ))
        .await;
    site.disable(id).await;
    let offer = site.log_in("alice").await;
    let (status, answer) = site.reactivate(&offer.1, &code).await;
    assert_eq!((status, &answer["requiresTwoFactor"]), (200, &json!(true)), "{answer}");
    // One person: they registered with it and came back with it.
    assert_eq!(site.used(&code).await, (2, 1));
}

#[tokio::test]
async fn an_account_without_a_password_comes_back() {
    let site = Site::new().await;
    site.settle(true, false).await;
    let code = site.code(json!(1), Value::Null, true).await;
    let offer = site.sign_in_with_github(7).await;
    let (status, session) = site.register_by_oauth(&offer.1, Value::Null).await;
    assert_eq!(status, 201, "{session}");
    site.settle(true, true).await;
    site.disable(&session["user"]["id"]).await;
    let offer = site.sign_in_with_github(7).await;
    assert_refused(&offer, 403, "account_disabled");
    assert_eq!(site.reactivate(&offer.1, &code).await.0, 200);
    assert_eq!(site.sign_in_with_github(7).await.0, 200);
}

#[tokio::test]
async fn who_comes_by_oauth_may_pass_where_no_code_is_needed() {
    let site = Site::new().await;
    site.settle(true, false).await;
    // Nobody could have a code yet.
    assert_eq!(site.sign_in_with_github(7).await.0, 200);

    let group = site.group("Invited").await;
    let access = json!({ "groupIds": [group], "rules": [] });
    let code = site.code(json!(1), Value::Null, false).await;
    let path = format!("/api/invitation-codes/{}", code["id"].as_str().unwrap());
    site.admin("PATCH", &path, json!({ "access": access })).await;

    let first = site.sign_in_with_github(8).await;
    assert_refused(&first, 403, "invitation_code_optional");
    let second = site.sign_in_with_github(9).await;
    let users = site.admin("GET", "/api/users", Value::Null).await;
    assert_eq!(users.as_array().unwrap().len(), 2);

    // A wrong code does not count as none; after it they may still pass.
    let wrong = site.register_by_oauth(&first.1, json!("NOPE-NOPE")).await;
    assert_refused(&wrong, 400, "invitation_code_invalid");
    assert_eq!(site.register_by_oauth(&first.1, Value::Null).await.0, 201);
    assert_eq!(site.access_of("octo-2").await, (json!([]), json!([])));
    assert_eq!(site.used(&code).await, (0, 0));

    assert_eq!(site.register_by_oauth(&second.1, code["code"].clone()).await.0, 201);
    assert_eq!(site.access_of("octo-3").await, (json!([group]), json!([])));
    assert_eq!(site.used(&code).await, (1, 1));
    // Known by now, and the only code is used up.
    assert_eq!(site.sign_in_with_github(8).await.0, 200);
    assert_eq!(site.sign_in_with_github(10).await.0, 200);

    // Passing is over once codes are needed.
    site.code(json!(1), Value::Null, false).await;
    let late = site.sign_in_with_github(11).await;
    site.settle(true, true).await;
    let passed = site.register_by_oauth(&late.1, Value::Null).await;
    assert_refused(&passed, 400, "invitation_code_required");
}

#[tokio::test]
async fn who_comes_by_oauth_registers_by_the_same_rules() {
    let site = Site::new().await;
    let group = site
        .admin("POST", "/api/groups", json!({ "name": "Newcomers", "hue": 10 }))
        .await;
    let register = async |asked: &Value, code: Value| site.register_by_oauth(asked, code).await;
    let users = async || site.admin("GET", "/api/users", Value::Null).await;
    let code = site.code(json!(1), Value::Null, false).await;

    // Signing in alone makes no account.
    let offer = site.sign_in_with_github(7).await;
    assert_refused(&offer, 403, "invitation_code_required");
    assert_eq!(register(&offer.1, json!("")).await.0, 400);
    assert_refused(&register(&offer.1, Value::Null).await, 400, "invitation_code_required");
    assert_refused(
        &register(&offer.1, json!("NOPE-NOPE")).await,
        400,
        "invitation_code_invalid",
    );
    assert_eq!(users().await.as_array().unwrap().len(), 1);

    let other_tab = site.sign_in_with_github(7).await;
    let (status, session) = register(&offer.1, code["code"].clone()).await;
    assert_eq!(
        (status, &session["user"]["username"]),
        (201, &json!("octo")),
        "{session}"
    );
    let known = users().await;
    let octo = known.as_array().unwrap().iter().find(|user| user["username"] == "octo");
    assert_eq!(octo.unwrap()["groupIds"], json!([group["id"]]), "{known}");
    assert_refused(&register(&offer.1, code["code"].clone()).await, 400, "sign_in_expired");
    // The same person again gets the same account, without a code.
    let (status, again) = register(&other_tab.1, code["code"].clone()).await;
    assert_eq!((status, &again["user"]["id"]), (201, &session["user"]["id"]));
    assert_eq!(site.sign_in_with_github(7).await.0, 200);
    assert_eq!(site.used(&code).await, (1, 1));

    let offer = site.sign_in_with_github(8).await;
    assert_refused(
        &register(&offer.1, code["code"].clone()).await,
        400,
        "invitation_code_used_up",
    );
    // The token of one kind of question does not answer the other.
    assert_refused(&site.reactivate(&offer.1, &code).await, 400, "sign_in_expired");
    let another = site.code(json!(1), Value::Null, false).await;
    site.settle(false, true).await;
    assert_refused(
        &register(&offer.1, another["code"].clone()).await,
        403,
        "registration_closed",
    );
    assert_refused(&site.sign_in_with_github(9).await, 403, "registration_closed");
    // Who has an account still gets in.
    assert_eq!(site.sign_in_with_github(7).await.0, 200);

    site.settle(true, false).await;
    let offer = site.sign_in_with_github(9).await;
    let (status, session) = register(&offer.1, Value::Null).await;
    assert_eq!(
        (status, &session["user"]["username"]),
        (201, &json!("octo-2")),
        "{session}"
    );
    assert_eq!(site.used(&another).await, (0, 0));

    site.settle(true, true).await;
    let offer = site.sign_in_with_github(8).await;
    site.later(6 * 60);
    assert_refused(
        &register(&offer.1, another["code"].clone()).await,
        400,
        "sign_in_expired",
    );
}

#[tokio::test]
async fn administrators_say_who_may_register() {
    let site = Site::new().await;
    let anyone = ("accept", "application/json");
    let settings = |enabled: bool, required: bool| json!({ "enabled": enabled, "invitationRequired": required });
    let path = "/api/registration";
    let known = site.send("GET", path, anyone, Value::Null).await;
    assert_eq!(known, (200, settings(true, true)));
    assert_eq!(site.send("PUT", path, anyone, settings(true, false)).await.0, 401);
    let key = ("x-floway-admin-key", "secret");
    assert_eq!(site.send("PUT", path, key, json!({ "enabled": true })).await.0, 400);

    let without = async |username: &str| {
        let body = json!({ "username": username, "password": "pass" });
        site.visitor("/auth/register", body).await
    };
    assert_refused(&without("alice").await, 400, "invitation_code_required");

    site.admin("PUT", path, settings(true, false)).await;
    let (status, session) = without("alice").await;
    assert_eq!((status, &session["user"]["isAdmin"]), (201, &json!(false)));
    let user = ("x-floway-session", session["token"].as_str().unwrap());
    assert_eq!(site.send("PUT", path, user, settings(true, true)).await.0, 403);
    assert_refused(&without("Alice").await, 400, "username_taken");
    // A code that nobody asks for still has to be good, and is used.
    let code = site.code(json!(2), Value::Null, true).await;
    let unknown = json!({ "code": "NOPE-NOPE" });
    assert_refused(&site.register("bob", &unknown).await, 400, "invitation_code_invalid");
    assert_eq!(site.register("bob", &code).await.0, 201);
    assert_eq!(site.used(&code).await, (1, 1));

    site.admin("PUT", path, settings(false, true)).await;
    let known = site.send("GET", path, anyone, Value::Null).await;
    assert_eq!(known, (200, settings(false, true)));
    assert_refused(&without("carol").await, 403, "registration_closed");
    assert_refused(&site.register("carol", &code).await, 403, "registration_closed");
    // Coming back is not registering.
    site.disable(&session["user"]["id"]).await;
    let offer = site.log_in("alice").await;
    assert_eq!(site.reactivate(&offer.1, &code).await.0, 200);
    site.admin("PUT", path, settings(true, true)).await;
    assert_refused(&site.register("carol", &code).await, 400, "invitation_code_used_up");
}

fn uses_models(pattern: &str, is_allowed: bool) -> Value {
    json!({
        "scope": {
            "kind": "upstreamModel",
            "upstreamId": "up_1",
            "model": { "kind": "regex", "value": pattern },
        },
        "values": { "Model.Use": is_allowed },
    })
}

#[tokio::test]
async fn an_account_starts_with_what_its_code_says() {
    let site = Site::new().await;
    let newcomers = site.group("Newcomers").await;
    let testers = site.group("Testers").await;
    let nobody = site.group("Nobody").await;
    let sees = json!({ "scope": { "kind": "upstreams" }, "values": { "Upstream.View": true } });
    let rules = json!([uses_models("^gpt-", true), sees, uses_models(".*", false)]);
    let make = async |access: Value| {
        let body = json!({
            "maxUses": null, "validForSeconds": null, "allowsReactivation": true, "access": access,
        });
        site.admin("POST", "/api/invitation-codes", body).await
    };
    let code = make(json!({ "groupIds": [testers, nobody], "rules": rules })).await;
    assert_eq!(code["access"]["rules"], rules);

    // By password and by OAuth alike, and as often as it is used.
    let (_, session) = site.register("alice", &code).await;
    let offer = site.sign_in_with_github(7).await;
    assert_eq!(site.register_by_oauth(&offer.1, code["code"].clone()).await.0, 201);
    for name in ["alice", "octo"] {
        assert_eq!(
            site.access_of(name).await,
            (json!([testers, nobody]), rules.clone()),
            "{name}"
        );
    }

    // Whoever is re-enabled keeps what they had, and what the code says later
    // is for those who come later.
    let path = format!("/api/invitation-codes/{}", code["id"].as_str().unwrap());
    let less = json!({ "access": { "groupIds": [nobody], "rules": [] } });
    site.admin("PATCH", &path, less).await;
    site.disable(&session["user"]["id"]).await;
    let offer = site.log_in("alice").await;
    assert_eq!(site.reactivate(&offer.1, &code).await.0, 200);
    assert_eq!(site.access_of("alice").await, (json!([testers, nobody]), rules));
    site.register("bob", &code).await;
    assert_eq!(site.access_of("bob").await, (json!([nobody]), json!([])));

    // Of a group that is gone nothing is left, not the group of others either.
    site.admin("DELETE", &format!("/api/groups/{nobody}"), Value::Null)
        .await;
    site.register("carol", &code).await;
    assert_eq!(site.access_of("carol").await, (json!([]), json!([])));

    // Where the code says nothing the server does.
    site.admin("PATCH", &path, json!({ "access": null })).await;
    site.register("dave", &code).await;
    assert_eq!(site.access_of("dave").await, (json!([newcomers]), json!([])));
}

#[tokio::test]
async fn who_registers_without_a_code_starts_with_what_the_settings_say() {
    let site = Site::new().await;
    let newcomers = site.group("Newcomers").await;
    let guests = site.group("Guests").await;
    let testers = site.group("Testers").await;
    let path = "/api/registration/access";
    let known = site.admin("GET", path, Value::Null).await;
    assert_eq!(known, json!({ "access": null, "defaultGroupId": newcomers }));
    site.settle(true, false).await;
    let without = async |username: &str| {
        let body = json!({ "username": username, "password": "pass" });
        assert_eq!(site.visitor("/auth/register", body).await.0, 201);
        site.access_of(username).await
    };
    assert_eq!(without("alice").await, (json!([newcomers]), json!([])));

    let rules = json!([uses_models("^gpt-", true)]);
    let access = json!({ "groupIds": [guests], "rules": rules });
    let saved = site.admin("PUT", path, json!({ "access": access })).await;
    assert_eq!(saved, json!({ "access": access, "defaultGroupId": newcomers }));
    // Neither setting forgets the other, and visitors learn nothing of it.
    site.settle(true, false).await;
    let anyone = ("accept", "application/json");
    let public = site.send("GET", "/api/registration", anyone, Value::Null).await;
    assert_eq!(public, (200, json!({ "enabled": true, "invitationRequired": false })));
    assert_eq!(site.admin("GET", path, Value::Null).await["access"], access);

    assert_eq!(without("bob").await, (json!([guests]), rules.clone()));
    assert_eq!(site.sign_in_with_github(7).await.0, 200);
    assert_eq!(site.access_of("octo").await, (json!([guests]), rules));

    // Who has a code all the same gets what that says.
    let body = json!({
        "maxUses": null, "validForSeconds": null, "allowsReactivation": false,
        "access": { "groupIds": [testers], "rules": [] },
    });
    let code = site.admin("POST", "/api/invitation-codes", body).await;
    site.register("carol", &code).await;
    assert_eq!(site.access_of("carol").await, (json!([testers]), json!([])));

    // Nothing at all is something that can be said.
    let none = json!({ "access": { "groupIds": [], "rules": [] } });
    site.admin("PUT", path, none.clone()).await;
    assert_eq!(without("dave").await, (json!([]), json!([])));

    let (_, session) = site.log_in("alice").await;
    let alice = ("x-floway-session", session["token"].as_str().unwrap());
    assert_eq!(site.send("GET", path, alice, Value::Null).await.0, 403);
    assert_eq!(site.send("PUT", path, alice, none.clone()).await.0, 403);
    assert_eq!(site.send("PUT", path, anyone, none).await.0, 401);
}

#[tokio::test]
async fn what_an_account_starts_with_is_checked_as_its_rules_are() {
    let site = Site::new().await;
    let key = ("x-floway-admin-key", "secret");
    let rule = uses_models("^gpt-", true);
    for access in [
        json!({ "groupIds": [99], "rules": [] }),
        json!({ "groupIds": [] }),
        json!({ "groupIds": [], "rules": [rule, rule] }),
        json!({ "groupIds": [], "rules": [{ "scope": { "kind": "self" }, "values": { "Model.Use": true } }] }),
        json!({ "groupIds": [], "rules": [{ "scope": { "kind": "upstreams" }, "values": {} }] }),
        json!({ "groupIds": [], "rules": [], "isAdmin": true }),
    ] {
        let body = json!({ "access": access });
        let answer = site.send("PUT", "/api/registration/access", key, body.clone()).await;
        assert_eq!(answer.0, 400, "{access}: {}", answer.1);
        let mut code = json!({ "maxUses": 1, "validForSeconds": null, "allowsReactivation": false });
        code["access"] = body["access"].clone();
        let answer = site.send("POST", "/api/invitation-codes", key, code).await;
        assert_eq!(answer.0, 400, "{access}: {}", answer.1);
    }
}

#[tokio::test]
async fn a_code_can_be_for_re_enabling_only() {
    let site = Site::new().await;
    let group = site.group("Testers").await;
    let key = ("x-floway-admin-key", "secret");
    let mut body = json!({
        "maxUses": null, "validForSeconds": null, "allowsRegistration": false, "allowsReactivation": false,
        "access": { "groupIds": [group], "rules": [] },
    });
    // For nothing is not a purpose.
    let path = "/api/invitation-codes";
    assert_eq!(site.send("POST", path, key, body.clone()).await.0, 400);
    body["allowsReactivation"] = json!(true);
    let code = site.admin("POST", path, body).await;
    assert_eq!(
        (&code["allowsRegistration"], &code["access"]),
        (&json!(false), &Value::Null)
    );

    let refusal = "invitation_code_not_for_registration";
    assert_refused(&site.register("alice", &code).await, 400, refusal);
    let offer = site.sign_in_with_github(7).await;
    let typed = site.register_by_oauth(&offer.1, code["code"].clone()).await;
    assert_refused(&typed, 400, refusal);
    site.settle(true, false).await;
    // It is no reason to ask anyone for a code who needs none.
    assert_eq!(site.sign_in_with_github(7).await.0, 200);
    assert_refused(&site.register("alice", &code).await, 400, refusal);
    assert_eq!(site.used(&code).await, (0, 0));

    let plain = site.code(Value::Null, Value::Null, false).await;
    assert_eq!(plain["allowsRegistration"], true);
    let (_, session) = site.register("alice", &plain).await;
    site.disable(&session["user"]["id"]).await;
    let offer = site.log_in("alice").await;
    assert_refused(&offer, 403, "account_disabled");
    assert_eq!(site.reactivate(&offer.1, &code).await.0, 200);
    assert_eq!(site.used(&code).await, (1, 1));

    let path = format!("{path}/{}", code["id"].as_str().unwrap());
    let nothing = json!({ "allowsReactivation": false });
    assert_eq!(site.send("PATCH", &path, key, nothing).await.0, 400);
    let both = site.admin("PATCH", &path, json!({ "allowsRegistration": true })).await;
    assert_eq!(
        (&both["allowsRegistration"], &both["allowsReactivation"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(site.register("bob", &code).await.0, 201);
}

#[tokio::test]
async fn a_note_is_for_administrators() {
    let site = Site::new().await;
    let body = json!({
        "maxUses": 1, "validForSeconds": null, "allowsReactivation": true, "note": " for the testers ",
    });
    let code = site.admin("POST", "/api/invitation-codes", body).await;
    assert_eq!(code["note"], "for the testers");
    let answers = [site.register("alice", &code).await, site.register("bob", &code).await];
    assert_eq!((answers[0].0, answers[1].0), (201, 400));
    assert!(
        answers
            .iter()
            .all(|(_, answer)| !answer.to_string().contains("testers"))
    );

    let path = format!("/api/invitation-codes/{}", code["id"].as_str().unwrap());
    let kept = site.admin("PATCH", &path, json!({ "maxUses": 2 })).await;
    assert_eq!(kept["note"], "for the testers");
    let changed = site.admin("PATCH", &path, json!({ "note": "" })).await;
    assert_eq!(changed["note"], "");
    let key = ("x-floway-admin-key", "secret");
    let long = json!({ "note": "x".repeat(201) });
    assert_eq!(site.send("PATCH", &path, key, long).await.0, 400);
    assert_eq!(site.code(json!(1), Value::Null, false).await["note"], "");
}

#[tokio::test]
async fn administrators_see_who_used_a_code() {
    let site = Site::new().await;
    let code = site.code(json!(9), Value::Null, true).await;
    let path = format!("/api/invitation-codes/{}/uses", code["id"].as_str().unwrap());
    assert_eq!(site.admin("GET", &path, Value::Null).await, json!([]));

    let (_, alice) = site.register("alice", &code).await;
    let alice = &alice["user"]["id"];
    site.later(60);
    let (_, bob) = site.register("bob", &code).await;
    let bob = &bob["user"]["id"];
    site.later(60);
    site.disable(alice).await;
    let offer = site.log_in("alice").await;
    assert_eq!(site.reactivate(&offer.1, &code).await.0, 200);
    site.disable(alice).await;
    site.admin("DELETE", &format!("/api/users/{bob}"), Value::Null).await;

    // The newest first; who is gone still has their name.
    let used = |id: &Value, name: &str, status: &str, kind: &str, minute: &str| {
        json!({
            "userId": id, "username": name, "userStatus": status, "kind": kind,
            "usedAt": format!("2027-01-15T08:{minute}:00.000Z"),
        })
    };
    let expected = json!([
        used(alice, "alice", "disabled", "reactivation", "02"),
        used(bob, "bob", "deleted", "registration", "01"),
        used(alice, "alice", "disabled", "registration", "00"),
    ]);
    assert_eq!(site.admin("GET", &path, Value::Null).await, expected);
    assert_eq!(site.used(&code).await, (3, 2));

    // Of an account that left nothing at all, the use is still there.
    site.server.sql(format!("DELETE FROM users WHERE id = {bob}")).await;
    let uses = site.admin("GET", &path, Value::Null).await;
    assert_eq!(
        (&uses[1]["username"], &uses[1]["userStatus"]),
        (&Value::Null, &json!("deleted"))
    );

    let another = site.code(json!(1), Value::Null, false).await;
    let (_, carol) = site.register("carol", &another).await;
    let carol = ("x-floway-session", carol["token"].as_str().unwrap());
    assert_eq!(site.send("GET", &path, carol, Value::Null).await.0, 403);
    let key = ("x-floway-admin-key", "secret");
    assert_eq!(
        site.send("GET", "/api/invitation-codes/none/uses", key, Value::Null)
            .await
            .0,
        404
    );
}
