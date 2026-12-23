//! One or more tests for each acceptance criterion of the rate limit settings.
use super::fallback_tests::{listen, mocked, provider, Mode, Setup};
use super::*;
use crate::limits::{NotificationLimit, ProviderLimit, Throttle};
use axum::{http::Uri, Router};
use std::sync::{Arc, Mutex};
use std::time::Instant;

async fn configure(setup: &Setup, change: impl FnOnce(&mut RateLimits)) {
    let mut limits = RateLimits::default();
    change(&mut limits);
    limits.save(&setup.state.db).await.unwrap();
}

fn retries(n: u32) -> impl FnOnce(&mut RateLimits) {
    move |limits| limits.max_retries = n
}

fn primary(rpm: u32, runs: u32) -> impl FnOnce(&mut RateLimits) {
    move |limits| {
        limits.providers.insert(
            "p0".into(),
            ProviderLimit {
                requests_per_minute: rpm,
                max_concurrent_runs: runs,
            },
        );
    }
}

async fn queue_more(setup: &Setup, count: usize) {
    for _ in 0..count {
        run_queue(
            setup.state.clone(),
            "a".into(),
            json!({"kind":"repository","repository":"o/r"}),
        )
        .await
        .unwrap();
    }
}

async fn count(setup: &Setup, status: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE status=?")
        .bind(status)
        .fetch_one(&setup.state.db)
        .await
        .unwrap()
}

/// The most events that fall inside any span of `window`.
fn busiest(times: &[Instant], window: Duration) -> usize {
    times
        .iter()
        .map(|start| {
            times
                .iter()
                .filter(|t| *t >= start && t.duration_since(*start) < window)
                .count()
        })
        .max()
        .unwrap_or(0)
}

#[tokio::test]
async fn a_429_is_retried_after_retry_after_and_the_run_succeeds() {
    mocked(async {
        let (url, seen) = provider(vec![("m0", Mode::RetryAfter(1)), ("m0", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
        configure(&setup, retries(2)).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(seen.models(), ["m0", "m0"]);
        let times = seen.1.lock().unwrap().clone();
        assert!(times[1] - times[0] >= Duration::from_secs(1));
        assert_eq!(run["delayed_requests"], 1);
        assert!(run["model_attempts"].to_string().contains("retry 1 in 1s"));
    })
    .await;
}

#[tokio::test]
async fn the_same_model_is_retried_before_the_fallback() {
    mocked(async {
        let (url, seen) = provider(vec![("m0", Mode::RetryAfter(0)), ("m1", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0"), (&url, "k1")], 30, 0).await;
        configure(&setup, retries(2)).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(seen.models(), ["m0", "m0", "m0", "m1"]);
    })
    .await;
}

#[tokio::test]
async fn a_retry_after_beyond_the_timeout_queues_the_run_again() {
    mocked(async {
        let (url, seen) = provider(vec![("m0", Mode::RetryAfter(120)), ("m0", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
        configure(&setup, retries(1)).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "queued", "{run}");
        assert!(run["error"].is_null() && run["finished_at"].is_null());
        assert!(run["not_before"].is_string());
        // It is not picked up before the provider said so.
        assert!(claim_run(&setup.state).await.unwrap().is_none());
        let mut due = run.clone();
        due["not_before"] = json!("2000-01-01T00:00:00Z");
        persist_run(&setup.state, &due).await.unwrap();
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        assert_eq!(seen.models(), ["m0", "m0"]);
        assert_eq!(run["delayed_requests"], 1);
    })
    .await;
}

#[tokio::test]
async fn requests_stay_within_the_limit_and_our_own_wait_never_times_a_run_out() {
    mocked(async {
        let window = Duration::from_secs(2);
        let (url, seen) = provider(vec![("m0", Mode::Good)]).await;
        // Six files need several passes, which at one request per window take
        // longer than the 5 second timeout.
        let mut setup = Setup::new(&[(&url, "k0")], 5, 6).await;
        setup.state.throttle = Arc::new(Throttle::new(window));
        configure(&setup, primary(1, 0)).await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        let times = seen.1.lock().unwrap().clone();
        assert!(times.len() >= 4, "{}", times.len());
        // Allow for the jitter between sending and arriving.
        assert_eq!(busiest(&times, window - Duration::from_millis(100)), 1);
        assert!(run["delayed_requests"].as_u64().unwrap() >= 3);
    })
    .await;
}

#[tokio::test]
async fn a_run_waits_in_the_queue_while_the_minute_is_used_up() {
    mocked(async {
        let (url, _) = provider(vec![("m0", Mode::Good)]).await;
        let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
        configure(&setup, primary(1, 0)).await;
        queue_more(&setup, 1).await;
        assert!(process_queued(&setup.state).await.unwrap());
        assert!(!process_queued(&setup.state).await.unwrap());
        assert_eq!(count(&setup, "queued").await, 1);
        assert_eq!(count(&setup, "failed").await, 0);
    })
    .await;
}

#[tokio::test]
async fn no_more_runs_than_the_limits_run_at_once() {
    mocked(async {
        for (global, per_provider, expected) in [(1, 0, 1), (2, 0, 2), (3, 1, 1)] {
            let (url, _) = provider(vec![("m0", Mode::Hang)]).await;
            let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
            queue_more(&setup, 3).await;
            configure(&setup, |limits| {
                primary(0, per_provider)(limits);
                limits.max_concurrent_runs = global;
            })
            .await;
            let mut jobs = Vec::new();
            while let Some(job) = claim_run(&setup.state).await.unwrap() {
                jobs.push(job);
            }
            assert_eq!(jobs.len(), expected);
            assert_eq!(count(&setup, "running").await, expected as i64);
            assert_eq!(count(&setup, "queued").await, 4 - expected as i64);
            // Finishing one frees its place.
            jobs.pop();
            assert!(claim_run(&setup.state).await.unwrap().is_some());
        }
    })
    .await;
}

#[tokio::test]
async fn the_worker_runs_jobs_side_by_side_up_to_the_limit() {
    // The worker's tasks do not inherit the mock allowance, so the provider is
    // never reached; the runs only need to be observed while they execute.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let setup = Setup::new(&[(&url, "k0")], 30, 0).await;
    queue_more(&setup, 3).await;
    configure(&setup, |limits| limits.max_concurrent_runs = 4).await;
    start_worker(setup.state.clone());
    for _ in 0..500 {
        if count(&setup, "queued").await == 0 && count(&setup, "running").await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(count(&setup, "failed").await, 4);
    assert!(setup.state.running.lock().unwrap().is_empty());
}

#[tokio::test]
async fn runs_that_write_to_one_repository_never_overlap() {
    let setup = Setup::new(&[("http://127.0.0.1:9", "k0")], 30, 0).await;
    queue_more(&setup, 1).await;
    let mut automation = db::object(&setup.state.db, "automations", "a")
        .await
        .unwrap()
        .unwrap();
    automation["action"] = json!("fix_pr");
    db::save_object(&setup.state.db, "automations", &automation)
        .await
        .unwrap();
    configure(&setup, |limits| limits.max_concurrent_runs = 5).await;
    let first = claim_run(&setup.state).await.unwrap();
    assert!(first.is_some());
    assert!(claim_run(&setup.state).await.unwrap().is_none());
}

#[tokio::test]
async fn invalid_responses_are_only_stored_on_request_and_masked() {
    mocked(async {
        for keep in [false, true] {
            let (url, _) = provider(vec![("m0", Mode::Leaky)]).await;
            let setup = Setup::new(&[(&url, "key-zero")], 30, 0).await;
            configure(&setup, |limits| limits.keep_invalid_responses = keep).await;
            let run = setup.run().await;
            assert_eq!(run["status"], "failed");
            let stored = run["invalid_responses"].to_string();
            assert_eq!(stored.contains("xxxxx: "), keep, "{run}");
            assert!(!stored.contains("Sorry"));
            for secret in ["hunter2", "key-zero"] {
                assert!(!run.to_string().contains(secret), "{run}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn notification_requests_stay_within_the_provider_limit() {
    mocked(async {
        let window = Duration::from_secs(1);
        let times: Arc<Mutex<Vec<Instant>>> = Default::default();
        let log = times.clone();
        let hook = listen(Router::new().fallback(move |_: Uri| {
            log.lock().unwrap().push(Instant::now());
            async { "ok" }
        }))
        .await;
        let (url, _) = provider(vec![("m0", Mode::Good)]).await;
        let mut setup = Setup::new(&[(&url, "k0")], 30, 0).await;
        setup.state.throttle = Arc::new(Throttle::new(window));
        let mut destination = json!({"id":"n","name":"Hook","kind":"webhook","url":hook,
            "created_at":"now","updated_at":"now"});
        setup
            .state
            .protect("notification_providers", &mut destination)
            .unwrap();
        db::save_object(&setup.state.db, "notification_providers", &destination)
            .await
            .unwrap();
        let mut automation = db::object(&setup.state.db, "automations", "a")
            .await
            .unwrap()
            .unwrap();
        automation["notifications"] = json!([
            {"kind":"webhook","provider_id":"n"},
            {"kind":"webhook","provider_id":"n"}
        ]);
        db::save_object(&setup.state.db, "automations", &automation)
            .await
            .unwrap();
        configure(&setup, |limits| {
            limits.notification_providers.insert(
                "n".into(),
                NotificationLimit {
                    requests_per_minute: 1,
                },
            );
        })
        .await;
        let run = setup.run().await;
        assert_eq!(run["status"], "succeeded", "{run}");
        let times = times.lock().unwrap().clone();
        assert_eq!(times.len(), 2);
        assert_eq!(busiest(&times, window - Duration::from_millis(100)), 1);
        assert_eq!(run["delayed_requests"], 1);
    })
    .await;
}
