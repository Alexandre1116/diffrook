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
async fn rate_limits_default_to_no_change_and_are_validated_and_stored() {
    let dir = tempfile::tempdir().unwrap();
    let state = diffrook::core::AppState::with_security(dir.path(), Default::default())
        .await
        .unwrap();
    let app = diffrook::routes::router(state.clone());
    let path = "/api/rate-limits";
    let (status, _) = call(&app, "", "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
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
    let (_, initial) = call(&app, &cookie, "GET", path, Value::Null).await;
    assert_eq!(
        initial,
        json!({"delayed_requests":0,"limits":{"max_concurrent_runs":1,"max_retries":0,
            "keep_invalid_responses":false,"providers":{},"notification_providers":{}}})
    );
    for bad in [
        json!({"max_concurrent_runs":0}),
        json!({"max_concurrent_runs":11}),
        json!({"max_retries":11}),
        json!({"max_retries":-1}),
        json!({"providers":{"p":{"requests_per_minute":10001}}}),
        json!({"providers":{"p":{"max_concurrent_runs":11}}}),
        json!({"unknown":1}),
    ] {
        let (status, _) = call(&app, &cookie, "PUT", path, bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let provider =
        json!({"id":"p","name":"p","kind":"openai","created_at":"now","updated_at":"now"});
    diffrook::db::save_object(&state.db, "providers", &provider)
        .await
        .unwrap();
    let wanted = json!({"max_concurrent_runs":3,"max_retries":4,"keep_invalid_responses":true,
        "providers":{"p":{"requests_per_minute":20,"max_concurrent_runs":2},
            "deleted":{"requests_per_minute":1}}});
    let (status, _) = call(&app, &cookie, "PUT", path, wanted).await;
    assert_eq!(status, StatusCode::OK);
    let reloaded = diffrook::core::AppState::with_security(dir.path(), Default::default())
        .await
        .unwrap();
    let app = diffrook::routes::router(reloaded);
    let (_, saved) = call(&app, &cookie, "GET", path, Value::Null).await;
    assert_eq!(saved["limits"]["max_concurrent_runs"], 3);
    assert_eq!(saved["limits"]["max_retries"], 4);
    assert_eq!(
        saved["limits"]["providers"],
        json!({"p":{"requests_per_minute":20,"max_concurrent_runs":2}})
    );
}
