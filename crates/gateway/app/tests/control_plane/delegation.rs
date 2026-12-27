//! Accounts under other accounts, which the TypeScript implementation does not
//! have.

use serde_json::{Value, json};

use super::hidden_upstreams::Site;

/// The account that `Site` makes.
const LEAD: i64 = 2;

/// Someone signed in, and their id.
struct Account {
    id: i64,
    session: String,
}

impl Account {
    async fn ask(&self, site: &Site, method: &str, path: &str, body: Value) -> (u16, Value) {
        site.ask(method, path, ("x-floway-session", &self.session), body).await
    }

    async fn send(&self, site: &Site, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.ask(site, method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// The ids of the models it may use.
    async fn models(&self, site: &Site) -> Vec<String> {
        let models = self.send(site, "GET", "/api/models", Value::Null).await;
        let models = models["data"].as_array().unwrap().iter();
        models.map(|model| model["id"].as_str().unwrap().to_owned()).collect()
    }

    async fn code(&self, site: &Site, group: Value) -> Value {
        let body = json!({ "maxUses": 5, "validForSeconds": null, "groupId": group });
        self.send(site, "POST", "/api/team/invitation-codes", body).await
    }

    async fn group(&self, site: &Site, name: &str, limit: Value) -> i64 {
        let body = json!({ "name": name, "hue": 1, "limit": limit });
        let group = self.send(site, "POST", "/api/team/groups", body).await;
        group["id"].as_i64().unwrap()
    }
}

async fn log_in(site: &Site, username: &str) -> (u16, Value) {
    let body = json!({ "username": username, "password": "pass" });
    site.ask("POST", "/auth/login", ("accept", "*/*"), body).await
}

async fn try_register(site: &Site, username: &str, code: &Value) -> (u16, Value) {
    let body = json!({ "username": username, "password": "pass", "invitationCode": code["code"] });
    site.ask("POST", "/auth/register", ("accept", "*/*"), body).await
}

fn account((status, answer): (u16, Value)) -> Account {
    assert!(status < 300, "{status} {answer}");
    Account {
        id: answer["user"]["id"].as_i64().unwrap(),
        session: answer["token"].as_str().unwrap().to_owned(),
    }
}

async fn register(site: &Site, username: &str, code: &Value) -> Account {
    account(try_register(site, username, code).await)
}

async fn grant(site: &Site, kind: &str, id: i64, limits: [Value; 3], passes_on: bool) {
    let [max_codes, max_uses, max_members] = limits;
    let body = json!({
        "allowed": true,
        "maxCodes": max_codes,
        "maxUses": max_uses,
        "maxMembers": max_members,
        "passesOn": passes_on,
    });
    site.admin("PUT", &format!("/api/invitation-grants/{kind}/{id}"), body)
        .await;
}

async fn site_with_lead() -> (Site, Account) {
    let site = Site::new().await;
    grant(&site, "user", LEAD, [Value::Null, Value::Null, Value::Null], false).await;
    let lead = account(log_in(&site, "user").await);
    (site, lead)
}

async fn user(site: &Site, id: i64) -> Value {
    let users = site.admin("GET", "/api/users", Value::Null).await;
    let mut users = users.as_array().unwrap().iter();
    users.find(|user| user["id"] == id).unwrap().clone()
}

/// Lets an account use models by a rule of its own.
async fn allow(site: &Site, kind: &str, id: i64, scope: Value, values: Value) -> i64 {
    let record = json!({ "principal": { "kind": kind, "id": id }, "scope": scope, "sortOrder": 0, "values": values });
    let record = site.admin("POST", "/api/access-records", record).await;
    record["id"].as_i64().unwrap()
}

#[tokio::test]
async fn whoever_is_invited_joins_the_groups_of_the_inviter() {
    let (site, lead) = site_with_lead().await;
    let group = json!({ "name": "Team", "hue": 10, "memberIds": [LEAD] });
    let team = site.admin("POST", "/api/groups", group).await["id"].clone();
    allow(
        &site,
        "group",
        team.as_i64().unwrap(),
        json!({ "kind": "upstreams" }),
        json!({ "Model.Use": true }),
    )
    .await;
    let code = lead.code(&site, Value::Null).await;
    let member = register(&site, "member", &code).await;
    let known = user(&site, member.id).await;
    assert_eq!(known["groupIds"], json!([team]));
    assert_eq!(known["sponsor"]["id"], LEAD);
    assert_eq!(known["sponsor"]["username"], "user");
    assert_eq!(member.models(&site).await, ["chat", "s/chat"]);
    assert!(user(&site, LEAD).await.get("sponsor").is_none());

    // Nobody passes the right to invite on by themselves.
    let me = member.send(&site, "GET", "/auth/me", Value::Null).await;
    assert!(me["user"].get("canManageTeam").is_none(), "{me}");
    let me = lead.send(&site, "GET", "/auth/me", Value::Null).await;
    assert_eq!(me["user"]["canManageTeam"], true, "{me}");
    let body = json!({ "maxUses": 1, "validForSeconds": null });
    let (status, _) = member.ask(&site, "POST", "/api/team/invitation-codes", body).await;
    assert_eq!(status, 403);
    let (status, _) = member
        .ask(&site, "POST", "/api/team/groups", json!({ "name": "x", "hue": 1 }))
        .await;
    assert_eq!(status, 403);

    // A grant of a group holds for those under others only if it says so.
    let team = team.as_i64().unwrap();
    grant(&site, "group", team, [json!(1), json!(1), json!(1)], false).await;
    let allowance = async || member.send(&site, "GET", "/api/team", Value::Null).await["allowance"].clone();
    assert_eq!(allowance().await, Value::Null);
    grant(&site, "group", team, [json!(1), json!(1), json!(1)], true).await;
    assert_eq!(allowance().await["maxCodes"], 1);
}

#[tokio::test]
async fn nobody_may_do_more_than_the_account_above() {
    let (site, lead) = site_with_lead().await;
    let owned = lead.group(&site, "Interns", Value::Null).await;
    let code = lead.code(&site, owned.into()).await;
    let member = register(&site, "member", &code).await;
    // What the owner may, without any rule.
    assert_eq!(member.models(&site).await, ["chat", "s/chat"]);
    let directory = site.admin("GET", "/api/user-directory", Value::Null).await;
    assert_eq!(directory["sponsors"][0]["userId"], member.id, "{directory}");
    assert_eq!(directory["sponsors"][0]["id"], LEAD);
    assert_eq!(
        directory["groupOwners"],
        json!([{ "groupId": owned, "ownerId": LEAD, "limit": null }])
    );

    let limit = async |body: Value| {
        let path = format!("/api/team/groups/{owned}");
        lead.send(&site, "PATCH", &path, json!({ "limit": body })).await;
    };
    limit(json!({ "mode": "only", "models": ["s/chat"] })).await;
    assert_eq!(member.models(&site).await, ["s/chat"]);
    limit(json!({ "mode": "except", "models": ["s/chat"] })).await;
    assert_eq!(member.models(&site).await, ["chat"]);
    // A limit of the account itself counts instead.
    let path = format!("/api/team/members/{}", member.id);
    let own = json!({ "limit": { "mode": "only", "models": ["s/chat"] } });
    lead.send(&site, "PATCH", &path, own).await;
    assert_eq!(member.models(&site).await, ["s/chat"]);
    lead.send(&site, "PATCH", &path, json!({ "limit": null })).await;
    limit(Value::Null).await;

    // An administrator gives the member all, and takes one from the owner.
    let everything = json!({ "Model.Use": true, "Upstream.View": true, "Upstream.Edit": "full" });
    allow(&site, "user", member.id, json!({ "kind": "upstreams" }), everything).await;
    let secret = json!({ "kind": "upstream", "upstreamId": site.upstreams[1] });
    site.allow(secret.clone(), json!({ "Model.Use": false })).await;
    assert_eq!(member.models(&site).await, ["chat"]);
    let resolved = json!({ "principal": { "kind": "user", "id": member.id }, "scope": secret });
    let resolved = site.admin("POST", "/api/access-resolve", resolved).await;
    assert_eq!(resolved["values"]["Model.Use"], false, "{resolved}");
    assert_eq!(resolved["values"]["Upstream.View"], false);
    assert_eq!(resolved["values"]["Upstream.Edit"], "off");
    assert_eq!(
        resolved["caps"]["Model.Use"],
        json!({ "kind": "sponsor", "userId": LEAD })
    );
    let upstreams = member.send(&site, "GET", "/api/upstreams", Value::Null).await;
    assert_eq!(upstreams, json!([]), "{upstreams}");

    // Of the owner's group, too.
    let resolved = json!({ "principal": { "kind": "group", "id": owned }, "scope": secret });
    let resolved = site.admin("POST", "/api/access-resolve", resolved).await;
    assert_eq!(resolved["values"]["Model.Use"], false, "{resolved}");
    assert_eq!(resolved["records"], json!([]), "{resolved}");
}

#[tokio::test]
async fn an_owner_manages_only_its_own() {
    let (site, lead) = site_with_lead().await;
    let owned = lead.group(&site, "Interns", Value::Null).await;
    let member = register(&site, "member", &lead.code(&site, owned.into()).await).await;
    let other = json!({ "username": "other", "password": "pass" });
    let other = site.admin("POST", "/api/users", other).await["user"]["id"].clone();
    let path = format!("/api/team/members/{other}");
    let (status, _) = lead.ask(&site, "PATCH", &path, json!({ "enabled": false })).await;
    assert_eq!(status, 404);

    let path = format!("/api/team/members/{}", member.id);
    let foreign = site
        .admin("POST", "/api/groups", json!({ "name": "Staff", "hue": 1 }))
        .await["id"]
        .clone();
    let (status, _) = lead.ask(&site, "PATCH", &path, json!({ "groupIds": [foreign] })).await;
    assert_eq!(status, 400);
    // The group that an administrator put it into stays, and stays unseen.
    site.admin(
        "PUT",
        &format!("/api/groups/{foreign}/members/{}", member.id),
        Value::Null,
    )
    .await;
    lead.send(&site, "PATCH", &path, json!({ "groupIds": [] })).await;
    assert_eq!(user(&site, member.id).await["groupIds"], json!([foreign]));
    let team = lead.send(&site, "GET", "/api/team", Value::Null).await;
    assert_eq!(team["members"][0]["groupIds"], json!([]), "{team}");
    assert_eq!(team["models"], json!(["chat", "s/chat"]));
    // What it is not told of does not let it use anything.
    assert!(member.models(&site).await.is_empty());

    let (status, _) = lead
        .ask(
            &site,
            "PATCH",
            &format!("/api/team/groups/{foreign}"),
            json!({ "hue": 3 }),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _) = member.ask(&site, "GET", "/api/users", Value::Null).await;
    assert_eq!(status, 403);

    // It sees what the member used.
    let key = json!({ "name": "key" });
    let key = member.send(&site, "POST", "/api/keys", key).await["id"].clone();
    let key = key.as_str().unwrap();
    site.server
        .sql(format!(
            "INSERT INTO usage_requests (key_id, model, upstream, hour, requests)
             VALUES ('{key}', 'chat', '{}', '2027-01-15T05', 7)",
            site.upstreams[0]
        ))
        .await;
    let range = "start=2027-01-15T00&end=2027-01-15T12&bucket=hour&timezone_offset_minutes=0";
    let usage = format!("/api/token-usage/overview?{range}&format=fixed-buckets&group_by=userId");
    let told = lead.send(&site, "GET", &usage, Value::Null).await;
    assert!(told.to_string().contains(r#""requests":7"#), "{told}");
    let told = member.send(&site, "GET", &usage, Value::Null).await;
    assert!(!told.to_string().contains(r#""username":"user""#), "{told}");

    // And disables and enables it, but not after an administrator did.
    lead.send(&site, "PATCH", &path, json!({ "enabled": false })).await;
    assert_eq!(log_in(&site, "member").await.0, 403);
    let (status, _) = member.ask(&site, "GET", "/auth/me", Value::Null).await;
    assert_eq!(status, 401);
    lead.send(&site, "PATCH", &path, json!({ "enabled": true })).await;
    assert_eq!(log_in(&site, "member").await.0, 200);
    let by_admin = format!("/api/users/{}", member.id);
    site.admin("PATCH", &by_admin, json!({ "enabled": false })).await;
    let (status, _) = lead.ask(&site, "PATCH", &path, json!({ "enabled": true })).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn codes_stay_within_what_is_allowed() {
    let (site, lead) = site_with_lead().await;
    grant(&site, "user", LEAD, [json!(1), json!(2), json!(1)], false).await;
    let create = async |max_uses: Value| {
        let body = json!({ "maxUses": max_uses, "validForSeconds": null });
        lead.ask(&site, "POST", "/api/team/invitation-codes", body).await
    };
    assert_eq!(create(Value::Null).await.0, 400);
    assert_eq!(create(json!(3)).await.0, 400);
    let (status, code) = create(json!(2)).await;
    assert_eq!((status, &code["usable"]), (201, &json!(true)));
    assert_eq!(create(json!(1)).await.0, 400);

    // The one member that there may be.
    register(&site, "first", &code).await;
    let refused = async |name: &str| {
        let (status, answer) = try_register(&site, name, &code).await;
        assert_eq!(
            (status, &answer["code"]),
            (400, &json!("invitation_code_withdrawn")),
            "{answer}"
        );
    };
    refused("second").await;
    grant(&site, "user", LEAD, [json!(1), json!(2), json!(5)], false).await;
    let body = json!({ "allowed": false, "maxCodes": null, "maxUses": null, "maxMembers": null });
    site.admin("PUT", &format!("/api/invitation-grants/user/{LEAD}"), body)
        .await;
    refused("second").await;
    grant(&site, "user", LEAD, [json!(1), json!(2), json!(5)], false).await;
    site.admin("PATCH", &format!("/api/users/{LEAD}"), json!({ "enabled": false }))
        .await;
    refused("second").await;
    site.admin("PATCH", &format!("/api/users/{LEAD}"), json!({ "enabled": true }))
        .await;
    register(&site, "second", &code).await;

    // Administrators see whose it is.
    let codes = site.admin("GET", "/api/invitation-codes", Value::Null).await;
    assert_eq!(codes[0]["createdBy"], LEAD, "{codes}");
    let path = format!("/api/invitation-codes/{}", code["id"].as_str().unwrap());
    let (status, _) = site
        .ask_admin("PATCH", &path, json!({ "allowsReactivation": true }))
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn those_below_are_disabled_along() {
    let (site, lead) = site_with_lead().await;
    let first = register(&site, "first", &lead.code(&site, Value::Null).await).await;
    grant(&site, "user", first.id, [Value::Null, Value::Null, Value::Null], false).await;
    let second = register(&site, "second", &first.code(&site, Value::Null).await).await;
    let third = register(&site, "third", &lead.code(&site, Value::Null).await).await;
    lead.send(
        &site,
        "PATCH",
        &format!("/api/team/members/{}", third.id),
        json!({ "enabled": false }),
    )
    .await;

    let lead_path = format!("/api/users/{LEAD}");
    let enabled = async || {
        let mut enabled = Vec::new();
        for id in [first.id, second.id, third.id] {
            enabled.push(user(&site, id).await["enabled"] == true);
        }
        enabled
    };
    site.admin("PATCH", &lead_path, json!({ "enabled": false })).await;
    assert_eq!(enabled().await, [false, false, false]);
    let (status, _) = second.ask(&site, "GET", "/auth/me", Value::Null).await;
    assert_eq!(status, 401);
    // Not one by one while the one above is disabled.
    let (status, _) = site
        .ask_admin("PATCH", &format!("/api/users/{}", first.id), json!({ "enabled": true }))
        .await;
    assert_eq!(status, 400);
    let again = json!({ "maxUses": null, "validForSeconds": null, "allowsReactivation": true });
    site.admin("POST", "/api/invitation-codes", again).await;
    let (status, refusal) = log_in(&site, "first").await;
    assert_eq!((status, refusal.get("challengeToken")), (403, None), "{refusal}");
    assert!(log_in(&site, "user").await.1["challengeToken"].is_string());

    site.admin("PATCH", &lead_path, json!({ "enabled": true })).await;
    assert_eq!(enabled().await, [true, true, false]);

    // Moved away first, they stay.
    let circle = json!({ "sponsorId": second.id });
    let (status, _) = site
        .ask_admin("PUT", &format!("/api/users/{LEAD}/sponsor"), circle)
        .await;
    assert_eq!(status, 400);
    site.admin(
        "PUT",
        &format!("/api/users/{}/sponsor", first.id),
        json!({ "sponsorId": null }),
    )
    .await;
    site.admin("DELETE", &lead_path, Value::Null).await;
    assert_eq!(enabled().await, [true, true, false]);
    assert_eq!(user(&site, third.id).await["sponsor"]["deleted"], true);

    // Those of a deleted account can still be moved.
    site.admin(
        "POST",
        &format!("/api/users/{LEAD}/move-members"),
        json!({ "sponsorId": first.id }),
    )
    .await;
    assert_eq!(user(&site, third.id).await["sponsor"]["id"], first.id);
}

#[tokio::test]
async fn moving_takes_out_of_the_groups_of_the_former_owner() {
    let (site, lead) = site_with_lead().await;
    let owned = lead.group(&site, "Interns", Value::Null).await;
    let member = register(&site, "member", &lead.code(&site, owned.into()).await).await;
    let other = json!({ "username": "other", "password": "pass" });
    let other = site.admin("POST", "/api/users", other).await["user"]["id"].clone();

    let path = format!("/api/users/{LEAD}/move-members");
    site.admin("POST", &path, json!({ "sponsorId": other })).await;
    let known = user(&site, member.id).await;
    assert_eq!((&known["sponsor"]["id"], &known["groupIds"]), (&other, &json!([owned])));
    // The new owner may use nothing.
    assert!(member.models(&site).await.is_empty());
    let groups = site.admin("GET", "/api/groups", Value::Null).await;
    assert_eq!(groups[0]["owner"]["id"], other);

    let path = format!("/api/users/{}/sponsor", member.id);
    site.admin("PUT", &path, json!({ "sponsorId": LEAD })).await;
    assert_eq!(user(&site, member.id).await["groupIds"], json!([]));
}

#[tokio::test]
async fn the_impact_is_told_before_it_is_made() {
    let (site, lead) = site_with_lead().await;
    let owned = lead.group(&site, "Interns", Value::Null).await;
    let code = lead.code(&site, owned.into()).await;
    let member = register(&site, "member", &code).await;
    let admin = async |method: &str, path: &str, impact: &str, body: Value| {
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-floway-admin-key", "secret")
            .header("x-floway-impact", impact)
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        site.request(request).await
    };
    let secret = json!({ "kind": "upstream", "upstreamId": site.upstreams[1] });
    let rule = json!({
        "principal": { "kind": "user", "id": LEAD },
        "scope": secret,
        "sortOrder": 0,
        "values": { "Model.Use": false },
    });
    let (status, answer) = admin("POST", "/api/access-records", "preview", rule.clone()).await;
    assert_eq!(status, 200, "{answer}");
    let impact = &answer["impact"];
    let lost = json!([{ "id": site.upstreams[1], "name": "Secret", "models": ["s/chat"], "remaining": 0 }]);
    let users = impact["users"].as_array().unwrap();
    assert_eq!(users.len(), 2, "{impact}");
    assert_eq!((&users[0]["id"], &users[0]["through"]), (&json!(LEAD), &Value::Null));
    assert_eq!(
        (&users[1]["id"], &users[1]["through"]),
        (&json!(member.id), &json!(LEAD))
    );
    assert_eq!(
        (&users[0]["lost"]["models"], &users[1]["lost"]["models"]),
        (&lost, &lost)
    );
    assert_eq!(impact["groups"][0]["id"], owned);
    assert_eq!(impact["codes"], json!([]));
    // Nothing happened yet.
    assert_eq!(member.models(&site).await, ["chat", "s/chat"]);

    let digest = impact["digest"].as_str().unwrap();
    let limit = json!({ "limit": { "mode": "only", "models": ["chat"] } });
    let path = format!("/api/team/groups/{owned}");
    lead.send(&site, "PATCH", &path, limit).await;
    let (status, answer) = admin("POST", "/api/access-records", digest, rule.clone()).await;
    assert_eq!((status, &answer["code"]), (409, &json!("impact_changed")), "{answer}");
    let users = answer["impact"]["users"].as_array().unwrap();
    assert_eq!(users.len(), 1, "{answer}");
    let digest = answer["impact"]["digest"].as_str().unwrap();
    let (status, answer) = admin("POST", "/api/access-records", digest, rule).await;
    assert_eq!(status, 201, "{answer}");

    let path = format!("/api/users/{LEAD}");
    let (_, answer) = admin("PATCH", &path, "preview", json!({ "enabled": false })).await;
    let users = answer["impact"]["users"].as_array().unwrap();
    assert!(users.iter().all(|user| user["disabled"] == true), "{answer}");
    assert_eq!(users.len(), 2);
    assert_eq!(answer["impact"]["codes"][0]["code"], code["code"]);
    assert_eq!(log_in(&site, "member").await.0, 200);
    let (_, answer) = admin("DELETE", &path, "preview", Value::Null).await;
    assert_eq!(answer["impact"]["users"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_backup_holds_who_is_under_whom() {
    let (site, lead) = site_with_lead().await;
    let limit = json!({ "mode": "except", "models": ["chat"] });
    let owned = lead.group(&site, "Interns", limit.clone()).await;
    register(&site, "member", &lead.code(&site, owned.into()).await).await;
    let backup = site.admin("GET", "/api/export", Value::Null).await;
    assert_eq!(backup["data"]["sponsorships"][0]["sponsorId"], LEAD);
    assert_eq!(backup["data"]["groupOwners"][0]["limit"], limit);
    assert_eq!(backup["data"]["invitationGrants"][0]["allowed"], true);
    for mode in ["merge", "replace"] {
        let body = json!({ "version": backup["version"], "mode": mode, "data": backup["data"] });
        site.admin("POST", "/api/import", body).await;
        let again = site.admin("GET", "/api/export", Value::Null).await;
        for part in ["sponsorships", "groupOwners", "invitationGrants"] {
            assert_eq!(again["data"][part], backup["data"][part], "{mode}");
        }
    }
    // The codes are not in it, and those of accounts do not outlive these.
    assert_eq!(site.admin("GET", "/api/invitation-codes", Value::Null).await, json!([]));
    let member = account(log_in(&site, "member").await);
    assert_eq!(member.models(&site).await, ["s/chat"]);

    let mut circle = backup["data"].clone();
    let sponsor = json!({ "userId": LEAD, "sponsorId": member.id, "createdAt": "2027-01-01T00:00:00.000Z" });
    circle["sponsorships"].as_array_mut().unwrap().push(sponsor);
    let (status, _) = site
        .ask_admin(
            "POST",
            "/api/import",
            json!({ "version": backup["version"], "mode": "merge", "data": circle }),
        )
        .await;
    assert_eq!(status, 400);
}
