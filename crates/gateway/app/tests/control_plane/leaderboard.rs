//! The public leaderboard shows those who chose to be on it, as they chose to
//! be shown, and tells nobody which account a row is about.

use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use super::hidden_upstreams::Site;

impl Site {
    /// Usage of a key: input, cached and output tokens, the first at a price.
    async fn use_tokens(&self, key: &str, hour: &str, [input, cached, output]: [i64; 3]) {
        let at = format!("'{key}', 'chat', 'up_gone', '{hour}', '{{}}'");
        self.server
            .sql(format!(
                "INSERT INTO usage_requests (key_id, model, upstream, hour, pricing_selector, requests) VALUES ({at}, 2);
                 INSERT INTO usage (key_id, model, upstream, hour, pricing_selector, metric, quantity, unit_price) VALUES
                 ({at}, 'input_tokens', '{input}', '0.01'),
                 ({at}, 'input_cache_read_tokens', '{cached}', NULL),
                 ({at}, 'input_audio_seconds', '7', NULL),
                 ({at}, 'output_tokens', '{output}', NULL)"
            ))
            .await;
    }

    async fn admin_key(&self) -> String {
        let key = self.admin("POST", "/api/keys", json!({ "name": "admin's" })).await;
        key["id"].as_str().unwrap().to_owned()
    }

    async fn board(&self, range: &str) -> Value {
        self.get(&format!("/api/leaderboard?range={range}")).await
    }

    async fn join(&self, name: Value) -> (u16, Value) {
        self.ask_user("PUT", "/api/leaderboard/membership", json!({ "name": name }))
            .await
    }
}

const NOW: &str = "2027-01-15T08";

#[tokio::test]
async fn only_those_who_joined_are_shown() {
    let site = Site::new().await;
    let admins = site.admin_key().await;
    site.use_tokens(&admins, NOW, [1000, 0, 0]).await;
    site.use_tokens(&site.key, NOW, [100, 20, 3]).await;
    assert_eq!(site.board("24h").await, json!({ "membership": null, "entries": [] }));

    let (status, answer) = site.join("  Night Owl ".into()).await;
    assert_eq!(
        (status, answer),
        (200, json!({ "membership": { "name": "Night Owl" } }))
    );
    let own = json!({ "name": "Night Owl", "isSelf": true, "requests": 2, "tokens": "123", "cost": "1" });
    let told = site.board("24h").await;
    assert_eq!(told["entries"], json!([own]));

    // An anonymous row does not say whose it is, not even to administrators.
    let anonymous = json!({ "name": null });
    site.admin("PUT", "/api/leaderboard/membership", anonymous).await;
    let told = site.board("24h").await;
    let other = json!({ "name": null, "isSelf": false, "requests": 2, "tokens": "1000", "cost": "10" });
    assert_eq!(told["entries"], json!([other, own]));
    assert_eq!(told["membership"], json!({ "name": "Night Owl" }));
    for path in ["/api/users", "/api/user-directory"] {
        let users = site.admin("GET", path, Value::Null).await;
        assert!(!users.to_string().contains("leaderboard"), "{users}");
    }

    // Saving other preferences changes nothing about it, and cannot.
    let body = json!({ "foldSmallSeries": true, "leaderboard": { "name": "x" } });
    site.ask_user("PATCH", "/api/users/me/preferences", body).await;
    assert_eq!(site.board("24h").await, told);

    let (status, _) = site
        .ask_user("DELETE", "/api/leaderboard/membership", Value::Null)
        .await;
    assert_eq!(status, 200);
    let told = site.board("24h").await;
    assert_eq!(told, json!({ "membership": null, "entries": [other] }));
}

#[tokio::test]
async fn a_disabled_account_is_off_it() {
    let site = Site::new().await;
    site.use_tokens(&site.key, NOW, [100, 20, 3]).await;
    site.join("Owl".into()).await;
    let read = async || {
        let board = site.admin("GET", "/api/leaderboard?range=all", Value::Null).await;
        board["entries"].as_array().unwrap().len()
    };
    assert_eq!(read().await, 1);
    site.admin("PATCH", "/api/users/2", json!({ "enabled": false })).await;
    assert_eq!(read().await, 0);
}

#[tokio::test]
async fn usage_counts_whatever_became_of_its_upstream_and_key() {
    let site = Site::new().await;
    site.use_tokens(&site.key, NOW, [100, 20, 3]).await;
    site.join("Owl".into()).await;
    let read = async || {
        site.server.world.now.fetch_add(60_000, Ordering::Relaxed);
        site.board("24h").await["entries"].clone()
    };
    let used = read().await;
    assert_eq!(used[0]["tokens"], "123");

    // Served by an upstream whose models the user may no longer use.
    let secret = &site.upstreams[1];
    for table in ["usage", "usage_requests"] {
        site.server
            .sql(format!("UPDATE {table} SET upstream = '{secret}'"))
            .await;
    }
    let may_use = async || site.get("/api/models").await.to_string().contains("s/chat");
    assert!(may_use().await);
    site.see_secret("Model.Use", false.into()).await;
    assert!(!may_use().await);
    assert_eq!(read().await, used);

    let path = format!("/api/upstreams/{secret}");
    site.admin("DELETE", &path, Value::Null).await;
    assert_eq!(read().await, used);
    let path = format!("/api/keys/{}", site.key);
    let (status, answer) = site.ask_user("DELETE", &path, Value::Null).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(read().await, used);
}

#[tokio::test]
async fn usage_is_read_once_a_minute() {
    let site = Site::new().await;
    site.join("Owl".into()).await;
    let tokens = async || site.board("24h").await["entries"][0]["tokens"].clone();
    site.use_tokens(&site.key, NOW, [1, 0, 0]).await;
    assert_eq!(tokens().await, "1");
    site.use_tokens(&site.key, "2027-01-15T07", [1, 0, 0]).await;
    site.server.world.now.fetch_add(59_000, Ordering::Relaxed);
    assert_eq!(tokens().await, "1");
    site.server.world.now.fetch_add(1_000, Ordering::Relaxed);
    assert_eq!(tokens().await, "2");
}

#[tokio::test]
async fn ranges_end_with_this_hour() {
    let site = Site::new().await;
    site.join("Owl".into()).await;
    for (hour, tokens) in [
        (NOW, 1),
        ("2027-01-14T09", 10),
        ("2027-01-14T08", 100),
        ("2027-01-08T08", 1000),
        ("2020-01-01T00", 10000),
    ] {
        site.use_tokens(&site.key, hour, [tokens, 0, 0]).await;
    }
    for (range, tokens) in [("24h", "11"), ("7d", "111"), ("30d", "1111"), ("all", "11111")] {
        assert_eq!(site.board(range).await["entries"][0]["tokens"], tokens, "{range}");
    }
    let (status, _) = site.ask_user("GET", "/api/leaderboard?range=1y", Value::Null).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_name_is_of_one_account_only_and_can_be_seen() {
    let site = Site::new().await;
    let taken = json!({ "name": "Night Owl" });
    site.admin("PUT", "/api/leaderboard/membership", taken).await;
    for (name, expected) in [
        ("night owl", 409),
        ("Admin", 409),
        ("", 400),
        ("  ", 400),
        ("a\u{202e}b", 400),
        ("a\u{200b}", 400),
        (&"x".repeat(33), 400),
        (&"\u{732b}".repeat(32), 200),
        ("user", 200),
        ("USER", 200),
    ] {
        let (status, answer) = site.join(name.into()).await;
        assert_eq!(status, expected, "{name:?}: {answer}");
    }
    let (status, _) = site.ask_user("PUT", "/api/leaderboard/membership", json!({})).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn an_api_key_does_not_read_it() {
    let site = Site::new().await;
    let keys = site.get("/api/keys").await;
    let key = keys[0]["key"].as_str().unwrap().to_owned();
    let answer = site
        .ask("GET", "/api/leaderboard?range=24h", ("x-api-key", &key), Value::Null)
        .await;
    assert_eq!(answer.0, 401, "{}", answer.1);
}
