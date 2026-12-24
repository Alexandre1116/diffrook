use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(
    app: &axum::Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header("x-diffrook-request", "1")
                .header("cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn fallbacks_are_validated_saved_and_protect_their_provider() {
    let dir = tempfile::tempdir().unwrap();
    let state = diffrook::core::AppState::with_security(dir.path(), Default::default())
        .await
        .unwrap();
    let app = diffrook::routes::router(state.clone());
    let setup = app.clone().oneshot(Request::builder().method("POST").uri("/api/setup")
        .header("content-type","application/json").header("x-diffrook-request","1")
        .body(Body::from(json!({"username":"personal","password":"test-personal-password","setup_token":state.setup_token.as_ref()}).to_string())).unwrap()).await.unwrap();
    let cookie = setup.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    for (kind, id) in [
        ("connections", "c"),
        ("providers", "p"),
        ("providers", "spare"),
    ] {
        let object =
            json!({"id":id,"name":id,"kind":"openai","created_at":"now","updated_at":"now"});
        diffrook::db::save_object(&state.db, kind, &object)
            .await
            .unwrap();
    }
    // No `fallbacks` key, as automations saved before the feature.
    let plain = json!({"name":"A","enabled":false,"connection_id":"c","provider_id":"p","repositories":["acme/demo"],"action":"review","trigger":{},"filters":{},"limits":{"max_files":200,"max_file_bytes":64000,"max_context_chars":180000,"max_output_tokens":6000,"timeout_seconds":60,"max_fix_files":10},"fix":{"mode":"new_branch"},"notifications":[]});
    let (status, saved) = call(&app, &cookie, "POST", "/api/automations", plain.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(saved.get("fallbacks").is_none());
    let path = format!("/api/automations/{}", saved["id"].as_str().unwrap());

    let entry = json!({"provider_id":"spare","model":"small"});
    for bad in [
        json!([{"provider_id":"missing","model":""}]),
        json!([{"model":"small"}]),
        json!([entry, entry, entry, entry]),
        json!([{"provider_id":"spare","api_key":"x"}]),
        json!(["spare"]),
        json!("spare"),
    ] {
        let mut body = plain.clone();
        body["fallbacks"] = bad.clone();
        let (status, _) = call(&app, &cookie, "PUT", &path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let mut body = plain.clone();
    body["fallbacks"] = json!([entry, {"provider_id":"p","model":""}]);
    let (status, updated) = call(&app, &cookie, "PUT", &path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["fallbacks"], body["fallbacks"]);

    let delete = "/api/providers/spare";
    let (status, _) = call(&app, &cookie, "DELETE", delete, Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT);
    call(&app, &cookie, "PUT", &path, plain).await;
    let (status, _) = call(&app, &cookie, "DELETE", delete, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}
