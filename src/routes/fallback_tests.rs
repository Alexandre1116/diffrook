//! End-to-end runs through the queue against a mock code host and mock models.
use super::*;
use axum::{
    http::{StatusCode, Uri},
    Router,
};
use std::sync::{Arc, Mutex};

pub(super) const GOOD: &str = r#"{"summary":"Looks fine.","findings":[],"changes":[]}"#;

/// What the mock provider does for one model name.
#[derive(Clone, Copy)]
pub(super) enum Mode {
    Good,
    /// HTTP 429 with a `Retry-After` of this many seconds.
    RetryAfter(u64),
    /// Not JSON, and quoting things that must not be stored.
    Leaky,
    Status(u16),
    Prose,
    Hang,
}

#[derive(Clone, Default)]
pub(super) struct Seen(
    Arc<Mutex<Vec<(String, String)>>>,
    pub(super) Arc<Mutex<Vec<std::time::Instant>>>,
);
impl Seen {
    pub(super) fn models(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().map(|c| c.0.clone()).collect()
    }
}

pub(super) async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

async fn code_host(files: usize) -> String {
    listen(Router::new().fallback(move |uri: Uri| async move {
        let sha = "a".repeat(40);
        let path = uri.path();
        Json(if path.contains("/branches/") {
            json!({"commit":{"sha":sha}})
        } else if path.contains("/git/trees/") {
            let tree: Vec<_> = (0..files)
                .map(|i| json!({"path":format!("f{i}.rs"),"type":"blob","sha":sha,"size":900}))
                .collect();
            json!({"tree":tree,"truncated":false})
        } else if path.contains("/contents/") {
            use base64::Engine;
            let content = base64::engine::general_purpose::STANDARD.encode("x".repeat(900));
            json!({"content":content})
        } else {
            json!({"default_branch":"main","owner":{"type":"User"}})
        })
    }))
    .await
}

/// An OpenAI-compatible endpoint that behaves according to the requested model
/// and bills 10 input and 5 output tokens for every answer, failed or not.
pub(super) async fn provider(modes: Vec<(&'static str, Mode)>) -> (String, Seen) {
    let seen = Seen::default();
    let log = seen.clone();
    let app = Router::new().fallback(move |headers: HeaderMap, Json(body): Json<Value>| {
        let (log, modes) = (log.clone(), modes.clone());
        async move {
            let model = body["model"].as_str().unwrap().to_owned();
            let auth = headers["authorization"].to_str().unwrap().to_owned();
            log.1.lock().unwrap().push(std::time::Instant::now());
            let earlier = {
                let mut calls = log.0.lock().unwrap();
                calls.push((model.clone(), auth.clone()));
                calls.iter().filter(|c| c.0 == model).count() - 1
            };
            // The n-th call to a model takes its n-th mode; the last repeats.
            let mode = modes.iter().filter(|m| m.0 == model).nth(earlier);
            let mode = mode
                .or_else(|| modes.iter().rev().find(|m| m.0 == model))
                .map_or(Mode::Status(404), |m| m.1);
            let usage = json!({"prompt_tokens":10,"completion_tokens":5});
            let answer = |text: &str| {
                json!({"choices":[{"message":{"content":text}}],"usage":usage}).to_string()
            };
            let mut reply = HeaderMap::new();
            if let Mode::RetryAfter(seconds) = mode {
                reply.insert("retry-after", seconds.into());
            }
            let (status, text) = match mode {
                Mode::Good => (StatusCode::OK, answer(GOOD)),
                Mode::RetryAfter(_) => (StatusCode::TOO_MANY_REQUESTS, "slow down".into()),
                Mode::Leaky => (
                    StatusCode::OK,
                    answer(&format!("Sorry: password=hunter2, you sent {auth}")),
                ),
                Mode::Prose => (StatusCode::OK, answer("Sure! Here is my review.")),
                // Echo the key, as some gateways do in their error text.
                Mode::Status(code) => (
                    StatusCode::from_u16(code).unwrap(),
                    json!({"error":format!("rejected {auth}"),"usage":usage}).to_string(),
                ),
                Mode::Hang => std::future::pending().await,
            };
            (status, reply, text)
        }
    });
    (listen(app).await, seen)
}

pub(super) struct Setup {
    _dir: tempfile::TempDir,
    pub(super) state: AppState,
}

impl Setup {
    /// `providers` are (base_url, api_key); the first is the primary. Model
    /// names are `m0`, `m1`, ... in the same order.
    pub(super) async fn new(providers: &[(&str, &str)], timeout: u64, files: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::with_security(dir.path(), Default::default())
            .await
            .unwrap();
        let save = |kind: &'static str, mut object: Value| {
            let state = state.clone();
            async move {
                object["created_at"] = json!("now");
                object["updated_at"] = json!("now");
                state.protect(kind, &mut object).unwrap();
                db::save_object(&state.db, kind, &object).await.unwrap();
            }
        };
        let host = code_host(files).await;
        save(
            "connections",
            json!({"id":"c","kind":"github","base_url":host,"token":"t0ken"}),
        )
        .await;
        for (i, (base, key)) in providers.iter().enumerate() {
            save(
                "providers",
                json!({"id":format!("p{i}"),"name":format!("Provider {i}"),"kind":"openai",
                    "base_url":base,"api_key":key,"default_model":format!("m{i}")}),
            )
            .await;
        }
        let fallbacks: Vec<_> = (1..providers.len())
            .map(|i| json!({"provider_id":format!("p{i}"),"model":""}))
            .collect();
        let mut automation = json!({"id":"a","name":"A","enabled":true,"connection_id":"c",
            "provider_id":"p0","repositories":["o/r"],"action":"audit","notifications":[],
            "limits":{"timeout_seconds":timeout,"max_context_chars":1500}});
        if !fallbacks.is_empty() {
            automation["fallbacks"] = json!(fallbacks);
        }
        save("automations", automation).await;
        run_queue(
            state.clone(),
            "a".into(),
            json!({"kind":"repository","repository":"o/r"}),
        )
        .await
        .unwrap();
        Self { _dir: dir, state }
    }

    pub(super) async fn run(&self) -> Value {
        let processed = tokio::time::timeout(Duration::from_secs(20), process_queued(&self.state));
        assert!(processed.await.expect("run did not finish").unwrap());
        let body: String = sqlx::query_scalar("SELECT body FROM runs")
            .fetch_one(&self.state.db)
            .await
            .unwrap();
        serde_json::from_str(&body).unwrap()
    }
}

pub(super) fn mocked<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
    crate::network::with_private_mock(f)
}

fn attempts(run: &Value) -> String {
    run["model_attempts"].to_string()
}

#[tokio::test]
async fn rate_limit_and_bad_json_fall_back_in_order_and_all_spend_counts() {
    mocked(async {
        let (url, seen) = provider(vec![
            ("m0", Mode::Status(429)),
            ("m1", Mode::Prose),
            ("m2", Mode::Good),
        ])
        .await;
        let setup = Setup::new(
            &[(&url, "key-zero"), (&url, "key-one"), (&url, "key-two")],
            30,
            0,
        )
        .await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(seen.models(), ["m0", "m1", "m2"]);
        let keys: Vec<_> = seen.0.lock().unwrap().iter().map(|c| c.1.clone()).collect();
        assert_eq!(
            keys,
            ["Bearer key-zero", "Bearer key-one", "Bearer key-two"]
        );
        assert_eq!(run["output"]["usage"]["model"], "m2");
        assert_eq!(run["output"]["usage"]["total_tokens"], 45);
        let log = attempts(&run);
        assert!(log.contains("m0 (Provider 0) failed: provider returned HTTP 429"));
        assert!(log.contains("m1 (Provider 1) failed: model returned invalid JSON"));
        assert!(log.contains("answered by model m2 (Provider 2)"));
        assert!(run["output"]["logs"].to_string().contains("answered by"));
        assert!(!run.to_string().contains("key-"), "{run}");
    })
    .await;
}

#[tokio::test]
async fn connection_errors_blocked_hosts_and_unknown_models_fall_back() {
    mocked(async {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        // m2 is unknown to the mock, which answers 404.
        let (url, seen) = provider(vec![("m3", Mode::Good)]).await;
        let setup = Setup::new(
            &[
                (&closed, "k0"),
                ("http://10.0.0.1:9", "k1"),
                (&url, "k2"),
                (&url, "k3"),
            ],
            30,
            0,
        )
        .await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(seen.models(), ["m2", "m3"]);
        let log = attempts(&run);
        assert!(log.contains("Outbound request failed"), "{log}");
        assert!(log.contains("Outbound destination is not public"), "{log}");
        assert!(log.contains("HTTP 404"), "{log}");
        assert!(!log.contains(&closed) && !log.contains("10.0.0.1"), "{log}");
    })
    .await;
}

#[tokio::test]
async fn a_hanging_primary_leaves_time_for_the_fallback() {
    mocked(async {
        let (url, _) = provider(vec![("m0", Mode::Hang), ("m1", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0"), (&url, "k1")], 6, 0).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(run["output"]["usage"]["model"], "m1");
        assert!(attempts(&run).contains("m0 (Provider 0) failed"), "{run}");
    })
    .await;
}

#[tokio::test]
async fn later_passes_stay_on_the_fallback() {
    mocked(async {
        let (url, seen) = provider(vec![
            ("m0", Mode::Good),
            ("m0", Mode::Status(503)),
            ("m1", Mode::Good),
        ])
        .await;
        let setup = Setup::new(&[(&url, "k0"), (&url, "k1")], 30, 6).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        let models = seen.models();
        assert!(models.len() >= 4, "{models:?}");
        assert_eq!(models[..3], ["m0", "m0", "m1"]);
        assert!(models[3..].iter().all(|m| m == "m1"), "{models:?}");
        assert_eq!(run["output"]["usage"]["model"], "m0, m1");
    })
    .await;
}

#[tokio::test]
async fn when_every_model_fails_the_run_keeps_reasons_and_spend() {
    mocked(async {
        let (url, _) = provider(vec![("m0", Mode::Status(500)), ("m1", Mode::Prose)]).await;
        let setup = Setup::new(&[(&url, "key-zero"), (&url, "key-one")], 30, 0).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "failed");
        let error = run["error"].as_str().unwrap();
        assert!(
            error.starts_with("all 2 configured models failed"),
            "{error}"
        );
        assert!(attempts(&run).contains("HTTP 500"));
        assert_eq!(run["usage"]["input_tokens"], 20);
        assert!(!run.to_string().contains("key-"), "{run}");
    })
    .await;
}

#[tokio::test]
async fn without_fallbacks_the_failure_reads_as_before() {
    mocked(async {
        let (url, seen) = provider(vec![("m0", Mode::Status(429))]).await;
        let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "failed");
        assert!(run["error"]
            .as_str()
            .unwrap()
            .starts_with("provider returned HTTP 429"));
        assert!(run.get("model_attempts").is_none());
        assert_eq!(seen.models(), ["m0"]);
    })
    .await;
}

#[tokio::test]
async fn cancellation_does_not_start_a_fallback() {
    mocked(async {
        let (url, seen) = provider(vec![("m0", Mode::Hang), ("m1", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0"), (&url, "k1")], 30, 0).await;
        let cancel = async {
            for _ in 0..1000 {
                if !seen.models().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            for sender in setup.state.cancellations.lock().await.values() {
                sender.send(true).unwrap();
            }
        };
        let (run, ()) = tokio::join!(setup.run(), cancel);
        assert_eq!(run["status"], "cancelled", "{run}");
        assert_eq!(seen.models(), ["m0"]);
    })
    .await;
}
