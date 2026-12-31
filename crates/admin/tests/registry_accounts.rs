mod common;
use phoebis_store::{AccountKind, Cancellation, CooldownScope};
use std::sync::Arc;
use std::time::Duration;

use common::{backing_off_parts, delete, get, json, login, patch, post, succeed_token_requests};
use fake_upstream::Respond;

const HOUR: i64 = 3_600_000;

#[tokio::test]
async fn creating_an_api_key_account_verifies_it_and_a_rejected_key_is_refused() {
    let (app, up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/accounts",
        r#"{"id":"console","kind":"api_key","label":"Console","secret":"sk-ant-api03-NEW"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let body = json(created).await;
    assert_eq!(body["state"].as_str(), Some("ready"));
    assert!(body.get("secret").is_none() && !body.to_string().contains("sk-ant-api03-NEW"));
    let probe = up
        .requests()
        .into_iter()
        .find(|r| r.line.starts_with("GET /v1/models?limit=1000"))
        .expect("a discovery request");
    assert!(probe
        .headers
        .iter()
        .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-NEW"));
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"console","kind":"api_key","label":"Again","secret":"sk-ant-api03-NEW"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        409
    );
    up.add_credential_rule(
        "sk-ant-api03-BAD",
        "/v1/models",
        Respond::Json {
            status: 401,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let rejected = post(
        &app,
        "/admin/accounts",
        r#"{"id":"bad","kind":"api_key","label":"Bad","secret":"sk-ant-api03-BAD"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert_eq!(
        get(&app, "/admin/accounts/bad", Some(&cookie))
            .await
            .status(),
        404,
        "a rejected creation leaves no row"
    );
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"Bad Id","kind":"api_key","label":"x","secret":"s"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400
    );
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"o2","kind":"oauth","label":"x","secret":"s"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400,
        "an oauth account takes no secret"
    );
    let oauth = post(
        &app,
        "/admin/accounts",
        r#"{"id":"o2","kind":"oauth","label":"Second"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(json(oauth).await["state"], "unpaired");
}

/// The secret holds a tab between two parts of the key, written as the JSON escape, and no line break. The wire passes
/// a tab, so only the route's own check refuses this secret.
#[tokio::test]
async fn a_create_whose_secret_holds_a_tab_answers_400() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let refused = post(
        &app,
        "/admin/accounts",
        r#"{"id":"tabbed","kind":"api_key","label":"Tabbed","secret":"sk-ant-api03-A\tB"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("secret holds a control character")
    );
    let listed = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    assert!(
        listed["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["id"] != "tabbed"),
        "the refused create left no row"
    );
}

#[tokio::test]
async fn a_creation_whose_key_check_fails_at_the_endpoint_is_refused_and_leaves_no_row() {
    let (app, up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-DOWN",
        "/v1/models",
        Respond::Json {
            status: 500,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let down = post(
        &app,
        "/admin/accounts",
        r#"{"id":"down","kind":"api_key","label":"Down","secret":"sk-ant-api03-DOWN"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(down.status(), 502);
    let body = json(down).await;
    assert_eq!(
        body["error"].as_str(),
        Some("the key check failed: the models endpoint answered 500")
    );
    assert!(
        !body.to_string().contains("sk-ant-api03"),
        "the refusal names no secret"
    );
    assert_eq!(
        get(&app, "/admin/accounts/down", Some(&cookie))
            .await
            .status(),
        404,
        "a refused creation leaves no row"
    );
    // The fake reads the request and closes the connection without a head, and the rule stays scoped to this one
    // credential.
    up.add_credential_rule(
        "sk-ant-api03-GONE",
        "/v1/models",
        Respond::CloseAfterRequest,
    );
    let gone = post(
        &app,
        "/admin/accounts",
        r#"{"id":"gone","kind":"api_key","label":"Gone","secret":"sk-ant-api03-GONE"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(gone.status(), 502);
    let body = json(gone).await;
    assert!(
        body["error"].as_str().is_some_and(
            |e| e.starts_with("the key check failed: the models endpoint is unreachable: ")
        ),
        "{body}"
    );
    assert!(
        !body.to_string().contains("sk-ant-api03"),
        "the refusal names no secret"
    );
    assert_eq!(
        get(&app, "/admin/accounts/gone", Some(&cookie))
            .await
            .status(),
        404,
        "a refused creation leaves no row"
    );
    let retried = post(
        &app,
        "/admin/accounts",
        r#"{"id":"down","kind":"api_key","label":"Down","secret":"sk-ant-api03-NEW"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        retried.status(),
        201,
        "the refused creation left the id free"
    );
}

#[tokio::test]
async fn a_replacement_whose_key_check_fails_at_the_endpoint_leaves_the_stored_key() {
    let (app, up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-DOWN",
        "/v1/models",
        Respond::Json {
            status: 500,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let before = router.snapshot().revision;
    let refused = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"label":"Half","secret":"sk-ant-api03-DOWN"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 502);
    let body = json(refused).await;
    assert_eq!(
        body["error"].as_str(),
        Some("the key check failed: the models endpoint answered 500")
    );
    let row = store.account("direct").unwrap().unwrap();
    assert_eq!(
        (row.label.as_str(), row.state),
        ("Direct", phoebis_store::AccountState::Ready),
        "the edit landed nothing"
    );
    assert_eq!(
        store
            .api_key_credential("direct")
            .unwrap()
            .unwrap()
            .0
            .expose(),
        common::API_KEY,
        "the stored key is still the live one"
    );
    assert_eq!(router.snapshot().revision, before, "nothing was published");
    let probe = up
        .requests()
        .into_iter()
        .rfind(|r| r.line.starts_with("GET /v1/models"))
        .unwrap();
    assert!(
        probe
            .headers
            .iter()
            .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-DOWN"),
        "discovery ran with the staged secret"
    );
}

#[tokio::test]
async fn a_patch_whose_secret_holds_a_line_break_answers_400() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let refused = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"secret":"sk-ant-api03-A\r\nB"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("secret holds a control character")
    );
    assert_eq!(
        store
            .api_key_credential("direct")
            .unwrap()
            .unwrap()
            .0
            .expose(),
        common::API_KEY,
        "the stored key is still the live one"
    );
}

#[tokio::test]
async fn patching_deleting_and_disconnecting_accounts() {
    let (app, _up, _store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        post(&app, "/admin/accounts/direct/pause", "", Some(&cookie))
            .await
            .status(),
        204
    );
    assert!(
        !router.snapshot().account("direct").unwrap().enabled,
        "a pause is published to the router, not only written to the store"
    );
    assert_eq!(
        post(&app, "/admin/accounts/direct/resume", "", Some(&cookie))
            .await
            .status(),
        204
    );
    assert!(
        router.snapshot().account("direct").unwrap().enabled,
        "and so is a resume"
    );
    let patched = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"label":"Direct 2","enabled":false}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(patched.status(), 200);
    let body = json(patched).await;
    assert_eq!(
        (body["label"].as_str(), body["enabled"].as_bool()),
        (Some("Direct 2"), Some(false))
    );
    assert_eq!(
        patch(
            &app,
            "/admin/accounts/business",
            r#"{"secret":"sk-ant-api03-NOPE"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400,
        "an oauth account refuses a secret with 400"
    );
    assert_eq!(
        delete(&app, "/admin/accounts/direct/credentials", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        json(get(&app, "/admin/accounts/direct", Some(&cookie)).await).await["state"],
        "unpaired",
        "an api_key account without its secret is unpaired"
    );
    let rekeyed = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"secret":"sk-ant-api03-AGAIN"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        json(rekeyed).await["state"],
        "ready",
        "a new secret that verifies makes it ready again"
    );
    assert_eq!(
        delete(&app, "/admin/accounts/direct", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        get(&app, "/admin/accounts/direct", Some(&cookie))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn the_admin_routes_store_operator_and_the_pairing_confirm_paired() {
    use phoebis_store::{AccountState, StateCause};
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let read = |id: &str| {
        let row = store.account(id).unwrap().unwrap();
        (row.state, row.state_cause)
    };
    let created = post(
        &app,
        "/admin/accounts",
        r#"{"id":"console","kind":"api_key","label":"Console","secret":"sk-ant-api03-NEW"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(read("console"), (AccountState::Ready, StateCause::Operator));

    // Each route below starts from a word no admin route writes, so the word it leaves is its own.
    store
        .set_state("direct", AccountState::Unpaired, StateCause::Paired)
        .unwrap();
    let rekeyed = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"secret":"sk-ant-api03-AGAIN"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(rekeyed.status(), 200);
    assert_eq!(read("direct"), (AccountState::Ready, StateCause::Operator));

    store
        .set_state("direct", AccountState::Ready, StateCause::Paired)
        .unwrap();
    for route in ["pause", "resume"] {
        assert_eq!(
            post(
                &app,
                &format!("/admin/accounts/direct/{route}"),
                "",
                Some(&cookie)
            )
            .await
            .status(),
            204
        );
        assert_eq!(
            read("direct"),
            (AccountState::Ready, StateCause::Paired),
            "{route} moves the flag and leaves the word"
        );
    }

    store
        .set_state(
            "direct",
            AccountState::FundingRequired,
            StateCause::FundingRefused,
        )
        .unwrap();
    assert_eq!(
        post(
            &app,
            "/admin/accounts/direct/clear-funding",
            "",
            Some(&cookie)
        )
        .await
        .status(),
        204
    );
    assert_eq!(read("direct"), (AccountState::Ready, StateCause::Operator));

    store
        .set_state("direct", AccountState::Ready, StateCause::Paired)
        .unwrap();
    assert_eq!(
        delete(&app, "/admin/accounts/direct/credentials", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        read("direct"),
        (AccountState::Unpaired, StateCause::Operator),
        "an api_key slot rests unpaired after its disconnect, under the same word"
    );

    let id = common::exchanged_session_for(&app, &cookie, "business").await;
    assert_eq!(
        post(
            &app,
            &format!("/admin/oauth/sessions/{id}/confirm"),
            "",
            Some(&cookie)
        )
        .await
        .status(),
        200
    );
    assert_eq!(read("business"), (AccountState::Ready, StateCause::Paired));
    assert_eq!(
        delete(&app, "/admin/accounts/business/credentials", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        read("business"),
        (AccountState::Disconnected, StateCause::Operator)
    );
}

#[tokio::test]
async fn the_account_create_answers_its_own_sentence_to_an_object_that_lacks_id_kind_or_label() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let accounts = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    for body in [
        r#"{"kind":"oauth","label":"No id"}"#,
        r#"{"id":"nokind","label":"No kind"}"#,
        r#"{"id":"nolabel","kind":"oauth"}"#,
    ] {
        let refused = post(&app, "/admin/accounts", body, Some(&cookie)).await;
        let status = refused.status().as_u16();
        assert_eq!(
            (status, json(refused).await["error"].clone()),
            (
                400,
                serde_json::json!("body must carry id, kind, and label")
            ),
            "{body}"
        );
    }
    assert_eq!(
        json(get(&app, "/admin/accounts", Some(&cookie)).await).await,
        accounts,
        "the refused creates left no row"
    );
}

#[tokio::test]
async fn the_account_login_and_pairing_inputs_refuse_an_unknown_member() {
    struct Row {
        method: &'static str,
        route: String,
        body: String,
        with_member: String,
        sentence: &'static str,
        admitted: u16,
        admitted_as: Option<String>,
    }
    let h = common::admin_parts_polled().await;
    let cookie = login(&h.app, "admin-secret").await;
    // A pairing that the refused start had left would answer this second session's start with a 409.
    let other = login(&h.app, "admin-secret").await;
    let block = br#"{"cedar_ember":{"eligible":true,"grants":[{
        "clears":["five_hour"],"ends_at":"2026-12-01T00:00:00Z","id":"rg-b-1","label":"Launch reset",
        "resets_left":1,"resets_total":1,"starts_at":"2026-10-01T00:00:00Z","usable_now":true}]}}"#;
    let block = phoebis_oauth::parse_limit_resets(block).unwrap().unwrap();
    let business = h.store.account("business").unwrap().unwrap();
    assert!(h
        .store
        .set_limit_resets(
            "business",
            business.incarnation,
            business.lifecycle_generation,
            0,
            Some(&serde_json::to_string(&block).unwrap()),
            common::NOW,
        )
        .unwrap());
    let started = post(
        &h.app,
        "/admin/oauth/sessions",
        r#"{"account_id":"business"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(started.status(), 201);
    let started = json(started).await;
    let pairing = format!("/admin/oauth/sessions/{}", started["id"].as_str().unwrap());
    let url = started["authorization_url"].as_str().unwrap();
    let state = url.split("state=").nth(1).unwrap();
    let rows = [
        Row {
            method: "POST",
            route: "/admin/accounts".into(),
            body: r#"{"id":"extra","kind":"oauth","label":"Extra"}"#.into(),
            with_member: r#"{"id":"extra","kind":"oauth","label":"Extra","region":"eu"}"#.into(),
            sentence: "body must carry id, kind, and label",
            admitted: 201,
            admitted_as: Some(cookie.clone()),
        },
        Row {
            method: "PATCH",
            route: "/admin/accounts/direct".into(),
            body: r#"{"label":"Renamed"}"#.into(),
            with_member: r#"{"label":"Renamed","enabeld":false}"#.into(),
            sentence: "body holds a member this route does not take, or a value of another type",
            admitted: 200,
            admitted_as: Some(cookie.clone()),
        },
        Row {
            method: "POST",
            route: "/admin/session".into(),
            body: r#"{"secret":"admin-secret"}"#.into(),
            with_member: r#"{"secret":"admin-secret","stay_loged_in":true}"#.into(),
            sentence: "body must carry a secret",
            admitted: 204,
            admitted_as: None,
        },
        Row {
            method: "POST",
            route: "/admin/oauth/sessions".into(),
            body: r#"{"account_id":"extra"}"#.into(),
            with_member: r#"{"account_id":"extra","logn":"console"}"#.into(),
            sentence: "body must carry an account_id or a new account",
            admitted: 201,
            admitted_as: Some(other.clone()),
        },
        Row {
            method: "POST",
            route: "/admin/oauth/sessions".into(),
            body: r#"{"new":{"id":"fresh","label":"Fresh"}}"#.into(),
            with_member: r#"{"new":{"id":"fresh","label":"Fresh","kind":"oauth"}}"#.into(),
            sentence: "body must carry an account_id or a new account",
            admitted: 201,
            admitted_as: Some(other.clone()),
        },
        Row {
            method: "POST",
            route: format!("{pairing}/callback"),
            body: format!(r#"{{"code":"CODE123","state":"{state}"}}"#),
            with_member: format!(r#"{{"code":"CODE123","state":"{state}","scope":"user"}}"#),
            sentence: "body must carry the callback url, or a code and a state",
            admitted: 200,
            admitted_as: Some(cookie.clone()),
        },
        Row {
            method: "POST",
            route: "/admin/accounts/business/limit-resets/rg-b-1/use".into(),
            body: "{}".into(),
            with_member: r#"{"expected_revison":1}"#.into(),
            sentence: "body holds a member this route does not take, or a value of another type",
            admitted: 200,
            admitted_as: Some(cookie.clone()),
        },
    ];
    for row in rows {
        let case = format!("{} {} {}", row.method, row.route, row.with_member);
        let accounts = json(get(&h.app, "/admin/accounts", Some(&cookie)).await).await;
        let session = json(get(&h.app, &pairing, Some(&cookie)).await).await;
        let upstream = h.up.requests().len();
        // The login takes no cookie, and each other refused body goes out under the first session.
        let refused_as = row.admitted_as.as_ref().map(|_| cookie.as_str());
        let refused = match row.method {
            "PATCH" => patch(&h.app, &row.route, &row.with_member, refused_as).await,
            _ => post(&h.app, &row.route, &row.with_member, refused_as).await,
        };
        let status = refused.status().as_u16();
        let opened = refused.headers().contains_key("set-cookie");
        // Ahead of the sentence, since an admitted login answers no body to read it from.
        assert_eq!((status, opened), (400, false), "{case}");
        assert_eq!(json(refused).await["error"], row.sentence, "{case}");
        assert_eq!(
            (
                json(get(&h.app, "/admin/accounts", Some(&cookie)).await).await,
                json(get(&h.app, &pairing, Some(&cookie)).await).await,
                h.up.requests().len(),
            ),
            (accounts, session, upstream),
            "the refused body wrote nothing and sent nothing: {case}"
        );
        let admitted_as = row.admitted_as.as_deref();
        let admitted = match row.method {
            "PATCH" => patch(&h.app, &row.route, &row.body, admitted_as).await,
            _ => post(&h.app, &row.route, &row.body, admitted_as).await,
        };
        assert_eq!(
            admitted.status().as_u16(),
            row.admitted,
            "the same body with no such member is admitted: {} {} {}",
            row.method,
            row.route,
            row.body
        );
    }
}

#[tokio::test]
async fn a_rejected_replacement_secret_leaves_the_original_credential_and_the_snapshot_unchanged() {
    let (app, up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-BAD",
        "/v1/models",
        Respond::Json {
            status: 401,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let before = router.snapshot().revision;
    let refused = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"enabled":false,"label":"Half","secret":"sk-ant-api03-BAD"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    let row = store.account("direct").unwrap().unwrap();
    assert_eq!(
        (row.label.as_str(), row.enabled, row.state),
        ("Direct", true, phoebis_store::AccountState::Ready),
        "no field was half-applied"
    );
    assert_eq!(
        store
            .api_key_credential("direct")
            .unwrap()
            .unwrap()
            .0
            .expose(),
        common::API_KEY,
        "the original key is still the live one"
    );
    assert_eq!(router.snapshot().revision, before, "nothing was published");
    let probe = up
        .requests()
        .into_iter()
        .rfind(|r| r.line.starts_with("GET /v1/models"))
        .unwrap();
    assert!(
        probe
            .headers
            .iter()
            .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-BAD"),
        "discovery ran with the staged secret"
    );
}

#[tokio::test]
async fn a_write_whose_reload_fails_answers_503_and_publishes_on_the_next_reload() {
    let (app, _up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    store.debug_fail_next_load();
    let refused = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"label":"Written"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 503);
    let body = json(refused).await;
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("could not be reloaded"));
    assert_eq!(
        store.account("direct").unwrap().unwrap().label,
        "Written",
        "the row was written"
    );
    assert_eq!(
        router.snapshot().account("direct").unwrap().label,
        "Direct",
        "the snapshot still shows the old label"
    );
    router.reload().await.unwrap();
    assert_eq!(
        router.snapshot().account("direct").unwrap().label,
        "Written"
    );
}

#[tokio::test]
async fn a_disconnect_between_the_exchange_and_the_confirm_answers_a_conflict() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let id = common::exchanged_session_for(&app, &cookie, "business").await;
    store
        .bump_lifecycle("business", phoebis_store::StateCause::Operator)
        .unwrap();
    let confirmed = post(
        &app,
        &format!("/admin/oauth/sessions/{id}/confirm"),
        "",
        Some(&cookie),
    )
    .await;
    assert_eq!(confirmed.status(), 409);
    assert_eq!(
        json(confirmed).await["error"],
        "the account was disconnected while pairing"
    );
}

#[tokio::test]
async fn the_catalog_route_answers_the_live_list_caches_it_and_refreshes_on_demand() {
    let (app, up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    up.set_rule_after(
        0,
        "/v1/models",
        Respond::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "data": [
                    { "id": "claude-opus-5", "display_name": "Claude Opus 5", "created_at": "2025-11-01", "max_input_tokens": 1_000_000, "max_tokens": 64_000 },
                    { "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5", "created_at": "2025-09-29", "max_input_tokens": 1_000_000, "max_tokens": 128_000 },
                ],
            })
            .to_string()
            .into_bytes(),
        },
    );
    let probes = || {
        up.requests()
            .iter()
            .filter(|r| r.line.starts_with("GET /v1/models"))
            .count()
    };
    let listed = json(get(&app, "/admin/accounts/direct/catalog", Some(&cookie)).await).await;
    let models = listed["models"].as_array().unwrap();
    assert_eq!(
        models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["claude-opus-5", "claude-sonnet-4-5"],
        "sorted by id"
    );
    assert_eq!(models[0]["display_name"], "Claude Opus 5");
    assert_eq!(models[0]["created_at"], "2025-11-01");
    assert_eq!(models[0]["max_input_tokens"], 1_000_000);
    assert_eq!(models[0]["max_tokens"], 64_000);
    assert!(listed["error"].is_null());

    let before = probes();
    let second = json(get(&app, "/admin/accounts/direct/catalog", Some(&cookie)).await).await;
    assert_eq!(
        second["models"].as_array().unwrap().len(),
        2,
        "the cache answers"
    );
    assert_eq!(probes(), before, "a second GET adds no probe");

    let refreshed = json(
        get(
            &app,
            "/admin/accounts/direct/catalog?refresh=1",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(refreshed["models"].as_array().unwrap().len(), 2);
    assert_eq!(probes(), before + 1, "?refresh=1 adds one");

    up.set_rule_after(
        0,
        "/v1/models",
        Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let failed = json(
        get(
            &app,
            "/admin/accounts/direct/catalog?refresh=1",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(failed["models"].as_array().unwrap().len(), 0);
    assert_eq!(failed["error"], "the models endpoint answered 503");
}

#[tokio::test]
async fn the_catalog_route_answers_the_effort_levels_a_row_lists_and_an_empty_list_without() {
    let (app, up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let listed = json(get(&app, "/admin/accounts/direct/catalog", Some(&cookie)).await).await;
    assert_eq!(listed["models"][0]["id"], "claude-sonnet-4-5");
    assert_eq!(
        listed["models"][0]["effort_levels"],
        serde_json::json!(["low", "medium", "high"])
    );

    up.set_rule_after(
        0,
        "/v1/models",
        Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"data":[{"id":"claude-sonnet-4-5","type":"model"}]}"#.to_vec(),
        },
    );
    let refreshed = json(
        get(
            &app,
            "/admin/accounts/direct/catalog?refresh=1",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        refreshed["models"][0]["effort_levels"],
        serde_json::json!([]),
        "a listing that names no levels answers an empty list, never null"
    );
}

#[tokio::test]
async fn cooldowns_and_funding_are_cleared_by_an_operator_and_shown_on_the_account() {
    let (app, _up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    router
        .report(phoebis_routing::Report::Cooldown {
            account_id: "direct".into(),
            row: phoebis_store::CooldownRow {
                account_id: "direct".into(),
                scope: CooldownScope::Model("claude-opus-5".into()),
                until: common::NOW + 60_000,
                set_at: 0,
                reason: "rate_limit".into(),
                window: "retry_after".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            generations: phoebis_routing::Generations {
                incarnation: 1,
                lifecycle: 1,
                credential: 1,
            },
        })
        .await;
    // The task records the cooldown in its own state before it queues the write, so a row on disk means the
    // snapshot the admin route reads already has it.
    fake_upstream::wait_for(std::time::Duration::from_secs(2), || {
        store
            .load_routing()
            .unwrap()
            .cooldowns
            .into_iter()
            .find(|c| c.scope == CooldownScope::Model("claude-opus-5".into()))
    })
    .await;
    let shown = json(get(&app, "/admin/accounts/direct", Some(&cookie)).await).await;
    assert_eq!(shown["cooldowns"][0]["scope"], "model:claude-opus-5");
    assert_eq!(
        delete(
            &app,
            "/admin/accounts/direct/cooldowns/model:claude-opus-5",
            Some(&cookie)
        )
        .await
        .status(),
        204
    );
    assert_eq!(
        delete(
            &app,
            "/admin/accounts/direct/cooldowns/model:claude-opus-5",
            Some(&cookie)
        )
        .await
        .status(),
        404
    );
    assert_eq!(
        post(
            &app,
            "/admin/accounts/direct/clear-funding",
            "",
            Some(&cookie)
        )
        .await
        .status(),
        409,
        "not in funding_required"
    );
    store
        .set_state(
            "direct",
            phoebis_store::AccountState::FundingRequired,
            phoebis_store::StateCause::Operator,
        )
        .unwrap();
    assert_eq!(
        post(
            &app,
            "/admin/accounts/direct/clear-funding",
            "",
            Some(&cookie)
        )
        .await
        .status(),
        204
    );
    assert_eq!(
        json(get(&app, "/admin/accounts/direct", Some(&cookie)).await).await["state"],
        "ready"
    );
}

#[tokio::test]
async fn an_account_answers_its_funding_retry_while_marked_and_null_once_the_operator_clears_it() {
    use phoebis_store::{AccountState, StateCause};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let retry_at = || {
        let app = parts.app.clone();
        let cookie = cookie.clone();
        async move {
            let shown = json(get(&app, "/admin/accounts/direct", Some(&cookie)).await).await;
            assert!(
                shown.as_object().unwrap().contains_key("funding_retry_at"),
                "the member is answered on every account: {shown}"
            );
            shown["funding_retry_at"].clone()
        }
    };
    assert!(retry_at().await.is_null(), "a ready account has no retry");
    let snapshot = parts.router.snapshot();
    let row = snapshot.account("direct").unwrap();
    parts
        .router
        .report(phoebis_routing::Report::AccountState {
            account_id: "direct".into(),
            state: AccountState::FundingRequired,
            generations: phoebis_routing::Generations {
                incarnation: row.incarnation,
                lifecycle: row.lifecycle_generation,
                credential: snapshot.credential_generation("direct").unwrap_or(1),
            },
            cause: StateCause::FundingRefused,
            detail: None,
            dispatched_ordinal: None,
        })
        .await;
    fake_upstream::wait_for(std::time::Duration::from_secs(2), || {
        parts
            .store
            .account("direct")
            .unwrap()
            .filter(|row| row.state == AccountState::FundingRequired)
    })
    .await;
    assert_eq!(retry_at().await, common::NOW + 300_000);
    // The Clear's reload starts after the mark's stamp, so it reads the registry the Clear wrote.
    common::step(&parts, std::time::Duration::from_secs(1));
    assert_eq!(
        post(
            &parts.app,
            "/admin/accounts/direct/clear-funding",
            "",
            Some(&cookie)
        )
        .await
        .status(),
        204
    );
    assert!(
        retry_at().await.is_null(),
        "the operator's Clear drops the retry"
    );
    assert!(
        parts.router.funding_retries().await.unwrap().is_empty(),
        "the reload after the Clear dropped the entry, not the view alone"
    );
}

#[tokio::test]
async fn an_account_row_answers_the_fast_lane_the_router_holds_and_null_before_any_reading() {
    use phoebis_relay::{FAST_INPUT, FAST_OUTPUT};
    use phoebis_routing::{UtilizationSample, WindowReading, WindowSource, FIVE_HOUR};
    let (app, _up, _store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let row = |id: &'static str| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move { json(get(&app, &format!("/admin/accounts/{id}"), Some(&cookie)).await).await }
    };
    assert!(
        row("direct").await["fast_lane"].is_null(),
        "no answer has carried the fast headers yet"
    );
    let reading = |utilization: f64, reset: i64| WindowReading {
        utilization,
        reset: Some(common::NOW + reset),
        observed_at: common::NOW,
        source: WindowSource::Head,
        plan: None,
        tier: None,
    };
    let sample = |windows: &[(&str, WindowReading)]| {
        windows.iter().fold(
            UtilizationSample {
                observed_at: common::NOW,
                ..UtilizationSample::default()
            },
            |sample, (window, r)| sample.with(window, r.clone()),
        )
    };
    router
        .report(phoebis_routing::Report::Sample {
            account_id: "direct".into(),
            sample: sample(&[
                (FAST_INPUT, reading(0.42, 30_000)),
                (FAST_OUTPUT, reading(0.08, 20_000)),
            ]),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    // A plan window alone is no fast reading, so this account's row keeps its null.
    router
        .report(phoebis_routing::Report::Sample {
            account_id: "business".into(),
            sample: sample(&[(FIVE_HOUR, reading(0.5, 60_000))]),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    fake_upstream::wait_for_async(std::time::Duration::from_secs(2), || {
        let router = router.clone();
        async move {
            let samples = router.samples().await.unwrap();
            let held = |id: &str, window: &str| {
                samples
                    .iter()
                    .any(|(a, s)| a == id && s.reading(window).is_some())
            };
            (held("direct", FAST_OUTPUT) && held("business", FIVE_HOUR)).then_some(())
        }
    })
    .await;
    let lane = row("direct").await["fast_lane"].clone();
    assert_eq!(
        lane,
        serde_json::json!({
            "input": { "utilization": 0.42, "resets_at": common::NOW + 30_000, "observed_at": common::NOW },
            "output": { "utilization": 0.08, "resets_at": common::NOW + 20_000, "observed_at": common::NOW },
        })
    );
    assert!(row("business").await["fast_lane"].is_null());
    let listed = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    let listed_lane = |id: &str| {
        listed["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id)
            .map(|a| a["fast_lane"].clone())
    };
    assert_eq!(
        listed_lane("direct"),
        Some(lane),
        "the list answers the same pair"
    );
    assert_eq!(listed_lane("business"), Some(serde_json::Value::Null));
}

#[tokio::test]
async fn a_second_slot_cannot_be_paired_to_an_upstream_account_the_first_holds() {
    // The same login the pairing test drives, against a slot whose upstream account is already bound to `business`.
    let (app, _up) = common::admin_app_paired().await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"second","kind":"oauth","label":"Second"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        201
    );
    let id = common::exchanged_session_for(&app, &cookie, "second").await;
    let confirmed = post(
        &app,
        &format!("/admin/oauth/sessions/{id}/confirm"),
        "",
        Some(&cookie),
    )
    .await;
    assert_eq!(confirmed.status(), 409);
    assert!(json(confirmed).await["error"]
        .as_str()
        .unwrap()
        .contains("already paired"));
}

#[tokio::test]
async fn the_account_view_carries_its_profile_windows_pool_totals_and_models() {
    use phoebis_ledger::{
        AttemptRecord, ExtraUsageSampleRecord, QuotaSampleRecord, Record, RequestRecord,
    };
    use phoebis_store::{AccountState, StateCause, SubscriptionRow};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    parts
        .store
        .set_state("business", AccountState::Ready, StateCause::Paired)
        .unwrap();
    parts.store.set_profile(
        "business",
        r#"{"account":{"uuid":"u","email":"business@example.invalid","display_name":"Biz","has_claude_max":true},"organization":{"uuid":"o","name":"Biz Org","organization_type":"claude_max","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_max_5x","has_extra_usage_enabled":true,"subscription_created_at":"2026-03-14T10:00:00Z","claude_code_trial_ends_at":"2026-10-02T00:00:00+00:00"}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_max_5x".into()),
            since: Some(1_773_482_400_000),
            trial_ends_at: Some(1_790_899_200_000),
        },
    ).unwrap();
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":2}]}"#, Some(&cookie)).await;
    let bucket = phoebis_ledger::bucket_of(now - 60_000);
    parts
        .db
        .insert_samples(
            &[
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "five_hour".into(),
                    utilization: Some(0.62),
                    reset_at: Some(now + 3_600_000),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "seven_day_fable".into(),
                    utilization: Some(0.1),
                    reset_at: None,
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
            ],
            Some(&ExtraUsageSampleRecord {
                account_id: "business".into(),
                bucket,
                is_enabled: true,
                in_use: Some(false),
                monthly_limit: Some(5_000),
                used_credits: Some(1_234),
                utilization: Some(0.25),
                currency: Some("USD".into()),
                disabled_reason: None,
                overage_reset: None,
                source: phoebis_ledger::SampleSource::Poll,
                spend_limit_minor: None,
                spend_used_minor: None,
                spend_percent: None,
                spend_currency: None,
                spend_exponent: None,
            }),
        )
        .unwrap();
    for (id, at) in [
        ("r1", now - 3_600_000),
        ("r2", now - 3 * 86_400_000),
        ("r3", now - 30 * 86_400_000),
    ] {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: at,
                finished_at: Some(at + 100),
                key_id: Some("k".into()),
                pool_id: Some("main".into()),
                model: "claude-sonnet-5".into(),
                canonical_model: "claude-sonnet-5".into(),
                kind: "inference".into(),
                origin: "client".into(),
                status: Some(200),
                outcome: "succeeded".into(),
                attempts: 1,
                ..Default::default()
            },
            attempts: vec![AttemptRecord {
                request_id: id.into(),
                attempt: 1,
                account_id: "business".into(),
                account_kind: AccountKind::Oauth,
                started_at: at,
                outcome: "succeeded".into(),
                input_tokens: Some(10),
                output_tokens: Some(5),
                ..Default::default()
            }],
            bodies: None,
        });
    }
    common::landed(&parts, "r3").await;
    let accounts = common::wait_json(&parts.app, "/admin/accounts", &cookie, |v| {
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "business" && a["requests"]["lifetime"].as_u64() == Some(3))
    })
    .await;
    let listed = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "business")
        .unwrap()
        .clone();
    assert_eq!(
        (
            listed["profile"]["rate_limit_tier"].as_str(),
            listed["profile"]["billing_type"].as_str(),
            listed["profile"]["has_extra_usage_enabled"].as_bool()
        ),
        (
            Some("default_claude_max_5x"),
            Some("stripe_subscription"),
            Some(true)
        )
    );
    assert_eq!(
        listed["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["five_hour", "seven_day_fable"],
        "sorted by id"
    );
    assert_eq!(listed["windows"][0]["utilization"].as_f64(), Some(0.62));
    assert_eq!(
        (
            listed["extra_usage"]["monthly_limit"].as_u64(),
            listed["extra_usage"]["in_use"].as_bool()
        ),
        (Some(5_000), Some(false))
    );
    assert_eq!(
        (
            listed["pool"]["pool_id"].as_str(),
            listed["pool"]["priority"].as_u64()
        ),
        (Some("main"), Some(2))
    );
    let unpooled = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "direct")
        .unwrap();
    assert_eq!(
        unpooled.as_object().unwrap().get("pool"),
        Some(&serde_json::Value::Null),
        "an account in no pool answers a null pool"
    );
    assert_eq!(
        (
            listed["requests"]["last_24h"].as_u64(),
            listed["requests"]["last_7d"].as_u64()
        ),
        (Some(1), Some(2))
    );
    assert_eq!(listed["profile"]["display_name"], "Biz");
    assert_eq!(
        listed["subscription"],
        serde_json::json!({
            "plan": "max_5x",
            "tier": "default_claude_max_5x",
            "since": 1_773_482_400_000_i64,
            "trial_ends_at": 1_790_899_200_000_i64,
            "ends_at": null,
        }),
        "never canceled, so the stored end is null"
    );
    assert_eq!(listed["canceled"], false);
    let direct = json(get(&parts.app, "/admin/accounts/direct", Some(&cookie)).await).await;
    assert!(
        direct["profile"].is_null()
            && direct["extra_usage"].is_null()
            && direct["windows"].as_array().unwrap().is_empty()
            && direct["subscription"].is_null()
    );
    // An OAuth account whose profile carries none of the five fields answers every subscription field null,
    // the same as a row never written.
    assert_eq!(
        post(
            &parts.app,
            "/admin/accounts",
            r#"{"id":"second","kind":"oauth","label":"Second"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        201
    );
    parts
        .store
        .set_profile(
            "second",
            r#"{"account":{"uuid":"s","email":"second@example.invalid"}}"#,
            &SubscriptionRow::default(),
        )
        .unwrap();
    let second = json(get(&parts.app, "/admin/accounts/second", Some(&cookie)).await).await;
    assert_eq!(
        second["subscription"],
        serde_json::json!({"plan": null, "tier": null, "since": null, "trial_ends_at": null, "ends_at": null})
    );
    assert_eq!(second["canceled"], false);
    // An OAuth account that has never paired (no profile document at all) answers `subscription: null`
    // outright, distinct from a paired account whose profile carries none of the five fields.
    assert_eq!(
        post(
            &parts.app,
            "/admin/accounts",
            r#"{"id":"third","kind":"oauth","label":"Third"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        201
    );
    let third = json(get(&parts.app, "/admin/accounts/third", Some(&cookie)).await).await;
    assert!(third["subscription"].is_null());
    assert!(
        !json(get(&parts.app, "/admin/accounts", Some(&cookie)).await)
            .await
            .to_string()
            .contains("PLACEHOLDER"),
        "no credential in the list"
    );
}

#[tokio::test]
async fn the_account_lifetime_walks_the_older_rows_once_an_hour_and_a_row_landed_between_two_polls_shows(
) {
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let land = |id: &str, (account, kind): (&str, AccountKind), at: i64| {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: at,
                finished_at: Some(at + 100),
                key_id: Some("k".into()),
                pool_id: Some("main".into()),
                model: "claude-sonnet-5".into(),
                canonical_model: "claude-sonnet-5".into(),
                kind: "inference".into(),
                origin: "client".into(),
                status: Some(200),
                outcome: "succeeded".into(),
                attempts: 1,
                ..Default::default()
            },
            attempts: vec![AttemptRecord {
                request_id: id.into(),
                attempt: 1,
                account_id: account.into(),
                account_kind: kind,
                started_at: at,
                outcome: "succeeded".into(),
                input_tokens: Some(10),
                output_tokens: Some(5),
                ..Default::default()
            }],
            bodies: None,
        });
    };
    let (business, direct) = (
        ("business", AccountKind::Oauth),
        ("direct", AccountKind::ApiKey),
    );
    land("old", business, now - 30 * 24 * HOUR);
    land("new", business, now);
    // An account whose every row is older than the week, so its lifetime comes from the older part alone.
    land("direct-old", direct, now - 30 * 24 * HOUR);
    // The first poll caches the older part for the hour, so the rows older than the week have landed before it.
    common::landed(&parts, "old").await;
    common::landed(&parts, "direct-old").await;
    let lifetime = |v: &serde_json::Value, id: &str| {
        let accounts = v["accounts"].as_array().unwrap();
        accounts
            .iter()
            .find(|a| a["id"] == id)
            .map(|a| a["requests"]["lifetime"].as_u64().unwrap())
    };
    let accounts = common::wait_json(&parts.app, "/admin/accounts", &cookie, |v| {
        lifetime(v, "business") == Some(2)
    })
    .await;
    assert_eq!(
        lifetime(&accounts, "direct"),
        Some(1),
        "an account with no row inside the week keeps its older rows in its lifetime"
    );
    let reads = || parts.db.debug_page_reads();
    let app = &parts.app;
    let poll = |cookie: String| async move {
        json(get(app, "/admin/accounts", Some(&cookie)).await).await
    };
    let r = reads();
    poll(cookie.clone()).await;
    let warm = reads() - r;
    common::step(&parts, Duration::from_secs(3_600));
    // The step outlasts the admin session's idle bound.
    let cookie = login(&parts.app, "admin-secret").await;
    let r = reads();
    poll(cookie.clone()).await;
    assert_eq!(
        reads() - r,
        warm + 1,
        "the first poll after the hour moved walks the older rows once more"
    );
    let r = reads();
    poll(cookie.clone()).await;
    assert_eq!(
        reads() - r,
        warm,
        "the second poll of the hour takes the older rows from the cache"
    );
    common::step(&parts, Duration::from_secs(3_600));
    let cookie = login(&parts.app, "admin-secret").await;
    let r = reads();
    tokio::join!(poll(cookie.clone()), poll(cookie.clone()));
    assert_eq!(
        reads() - r,
        2 * warm + 1,
        "two polls at a moved key share one walk"
    );
    // A guard against a cache that holds the week too: a row landed inside the week shows on a poll of the same hour.
    land("newer", business, now + 2 * HOUR);
    common::wait_json(&parts.app, "/admin/accounts", &cookie, |v| {
        lifetime(v, "business") == Some(3)
    })
    .await;
}

#[tokio::test]
async fn a_five_hour_ledger_sample_on_an_account_whose_set_lacks_the_window_draws_no_row() {
    use phoebis_ledger::QuotaSampleRecord;
    use phoebis_routing::{UtilizationSample, WindowReading, WindowSource, SEVEN_DAY};
    use phoebis_store::{AccountState, StateCause};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    parts
        .store
        .set_state("business", AccountState::Ready, StateCause::Paired)
        .unwrap();
    // The router's sample is the poll that carried the week alone, so the account's set is `seven_day`.
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "business".into(),
            sample: UtilizationSample {
                observed_at: now,
                poll: true,
                ..UtilizationSample::default()
            }
            .with(
                SEVEN_DAY,
                WindowReading {
                    utilization: 0.3,
                    reset: Some(now + 3 * 86_400_000),
                    observed_at: now,
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    let bucket = phoebis_ledger::bucket_of(now - 60_000);
    let ledger_sample = |window: &str, utilization: f64| QuotaSampleRecord {
        account_id: "business".into(),
        bucket,
        window: window.into(),
        utilization: Some(utilization),
        reset_at: None,
        source: phoebis_ledger::SampleSource::Poll,
        observed_at: bucket * 1_000,
    };
    parts
        .db
        .insert_samples(
            &[
                ledger_sample("five_hour", 0.62),
                ledger_sample("seven_day_fable", 0.1),
            ],
            None,
        )
        .unwrap();
    fake_upstream::wait_for_async(std::time::Duration::from_secs(2), || {
        let router = parts.router.clone();
        async move {
            router
                .reported_samples()
                .await
                .unwrap()
                .iter()
                .any(|(id, sample)| id == "business" && sample.polled.is_some())
                .then_some(())
        }
    })
    .await;
    let account = json(get(&parts.app, "/admin/accounts/business", Some(&cookie)).await).await;
    let mut ids: Vec<&str> = account["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        ["seven_day", "seven_day_fable"],
        "the ledger's 5-hour row predates the poll that dropped the window: {account}"
    );
}

/// The reset of the five-hour sample the lead cases seed: an hour on, so four of the window's five hours have run.
const FIVE_HOUR_RESET: i64 = common::NOW + 3_600_000;

/// Seeds one five-hour sample of `business` at `utilization`, resetting at `FIVE_HOUR_RESET`, on the account in the
/// state `ready`, since an `unpaired` one answers no window.
fn seed_five_hour(parts: &common::Full, utilization: Option<f64>) {
    use phoebis_store::{AccountState, StateCause};
    parts
        .store
        .set_state("business", AccountState::Ready, StateCause::Paired)
        .unwrap();
    parts
        .db
        .insert_samples(
            &[phoebis_ledger::QuotaSampleRecord {
                account_id: "business".into(),
                bucket: phoebis_ledger::bucket_of(common::NOW - 60_000),
                window: "five_hour".into(),
                utilization,
                reset_at: Some(FIVE_HOUR_RESET),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: phoebis_ledger::bucket_of(common::NOW - 60_000) * 1_000,
            }],
            None,
        )
        .unwrap();
}

/// The `five_hour` window of `business` as its own route answers it.
async fn five_hour_of(parts: &common::Full, cookie: &str) -> serde_json::Value {
    let account = json(get(&parts.app, "/admin/accounts/business", Some(cookie)).await).await;
    account["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == "five_hour")
        .unwrap_or_else(|| panic!("no five_hour window: {account}"))
        .clone()
}

#[tokio::test]
async fn a_window_sampled_without_an_end_leads_by_its_utilization_less_the_share_elapsed_to_its_reset(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    seed_five_hour(&parts, Some(0.62));
    let window = five_hour_of(&parts, &cookie).await;
    let lead = window["lead"].as_f64().expect("a lead to the reset");
    assert!(
        (lead - -0.18).abs() < 1e-9,
        "0.62 used four fifths of the way through the window leads by -0.18: {lead}"
    );
}

#[tokio::test]
async fn a_canceled_end_inside_the_window_answers_a_smaller_lead() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    seed_five_hour(&parts, Some(0.62));
    let to_reset = five_hour_of(&parts, &cookie).await["lead"]
        .as_f64()
        .expect("a lead to the reset");
    let end = common::NOW + 1_800_000;
    assert_eq!(
        patch(
            &parts.app,
            "/admin/accounts/business",
            &format!(r#"{{"canceled":true,"subscription_ends_at":{end}}}"#),
            Some(&cookie),
        )
        .await
        .status(),
        200
    );
    let window = five_hour_of(&parts, &cookie).await;
    let lead = window["lead"].as_f64().expect("a lead to the end");
    // The window started four hours ago and the end is half an hour on, so four of its four and a half hours have
    // run: 0.62 less 8/9 is -0.26888...
    assert!(
        (lead - -0.26888888889).abs() < 1e-9,
        "the paced share runs to the end, half an hour before the reset: {window}"
    );
    assert!(
        lead < to_reset,
        "an end before the reset leaves less time to spend the window in: {lead} against {to_reset}"
    );
}

#[tokio::test]
async fn a_window_sampled_without_a_utilization_answers_a_null_lead() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    seed_five_hour(&parts, None);
    let window = five_hour_of(&parts, &cookie).await;
    assert_eq!(
        window.as_object().unwrap().get("lead"),
        Some(&serde_json::Value::Null),
        "the member is present and null while the utilization is unknown: {window}"
    );
}

#[tokio::test]
async fn a_canceled_account_stores_the_end_it_was_saved_with_and_answers_it_back() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_profile(
            "business",
            r#"{"account":{"uuid":"u","email":"business@example.invalid"},"organization":{}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_max_5x".into()),
                since: Some(1_000_000),
                trial_ends_at: None,
            },
        )
        .unwrap();
    let end = 1_790_000_000_000_i64;
    let canceled = json(
        patch(
            &parts.app,
            "/admin/accounts/business",
            &format!(r#"{{"canceled":true,"subscription_ends_at":{end}}}"#),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            canceled["canceled"].as_bool(),
            canceled["subscription"]["ends_at"].as_i64(),
        ),
        (Some(true), Some(end)),
        "the route answers exactly the end it was saved with"
    );
    // An end alone is accepted on the resulting row: the account is already canceled, so the flag needs no
    // repeating.
    let new_end = end + 1_000;
    let end_only = json(
        patch(
            &parts.app,
            "/admin/accounts/business",
            &format!(r#"{{"subscription_ends_at":{new_end}}}"#),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            end_only["canceled"].as_bool(),
            end_only["subscription"]["ends_at"].as_i64(),
        ),
        (Some(true), Some(new_end)),
        "an end alone is accepted while the resulting row is already canceled"
    );
    // The flag alone, re-affirming a cancellation already on file, falls back to the stored end rather than
    // needing it repeated.
    let flag_only = json(
        patch(
            &parts.app,
            "/admin/accounts/business",
            r#"{"canceled":true}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            flag_only["canceled"].as_bool(),
            flag_only["subscription"]["ends_at"].as_i64(),
        ),
        (Some(true), Some(new_end)),
        "the flag alone keeps the stored end standing"
    );
    // A canceled OAuth account with no profile at all still answers the flag and the stored end: the flag
    // must never read false for lack of a profile.
    assert_eq!(
        post(
            &parts.app,
            "/admin/accounts",
            r#"{"id":"unpaired","kind":"oauth","label":"Unpaired"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let unpaired_canceled = json(
        patch(
            &parts.app,
            "/admin/accounts/unpaired",
            &format!(r#"{{"canceled":true,"subscription_ends_at":{end}}}"#),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            unpaired_canceled["canceled"].as_bool(),
            unpaired_canceled["subscription"]["ends_at"].as_i64(),
        ),
        (Some(true), Some(end)),
        "no profile on file, but the flag and the stored end round-trip regardless"
    );
    // Canceling off drops the stored end, per `Cancellation::from_flag`'s own rule.
    let restored = json(
        patch(
            &parts.app,
            "/admin/accounts/business",
            r#"{"canceled":false}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            restored["canceled"].as_bool(),
            restored["subscription"]["ends_at"].as_i64(),
        ),
        (Some(false), None),
        "the end leaves with the flag"
    );
}

#[tokio::test]
async fn an_end_without_the_flag_a_flag_without_an_end_and_a_flag_on_an_api_key_account_are_refused(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let bare_end = patch(
        &parts.app,
        "/admin/accounts/business",
        r#"{"subscription_ends_at":1790000000000}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(bare_end.status(), 400);
    assert_eq!(
        json(bare_end).await["error"].as_str(),
        Some("subscription_ends_at needs canceled")
    );
    let bare_flag = patch(
        &parts.app,
        "/admin/accounts/business",
        r#"{"canceled":true}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(bare_flag.status(), 400);
    assert_eq!(
        json(bare_flag).await["error"].as_str(),
        Some("canceled needs subscription_ends_at")
    );
    let on_api_key = patch(
        &parts.app,
        "/admin/accounts/direct",
        r#"{"canceled":true,"subscription_ends_at":1790000000000}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(on_api_key.status(), 400);
    assert_eq!(
        json(on_api_key).await["error"].as_str(),
        Some("only an oauth account is canceled")
    );
    let unchanged = json(get(&parts.app, "/admin/accounts/business", Some(&cookie)).await).await;
    assert_eq!(
        unchanged["canceled"], false,
        "every refusal above changed nothing"
    );
}

#[tokio::test]
async fn an_end_edit_logs_its_pairs_under_the_canceled_key() {
    // The mirror reads the change log every `event_poll`, so a short one lands the edit's row inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let end = 1_790_000_000_000_i64;
    let patched = patch(
        &parts.app,
        "/admin/accounts/business",
        &format!(r#"{{"canceled":true,"subscription_ends_at":{end}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(patched.status(), 200);
    let edit = |page: &serde_json::Value| {
        page["rows"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["detail"]["kind"] == "account_updated")
                .cloned()
        })
    };
    let page = common::wait_json(
        &parts.app,
        &format!(
            "/admin/routing-log?kinds=registry_changed&from={}&to={}",
            common::NOW - 60_000,
            common::NOW + 60_000
        ),
        &cookie,
        |page| edit(page).is_some(),
    )
    .await;
    let edit = edit(&page).unwrap();
    assert_eq!(
        (&edit["detail"]["target"], &edit["detail"]["diff"]),
        (
            &serde_json::json!("business"),
            &serde_json::json!({
                "canceled": { "from": false, "to": true },
                "subscription_ends_at": { "from": null, "to": end },
            })
        ),
        "the flag and its end, each with its value before and after"
    );
}

#[tokio::test]
async fn a_backoff_that_opened_no_attempt_shows_up_as_the_credentials_last_error() {
    let (app, up, _store, manager, clock_cell) = backing_off_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let accounts = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    let business = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "business")
        .unwrap();
    assert_eq!(
        business["credential"]["last_error"], "refresh is waiting out a backoff",
        "a failure that opened no attempt still says why the account is unavailable"
    );

    succeed_token_requests(&up);
    // Past the backoff the rejection armed, so this acquire actually reaches the token endpoint again.
    clock_cell.fetch_add(61_000, std::sync::atomic::Ordering::SeqCst);
    assert!(manager.acquire("business").await.is_ok());
    let accounts = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    let business = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "business")
        .unwrap();
    assert_eq!(
        business["credential"]["last_error"],
        serde_json::Value::Null,
        "a successful refresh clears the recorded error"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_combined_account_patch_lands_whole_in_one_revision() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"team","kind":"oauth","label":"Team"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let account = |id: &'static str| {
        let (app, cookie) = (&app, &cookie);
        async move { json(get(app, &format!("/admin/accounts/{id}"), Some(cookie)).await).await }
    };
    let revision = |account: &serde_json::Value| account["revision"].as_u64().unwrap();

    let before = revision(&account("business").await);
    let labelled = patch(
        &app,
        "/admin/accounts/business",
        r#"{"label":"Renamed","enabled":false}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(labelled.status(), 200);
    let row = account("business").await;
    assert_eq!(
        (
            row["label"].as_str(),
            row["enabled"].as_bool(),
            revision(&row)
        ),
        (Some("Renamed"), Some(false), before + 1),
        "a label with enabled"
    );

    let before = revision(&account("direct").await);
    let keyed = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"secret":"sk-ant-api03-REPLACED","enabled":false}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(keyed.status(), 200);
    let row = account("direct").await;
    assert_eq!(
        (
            store
                .api_key_credential("direct")
                .unwrap()
                .unwrap()
                .0
                .expose()
                .to_string(),
            row["enabled"].as_bool(),
            revision(&row)
        ),
        ("sk-ant-api03-REPLACED".to_string(), Some(false), before + 1),
        "a verified secret with enabled"
    );

    let before = revision(&account("team").await);
    let canceled = patch(
        &app,
        "/admin/accounts/team",
        r#"{"enabled":false,"canceled":true,"subscription_ends_at":2000000}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(canceled.status(), 200);
    let row = account("team").await;
    assert_eq!(
        (
            row["enabled"].as_bool(),
            row["canceled"].as_bool(),
            row["subscription"]["ends_at"].as_i64(),
            revision(&row)
        ),
        (Some(false), Some(true), Some(2_000_000), before + 1),
        "enabled with a cancellation and its end"
    );
}

#[tokio::test]
async fn two_account_editors_from_one_read_meet_one_409() {
    let (app, up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-HELD",
        "/v1/models",
        Respond::Gated(Box::new(Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"data":[]}"#.to_vec(),
        })),
    );
    // The first edit reads the row, then waits at discovery while the second reads the same row and lands.
    let first = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/accounts/direct",
                r#"{"label":"First","secret":"sk-ant-api03-HELD"}"#,
                Some(&cookie),
            )
            .await
        }
    });
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !up.requests().iter().any(|r| {
        r.headers
            .iter()
            .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-HELD")
    }) {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the first edit never reached discovery"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let second = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"label":"Second"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status(), 200);
    up.release();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 409);
    assert_eq!(
        first.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        json(first).await["error"],
        "the account changed while it was being edited, so reload and try again"
    );
    assert_eq!(
        (
            store.account("direct").unwrap().unwrap().label,
            store
                .api_key_credential("direct")
                .unwrap()
                .unwrap()
                .0
                .expose()
                .to_string()
        ),
        ("Second".to_string(), common::API_KEY.to_string()),
        "the edit read before the other landed wrote nothing"
    );
}

#[tokio::test]
async fn an_account_edit_naming_the_revision_past_its_read_is_refused_when_the_row_moves_onto_it() {
    let (app, up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-HELD",
        "/v1/models",
        Respond::Gated(Box::new(Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"data":[]}"#.to_vec(),
        })),
    );
    let read = store.account("direct").unwrap().unwrap().edit_token();
    // The first edit names the token the second edit is about to land, then waits at discovery while it does.
    let first = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        let body = fenced(r#""secret":"sk-ant-api03-HELD""#, read + 1);
        async move { patch(&app, "/admin/accounts/direct", &body, Some(&cookie)).await }
    });
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !up.requests().iter().any(|r| {
        r.headers
            .iter()
            .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-HELD")
    }) {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the first edit never reached discovery"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let second = patch(
        &app,
        "/admin/accounts/direct",
        r#"{"label":"Second"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status(), 200);
    up.release();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 409);
    assert_eq!(
        first.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    let row = store.account("direct").unwrap().unwrap();
    assert_eq!(
        (
            row.label.clone(),
            row.edit_token(),
            store
                .api_key_credential("direct")
                .unwrap()
                .unwrap()
                .0
                .expose()
                .to_string()
        ),
        ("Second".to_string(), read + 1, common::API_KEY.to_string()),
        "a revision the route never read lands nothing, whatever the row moves onto"
    );
}

/// The body an account edit sends: its fields, then the revision it read, written into the JSON object.
fn fenced(fields: &str, revision: impl std::fmt::Display) -> String {
    format!(r#"{{{fields},"expected_revision":{revision}}}"#)
}

#[tokio::test]
async fn an_account_edit_with_a_stale_expected_revision_answers_409_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let revision = |id: &str| store.account(id).unwrap().unwrap().edit_token();

    let read = revision("business");
    let other = patch(
        &app,
        "/admin/accounts/business",
        r#"{"label":"Someone else"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(other.status(), 200);
    let stale = patch(
        &app,
        "/admin/accounts/business",
        &fenced(r#""label":"Moved""#, read),
        Some(&cookie),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        json(stale).await["error"],
        "the account changed while it was being edited, so reload and try again"
    );
    let row = store.account("business").unwrap().unwrap();
    assert_eq!(
        (row.label.as_str(), row.edit_token()),
        ("Someone else", read + 1),
        "the edit read before the other landed wrote nothing"
    );
}

#[tokio::test]
async fn an_account_edit_with_the_fresh_revision_lands_and_the_revision_moves() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let revision = |id: &str| store.account(id).unwrap().unwrap().edit_token();

    let detail = json(get(&app, "/admin/accounts/business", Some(&cookie)).await).await;
    let read = detail["revision"]
        .as_u64()
        .expect("the account JSON carries the row's edit token");
    assert_eq!(read, revision("business"));
    let list = json(get(&app, "/admin/accounts", Some(&cookie)).await).await;
    let listed = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "business")
        .unwrap();
    assert_eq!(listed["revision"].as_u64(), Some(read));

    let body = fenced(r#""label":"Moved""#, read);
    let landed = patch(&app, "/admin/accounts/business", &body, Some(&cookie)).await;
    assert_eq!(landed.status(), 200);
    let landed = json(landed).await;
    assert_eq!(
        (landed["label"].as_str(), landed["revision"].as_u64()),
        (Some("Moved"), Some(read + 1))
    );
    let again = patch(&app, "/admin/accounts/business", &body, Some(&cookie)).await;
    assert_eq!(
        again.status(),
        409,
        "the counter moved past the sent revision"
    );
    assert_eq!(
        again.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
}

#[tokio::test]
async fn a_malformed_expected_revision_on_an_account_answers_400_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;

    let before = store.account("business").unwrap().unwrap();
    // A present null is not an absent field, and a string, a fraction and a negative are not a revision.
    for value in ["null", r#""later""#, "1.5", "-1"] {
        let refused = patch(
            &app,
            "/admin/accounts/business",
            &fenced(r#""label":"Moved""#, value),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 400, "{value}");
        assert_eq!(
            json(refused).await["error"],
            "expected_revision is the revision the row was read at",
            "{value}"
        );
        let row = store.account("business").unwrap().unwrap();
        assert_eq!(
            (row.label.as_str(), row.revision),
            (before.label.as_str(), before.revision),
            "{value} wrote nothing"
        );
    }
}

#[tokio::test]
async fn a_body_naming_no_field_writes_nothing_whatever_revision_it_sends() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;

    let before = store.account("business").unwrap().unwrap();
    let empty = patch(
        &app,
        "/admin/accounts/business",
        r#"{"expected_revision":0}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(empty.status(), 200);
    let body = json(empty).await;
    assert_eq!(
        (body["id"].as_str(), body["label"].as_str()),
        (Some("business"), Some(before.label.as_str()))
    );
    let row = store.account("business").unwrap().unwrap();
    assert_eq!(
        (row.label.as_str(), row.revision),
        (before.label.as_str(), before.revision),
        "nothing is written, so nothing is fenced"
    );
}

#[tokio::test]
async fn a_body_naming_no_field_answers_the_account_while_the_registry_fails_to_load() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;

    store.debug_fail_next_load();
    let empty = patch(
        &app,
        "/admin/accounts/business",
        r#"{"expected_revision":0}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(empty.status(), 200);
    assert_eq!(json(empty).await["id"], "business");
}

#[tokio::test]
async fn a_subscription_end_edit_is_fenced_as_a_rename_is() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let revision = |id: &str| store.account(id).unwrap().unwrap().edit_token();
    let end = |revision: u64| {
        fenced(
            r#""canceled":true,"subscription_ends_at":2000000"#,
            revision,
        )
    };

    let read = revision("business");
    let other = patch(
        &app,
        "/admin/accounts/business",
        r#"{"label":"Someone else"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(other.status(), 200);
    let stale = patch(&app, "/admin/accounts/business", &end(read), Some(&cookie)).await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        json(stale).await["error"],
        "the account changed while it was being edited, so reload and try again"
    );
    assert_eq!(
        store
            .subscription_term("business")
            .unwrap()
            .unwrap_or_default()
            .cancellation,
        Cancellation::Off,
        "the end edit read before the rename wrote nothing"
    );

    let fresh = patch(
        &app,
        "/admin/accounts/business",
        &end(read + 1),
        Some(&cookie),
    )
    .await;
    assert_eq!(fresh.status(), 200);
    let term = store.subscription_term("business").unwrap().unwrap();
    assert_eq!(
        (term.cancellation, revision("business")),
        (
            Cancellation::On {
                ends_at: Some(2_000_000)
            },
            read + 2
        )
    );
}

#[tokio::test]
async fn an_editor_opened_before_its_account_was_deleted_and_created_again_is_refused_and_writes_nothing(
) {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let create = r#"{"id":"team","kind":"oauth","label":"Team"}"#;
    let created = post(&app, "/admin/accounts", create, Some(&cookie)).await;
    assert_eq!(created.status(), 201);
    let read = json(created).await["revision"]
        .as_u64()
        .expect("the account JSON carries the token an edit sends back");
    assert_eq!(
        delete(&app, "/admin/accounts/team", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        post(&app, "/admin/accounts", create, Some(&cookie))
            .await
            .status(),
        201
    );
    let replacement = store.account("team").unwrap().unwrap();

    let stale = patch(
        &app,
        "/admin/accounts/team",
        &fenced(r#""label":"Stale","enabled":false"#, read),
        Some(&cookie),
    )
    .await;
    assert_eq!(stale.status(), 409);
    assert_eq!(
        stale.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        store.account("team").unwrap().unwrap(),
        replacement,
        "the edit read from the deleted account wrote nothing on its replacement"
    );
}

#[tokio::test]
async fn an_edit_whose_account_is_replaced_while_its_key_is_verified_is_refused_and_writes_nothing()
{
    let (app, up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    up.add_credential_rule(
        "sk-ant-api03-HELD",
        "/v1/models",
        Respond::Gated(Box::new(Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"data":[]}"#.to_vec(),
        })),
    );
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"spare","kind":"api_key","label":"Spare","secret":"sk-ant-api03-FIRST"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    // The edit reads the row, then waits at discovery while the account is deleted and created again under its id,
    // which restarts the revision and the lifecycle generation the edit read.
    let first = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/accounts/spare",
                r#"{"label":"First","secret":"sk-ant-api03-HELD"}"#,
                Some(&cookie),
            )
            .await
        }
    });
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !up.requests().iter().any(|r| {
        r.headers
            .iter()
            .any(|(n, v)| n == "x-api-key" && v == "sk-ant-api03-HELD")
    }) {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the edit never reached discovery"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        delete(&app, "/admin/accounts/spare", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"spare","kind":"api_key","label":"Replacement","secret":"sk-ant-api03-NEXT"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let replacement = store.account("spare").unwrap().unwrap();
    up.release();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 409);
    assert_eq!(
        first.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        (
            store.account("spare").unwrap().unwrap(),
            store
                .api_key_credential("spare")
                .unwrap()
                .unwrap()
                .0
                .expose()
                .to_string()
        ),
        (replacement, "sk-ant-api03-NEXT".to_string()),
        "the edit read from the deleted account wrote nothing on its replacement"
    );
}

/// A tier column the store cannot read fails the account's one extras read whole, so the account view answers as for an
/// account with no profile and no subscription stored.
#[tokio::test]
async fn the_account_view_answers_a_tier_it_cannot_read_as_if_no_subscription_were_stored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let clock_cell = Arc::new(std::sync::atomic::AtomicI64::new(common::NOW));
    let store = Arc::new(
        phoebis_store::Store::open(
            &path,
            &phoebis_store::StorageKey::generate(),
            common::clock_of(&clock_cell),
        )
        .unwrap(),
    );
    let parts = common::admin_parts_full_on(store, clock_cell).await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_profile(
            "business",
            r#"{"account":{"uuid":"u","email":"business@example.invalid","display_name":"Biz"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_max_5x".into()),
                since: None,
                trial_ends_at: None,
            },
        )
        .unwrap();
    // The account's extras read names the column, so the rename fails it.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE accounts RENAME COLUMN subscription_tier TO subscription_tier_held;",
    )
    .unwrap();
    drop(conn);
    let viewed = get(&parts.app, "/admin/accounts/business", Some(&cookie)).await;
    assert_eq!(viewed.status(), 200);
    let viewed = json(viewed).await;
    assert_eq!(
        viewed["subscription"],
        serde_json::Value::Null,
        "the one extras read fails whole on the column, so the view answers as for an account with no subscription \
         stored"
    );
    assert_eq!(
        viewed["profile"],
        serde_json::Value::Null,
        "the one extras read fails whole on the column, so the view answers as for an account with no profile stored"
    );
}

/// A tier column the store cannot read fails the list's one extras read whole, so the list still answers every account,
/// the one with a stored profile and tier as for an account with neither stored.
#[tokio::test]
async fn the_accounts_list_answers_each_account_with_no_profile_and_no_subscription_when_the_extras_read_fails(
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let clock_cell = Arc::new(std::sync::atomic::AtomicI64::new(common::NOW));
    let store = Arc::new(
        phoebis_store::Store::open(
            &path,
            &phoebis_store::StorageKey::generate(),
            common::clock_of(&clock_cell),
        )
        .unwrap(),
    );
    let parts = common::admin_parts_full_on(store, clock_cell).await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_profile(
            "business",
            r#"{"account":{"uuid":"u","email":"business@example.invalid","display_name":"Biz"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_max_5x".into()),
                since: None,
                trial_ends_at: None,
            },
        )
        .unwrap();
    // The list's extras read names the column, so the rename fails it.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE accounts RENAME COLUMN subscription_tier TO subscription_tier_held;",
    )
    .unwrap();
    drop(conn);
    let listed = get(&parts.app, "/admin/accounts", Some(&cookie)).await;
    assert_eq!(listed.status(), 200);
    let listed = json(listed).await;
    let accounts = listed["accounts"].as_array().unwrap();
    let ids: Vec<&str> = accounts
        .iter()
        .map(|account| account["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["business", "direct"]);
    assert_eq!(
        (&accounts[0]["profile"], &accounts[0]["subscription"]),
        (&serde_json::Value::Null, &serde_json::Value::Null),
        "the extras read fails whole on the column, so the list answers business as for an account with no profile \
         and no subscription stored"
    );
}

/// A state word the build does not spell fails the decode of its row, in the joined read and in the plain read of the
/// rows alike, so the list has no row to answer and answers the storage failure.
#[tokio::test]
async fn an_account_row_that_both_reads_refuse_answers_the_storage_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let clock_cell = Arc::new(std::sync::atomic::AtomicI64::new(common::NOW));
    let store = Arc::new(
        phoebis_store::Store::open(
            &path,
            &phoebis_store::StorageKey::generate(),
            common::clock_of(&clock_cell),
        )
        .unwrap(),
    );
    let parts = common::admin_parts_full_on(store, clock_cell).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("UPDATE accounts SET state = 'archived' WHERE id = 'direct';")
        .unwrap();
    drop(conn);
    let listed = get(&parts.app, "/admin/accounts", Some(&cookie)).await;
    assert_eq!(listed.status(), 500);
}

/// An extras column that does not decode fails the joined read on its row, so the list reads each row's own extras:
/// the account whose own read passes answers its stored profile and tier, and the other answers neither.
#[tokio::test]
async fn a_row_whose_own_read_passes_answers_its_stored_profile_behind_a_failed_joined_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let clock_cell = Arc::new(std::sync::atomic::AtomicI64::new(common::NOW));
    let store = Arc::new(
        phoebis_store::Store::open(
            &path,
            &phoebis_store::StorageKey::generate(),
            common::clock_of(&clock_cell),
        )
        .unwrap(),
    );
    let parts = common::admin_parts_full_on(store, clock_cell).await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_profile(
            "business",
            r#"{"account":{"uuid":"u","email":"business@example.invalid","display_name":"Biz"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_max_5x".into()),
                since: None,
                trial_ends_at: None,
            },
        )
        .unwrap();
    // The column's integer affinity keeps a text that reads as no number, and the extras decode refuses a text there.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("UPDATE accounts SET limit_resets_read_at = 'unread' WHERE id = 'direct';")
        .unwrap();
    drop(conn);
    assert!(
        parts.store.accounts_with_extras().is_err(),
        "the joined read fails on direct's row"
    );
    assert!(
        parts.store.account_extras_of("business").unwrap().is_some(),
        "business's own read passes"
    );
    let listed = get(&parts.app, "/admin/accounts", Some(&cookie)).await;
    assert_eq!(listed.status(), 200);
    let listed = json(listed).await;
    let accounts = listed["accounts"].as_array().unwrap();
    let ids: Vec<&str> = accounts
        .iter()
        .map(|account| account["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["business", "direct"]);
    assert_eq!(
        (
            accounts[0]["profile"]["display_name"].as_str(),
            accounts[0]["subscription"]["tier"].as_str()
        ),
        (Some("Biz"), Some("default_claude_max_5x")),
        "business's own read passes, so it answers the profile and the tier it stored"
    );
    assert_eq!(
        (&accounts[1]["profile"], &accounts[1]["subscription"]),
        (&serde_json::Value::Null, &serde_json::Value::Null),
        "direct, an API-key account with no stored profile, answers no profile and no subscription"
    );
}

#[tokio::test]
async fn listing_one_more_account_takes_the_store_no_more_often() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    // The fewest takes over three lists, so a background task that takes the store during one of them cannot
    // pass for a read the list made.
    let takes_per_list = || {
        let (app, cookie, store) = (app.clone(), cookie.clone(), store.clone());
        async move {
            let mut fewest = u64::MAX;
            for _ in 0..3 {
                let before = store.debug_lock_count();
                let listed = get(&app, "/admin/accounts", Some(&cookie)).await;
                assert_eq!(listed.status(), 200);
                fewest = fewest.min(store.debug_lock_count() - before);
            }
            fewest
        }
    };
    let two = takes_per_list().await;
    assert_eq!(
        post(
            &app,
            "/admin/accounts",
            r#"{"id":"third","kind":"oauth","label":"Third"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        201
    );
    let three = takes_per_list().await;
    assert_eq!(
        three, two,
        "the list takes the store the same number of times for three accounts as for two"
    );
}

#[tokio::test]
async fn the_removal_of_an_account_closes_the_accounts_idle_connection() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#, Some(&cookie)).await;
    parts.router.reload().await.unwrap();
    let secret = common::created_key_secret(
        &parts.app,
        &cookie,
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
    )
    .await;
    parts.up.add_credential_rule(
        common::API_KEY,
        "/v1/messages",
        Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"id":"m","type":"message","content":[],"usage":{"input_tokens":10,"output_tokens":10}}"#.to_vec(),
        },
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", &secret)
        .header("content-type", "application/json")
        .header("user-agent", "claude-cli/2.1.269 (external, sdk-cli)")
        .header("x-claude-code-session-id", "s1")
        .header("x-claude-code-agent-id", "main")
        .header("x-claude-code-request-class", "main")
        .body(axum::body::Body::from(
            r#"{"model":"claude-sonnet-4-5","max_tokens":1,"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#,
        ))
        .unwrap();
    let answer = phoebis_relay::router(parts.relay.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let _ = answer.into_body().collect().await.unwrap();
    let connection = parts
        .up
        .requests()
        .into_iter()
        .find(|request| request.line.starts_with("POST /v1/messages"))
        .expect("the request reached the upstream")
        .connection;

    assert_eq!(
        delete(&parts.app, "/admin/accounts/direct", Some(&cookie))
            .await
            .status(),
        204
    );
    fake_upstream::wait_for(Duration::from_secs(5), || {
        (!parts.up.is_open(connection)).then_some(())
    })
    .await;
}
