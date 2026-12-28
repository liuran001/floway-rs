//! The availability of models counts what the asking user may use, where
//! the upstreams of a group are one.

use serde_json::{Value, json};

use super::hidden_upstreams::Site;

/// The clock of [`Site`] stands at `2027-01-15T08`.
const NOW: &str = "2027-01-15T08";

impl Site {
    /// Requests of the administrator's key, which the user cannot see.
    async fn record(&self, hour: &str, model: &str, upstream: usize, requests: i64, errors: i64) {
        let upstream = &self.upstreams[upstream];
        let ok = requests - errors;
        let coordinate = format!("'{hour}', 'other', '{model}', '{upstream}', 'chat', 'LOCAL'");
        self.server
            .sql(format!(
                "INSERT INTO performance_summary
                 (hour, key_id, model, upstream, operation, runtime_location, requests, ttft_samples_ok, errors_no_output)
                 VALUES ({coordinate}, {requests}, {ok}, {errors});
                 INSERT INTO performance_buckets
                 (hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count)
                 VALUES ({coordinate}, 'ttft_ms', 100, 200, {ok})"
            ))
            .await;
    }

    async fn availability(&self, range: &str) -> Value {
        self.get(&format!("/api/models/availability?range={range}")).await
    }
}

/// Ids with their requests, errors and named upstreams.
fn counts(told: &Value) -> Value {
    let models = told["models"].as_array().unwrap().iter();
    let row = |model: &Value| {
        let upstreams = model["upstreams"].as_array().unwrap().iter();
        let upstreams: Vec<_> = upstreams.map(|it| it["id"].clone()).collect();
        json!([model["id"], model["requests"], model["errors"], upstreams])
    };
    models.map(row).collect()
}

#[tokio::test]
async fn only_usable_upstreams_count() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    site.record(NOW, "chat", 0, 10, 1).await;
    site.record(NOW, "chat", 1, 20, 10).await;
    site.record(NOW, "gone", 0, 500, 500).await;

    let told = site.availability("24h").await;
    assert_eq!(counts(&told), json!([["chat", 10, 1, []], ["s/chat", 20, 10, []]]));
    assert_eq!(
        (&told["total"]["requests"], &told["total"]["errors"]),
        (&json!(30), &json!(11))
    );
    assert!(!site.upstreams.iter().any(|id| told.to_string().contains(id)), "{told}");
    let median = told["models"][0]["ttftMsP50"].as_f64().unwrap();
    assert!((100.0..200.0).contains(&median), "{median}");
    assert_eq!(told["models"][0]["tpotUsP50"], Value::Null);

    site.see_secret("Upstream.View", true.into()).await;
    let told = site.availability("24h").await;
    assert_eq!(
        counts(&told),
        json!([["chat", 10, 1, []], ["s/chat", 20, 10, [secret]]])
    );

    let scope = json!({ "kind": "upstream", "upstreamId": plain });
    site.allow(scope, json!({ "Model.Use": false })).await;
    let told = site.availability("24h").await;
    assert_eq!(counts(&told), json!([["s/chat", 20, 10, [secret]]]));
    assert_eq!(told["total"]["requests"], 20);
    let all = site
        .admin("GET", "/api/models/availability?range=24h", Value::Null)
        .await;
    assert_eq!(
        counts(&all),
        json!([["chat", 10, 1, [plain]], ["s/chat", 20, 10, [secret]]])
    );
}

#[tokio::test]
async fn an_upstream_with_several_ids_is_counted_once_and_an_alias_by_what_one_may_use() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    let prefix =
        json!({ "prefix": "s/", "addressable": ["prefixed", "unprefixed"], "listed": ["prefixed", "unprefixed"] });
    let changed = json!({ "model_prefix": prefix });
    site.admin("PATCH", &format!("/api/upstreams/{secret}"), changed).await;
    let alias = json!({
        "name": "both",
        "kind": "generation",
        "selection": "first-available",
        "display_name": null,
        "visible_in_models_list": true,
        "on_conflict": "real-only",
        "announced_metadata": null,
        "targets": [
            { "target_model_id": "s/chat", "rules": {} },
            { "target_model_id": "chat", "rules": {} },
        ],
    });
    site.admin("POST", "/api/aliases", alias).await;
    site.record(NOW, "chat", 0, 10, 1).await;
    site.record(NOW, "chat", 1, 20, 10).await;

    let told = site.availability("24h").await;
    let sorted = |told: &Value| {
        let mut counts = counts(told).as_array().unwrap().clone();
        counts.sort_by_key(|row| row[0].to_string());
        counts
    };
    let expected = [
        json!(["both", 30, 11, []]),
        json!(["chat", 30, 11, []]),
        json!(["s/chat", 20, 10, []]),
    ];
    assert_eq!(sorted(&told), expected);
    assert_eq!(told["total"]["requests"], 30);

    let scope = json!({ "kind": "upstream", "upstreamId": plain });
    site.allow(scope, json!({ "Model.Use": false })).await;
    let told = site.availability("24h").await;
    let expected = [
        json!(["both", 20, 10, []]),
        json!(["chat", 20, 10, []]),
        json!(["s/chat", 20, 10, []]),
    ];
    assert_eq!(sorted(&told), expected);
}

#[tokio::test]
async fn a_group_counts_as_one_and_keeps_the_past_of_its_upstreams() {
    let site = Site::new().await;
    let ids = site.upstreams.clone();
    let [plain, secret] = ids.each_ref().map(|id| format!("/api/upstreams/{id}"));
    site.admin("PATCH", &secret, json!({ "model_prefix": null })).await;
    site.record(NOW, "chat", 0, 10, 1).await;
    site.record(NOW, "chat", 1, 20, 10).await;
    let read = async || {
        let told = site.availability("24h").await;
        assert_eq!(told["total"]["requests"], told["models"][0]["requests"]);
        (
            counts(&told),
            told["models"][0]["groups"].clone(),
            told["groups"].clone(),
        )
    };

    // Of upstreams without a group only those count that the user may use.
    let scope = json!({ "kind": "upstream", "upstreamId": ids[0] });
    let denied = json!({ "Model.Use": false, "Upstream.View": true });
    site.allow(scope, denied).await;
    let alone = json!([["chat", 20, 10, []]]);
    assert_eq!(read().await, (alone.clone(), json!([]), json!([])));
    site.admin("PATCH", &plain, json!({ "enabled": false })).await;
    assert_eq!(read().await.0, alone);

    let members = ids.each_ref().map(|id| json!({ "upstreamId": id }));
    let body = json!({ "name": "Relays", "hue": 10, "members": members, "sections": [] });
    let group = site.admin("POST", "/api/upstream-groups", body).await["id"].clone();
    // Nobody is told of a group that has nothing they may see.
    let whole = json!([["chat", 30, 11, []]]);
    assert_eq!(read().await, (whole.clone(), json!([]), json!([])));

    site.see_secret("Upstream.View", true.into()).await;
    let check = async |step: &str| {
        let (counts, groups, names) = read().await;
        assert_eq!(counts, whole, "{step}");
        assert_eq!(
            (&groups[0]["id"], &groups[0]["requests"], &groups[0]["errors"]),
            (&group, &json!(30), &json!(11)),
            "{step}"
        );
        let expected = json!([{ "id": group, "name": "Relays", "hue": 10, "upstreamIds": [ids[1]] }]);
        assert_eq!(names, expected, "{step}");
    };
    check("disabled").await;
    site.admin("PATCH", &plain, json!({ "enabled": true })).await;
    check("enabled, but not for the user").await;
    site.admin("DELETE", &plain, Value::Null).await;
    check("deleted").await;
    let path = format!("/api/upstream-groups/{}", group.as_str().unwrap());
    let kept = json!({ "members": [{ "upstreamId": ids[1] }] });
    let group_now = site.admin("PATCH", &path, kept).await;
    assert_eq!(group_now["members"].as_array().unwrap().len(), 1);
    check("deleted before the group was edited").await;
}

#[tokio::test]
async fn an_upstream_of_a_group_answers_for_a_model_by_the_name_it_has_there() {
    let site = Site::new().await;
    let members = site.upstreams.each_ref().map(|id| json!({ "upstreamId": id }));
    let body = json!({ "name": "Relays", "hue": 10, "members": members, "sections": [] });
    site.admin("POST", "/api/upstream-groups", body).await;
    site.record(NOW, "chat", 0, 10, 1).await;
    site.record(NOW, "chat", 1, 20, 10).await;
    let expected = json!([["chat", 10, 1, []], ["s/chat", 20, 10, []]]);
    assert_eq!(counts(&site.availability("24h").await), expected);
}

#[tokio::test]
async fn slots_cover_the_range_up_to_now() {
    let site = Site::new().await;
    site.record(NOW, "chat", 0, 4, 1).await;
    site.record("2027-01-14T09", "chat", 0, 2, 0).await;
    site.record("2027-01-14T08", "chat", 0, 8, 8).await;
    site.record("2026-12-01T00", "chat", 0, 100, 100).await;

    for (range, start, hours, slots, requests) in [
        ("24h", "2027-01-14T09", 1, 24, 6),
        ("7d", "2027-01-08T09", 6, 28, 14),
        ("30d", "2026-12-16T09", 24, 30, 14),
    ] {
        let told = site.availability(range).await;
        assert_eq!((&told["start"], &told["end"]), (&json!(start), &json!("2027-01-15T09")));
        assert_eq!(told["slotHours"], hours);
        let model = &told["models"][0];
        assert_eq!(model["slots"].as_array().unwrap().len(), slots);
        assert_eq!(model["requests"], requests, "{range}");
        if range == "24h" {
            assert_eq!(
                (&model["slots"][0], &model["slots"][23]),
                (&json!([2, 0]), &json!([4, 1]))
            );
        }
    }
}
