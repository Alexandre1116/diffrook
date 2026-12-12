//! Request pacing for outbound AI and notification calls.
//!
//! A provider that answers HTTP 429 should cost a short wait, not a failed
//! run. Limits are stored in `app_settings` and read when a run starts, so a
//! change applies from the next run on.

use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const SETTING_KEY: &str = "rate_limits";
const MAX_PER_MINUTE: u64 = 10_000;
const MAX_RETRIES: u64 = 10;
/// A server may ask for a long pause. The run timeout still applies, but one
/// call never sleeps longer than this.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateConfig {
    /// Requests per minute to each AI provider. 0 means no limit.
    pub ai_requests_per_minute: u32,
    /// Requests per minute to each external notification destination. 0 means no limit.
    pub notification_requests_per_minute: u32,
    /// Extra attempts after HTTP 429, 502, 503 or 504.
    pub max_retries: u32,
}

impl Default for RateConfig {
    fn default() -> Self {
        Self {
            ai_requests_per_minute: 0,
            notification_requests_per_minute: 0,
            max_retries: 2,
        }
    }
}

impl RateConfig {
    /// Reads the three numbers from a request body. Missing fields keep the
    /// value in `current`, so a client can change one field.
    pub fn from_request(body: &Value, current: RateConfig) -> Result<Self, String> {
        let field = |name: &str, max: u64, fallback: u32| -> Result<u32, String> {
            match body.get(name) {
                None | Some(Value::Null) => Ok(fallback),
                Some(v) => match v.as_u64() {
                    Some(n) if n <= max => Ok(n as u32),
                    _ => Err(format!("{name} must be a whole number from 0 to {max}")),
                },
            }
        };
        if !body.is_object() {
            return Err("Expected a JSON object".into());
        }
        Ok(Self {
            ai_requests_per_minute: field(
                "ai_requests_per_minute",
                MAX_PER_MINUTE,
                current.ai_requests_per_minute,
            )?,
            notification_requests_per_minute: field(
                "notification_requests_per_minute",
                MAX_PER_MINUTE,
                current.notification_requests_per_minute,
            )?,
            max_retries: field("max_retries", MAX_RETRIES, current.max_retries)?,
        })
    }

    pub fn json(&self) -> Value {
        json!({
            "ai_requests_per_minute": self.ai_requests_per_minute,
            "notification_requests_per_minute": self.notification_requests_per_minute,
            "max_retries": self.max_retries,
        })
    }
}

/// A stored value that no longer parses falls back to the defaults: a bad
/// setting must not stop reviews.
pub async fn load(db: &SqlitePool) -> RateConfig {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM app_settings WHERE key=?")
        .bind(SETTING_KEY)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();
    stored
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| RateConfig::from_request(&value, RateConfig::default()).ok())
        .unwrap_or_default()
}

pub async fn save(db: &SqlitePool, config: RateConfig) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )
    .bind(SETTING_KEY)
    .bind(config.json().to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Sliding one-minute window per destination. It lives in `AppState`, so the
/// count survives from one run to the next.
#[derive(Default)]
pub struct Limiter {
    windows: tokio::sync::Mutex<HashMap<String, VecDeque<Instant>>>,
    delayed: AtomicU64,
    waited_ms: AtomicU64,
}

impl Limiter {
    /// Waits until `key` has fewer than `per_minute` requests in the last
    /// minute, then records one. Returns how long it waited.
    pub async fn acquire(&self, key: &str, per_minute: u32) -> Duration {
        self.acquire_in(key, per_minute, Duration::from_secs(60))
            .await
    }

    pub(crate) async fn acquire_in(&self, key: &str, limit: u32, window: Duration) -> Duration {
        if limit == 0 {
            return Duration::ZERO;
        }
        let started = Instant::now();
        loop {
            let wait = {
                let mut windows = self.windows.lock().await;
                let now = Instant::now();
                let sent = windows.entry(key.to_owned()).or_default();
                while sent
                    .front()
                    .is_some_and(|t| now.duration_since(*t) >= window)
                {
                    sent.pop_front();
                }
                if (sent.len() as u64) < u64::from(limit) {
                    sent.push_back(now);
                    None
                } else {
                    // The oldest request leaves the window at this moment.
                    sent.front()
                        .map(|oldest| window.saturating_sub(now.duration_since(*oldest)))
                }
            };
            match wait {
                None => break,
                Some(pause) => tokio::time::sleep(pause.max(Duration::from_millis(5))).await,
            }
        }
        let waited = started.elapsed();
        if waited >= Duration::from_millis(5) {
            self.delayed.fetch_add(1, Ordering::Relaxed);
            self.waited_ms
                .fetch_add(waited.as_millis() as u64, Ordering::Relaxed);
        }
        waited
    }

    /// Counts a request held back by a provider's own HTTP 429 or 5xx answer.
    pub fn note_retry(&self, pause: Duration) {
        self.delayed.fetch_add(1, Ordering::Relaxed);
        self.waited_ms
            .fetch_add(pause.as_millis() as u64, Ordering::Relaxed);
    }

    /// Requests delayed since the process started, and the total time waited.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.delayed.load(Ordering::Relaxed),
            self.waited_ms.load(Ordering::Relaxed),
        )
    }
}

/// What one run needs to pace its outbound calls.
#[derive(Clone)]
pub struct RateControl {
    pub config: RateConfig,
    pub limiter: Arc<Limiter>,
    pub backoff_base: Duration,
}

impl RateControl {
    pub fn new(config: RateConfig, limiter: Arc<Limiter>) -> Self {
        Self {
            config,
            limiter,
            backoff_base: Duration::from_secs(2),
        }
    }

    /// No limit and no retries: for callers that must behave as before.
    pub fn unlimited() -> Self {
        Self {
            config: RateConfig {
                ai_requests_per_minute: 0,
                notification_requests_per_minute: 0,
                max_retries: 0,
            },
            limiter: Arc::new(Limiter::default()),
            backoff_base: Duration::from_millis(1),
        }
    }

    /// How long to wait before attempt `attempt + 1`, or `None` when the
    /// answer is final or the retries are used up.
    pub fn retry_delay(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        attempt: u32,
    ) -> Option<Duration> {
        if attempt >= self.config.max_retries || !retryable(status) {
            return None;
        }
        let asked = headers
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER));
        Some(asked.unwrap_or_else(|| {
            self.backoff_base
                .saturating_mul(1u32 << attempt.min(8))
                .min(MAX_BACKOFF)
        }))
    }
}

fn retryable(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_window_holds_back_requests_over_the_limit() {
        let limiter = Limiter::default();
        let window = Duration::from_millis(200);
        let start = Instant::now();
        for _ in 0..2 {
            assert!(limiter.acquire_in("a", 2, window).await < Duration::from_millis(50));
        }
        // The third request must wait for the first to leave the window.
        let waited = limiter.acquire_in("a", 2, window).await;
        assert!(waited >= Duration::from_millis(150), "waited {waited:?}");
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert_eq!(limiter.stats().0, 1);
    }

    #[tokio::test]
    async fn limits_are_per_key_and_zero_means_unlimited() {
        let limiter = Limiter::default();
        let window = Duration::from_millis(300);
        limiter.acquire_in("a", 1, window).await;
        assert!(limiter.acquire_in("b", 1, window).await < Duration::from_millis(50));
        for _ in 0..50 {
            assert_eq!(limiter.acquire_in("c", 0, window).await, Duration::ZERO);
        }
        assert_eq!(limiter.stats(), (0, 0));
    }

    #[test]
    fn retry_waits_follow_retry_after_then_back_off() {
        let control = RateControl::new(RateConfig::default(), Arc::new(Limiter::default()));
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().unwrap());
        assert_eq!(
            control.retry_delay(StatusCode::TOO_MANY_REQUESTS, &headers, 0),
            Some(Duration::from_secs(7))
        );
        headers.insert(RETRY_AFTER, "9999".parse().unwrap());
        assert_eq!(
            control.retry_delay(StatusCode::SERVICE_UNAVAILABLE, &headers, 0),
            Some(MAX_RETRY_AFTER)
        );
        let none = HeaderMap::new();
        assert_eq!(
            control.retry_delay(StatusCode::BAD_GATEWAY, &none, 0),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            control.retry_delay(StatusCode::BAD_GATEWAY, &none, 1),
            Some(Duration::from_secs(4))
        );
        // Used up, and answers that retrying cannot change.
        assert_eq!(control.retry_delay(StatusCode::BAD_GATEWAY, &none, 2), None);
        assert_eq!(
            control.retry_delay(StatusCode::UNAUTHORIZED, &none, 0),
            None
        );
        assert_eq!(control.retry_delay(StatusCode::BAD_REQUEST, &none, 0), None);
    }

    #[test]
    fn settings_are_validated_and_partial_updates_keep_the_rest() {
        let current = RateConfig {
            ai_requests_per_minute: 30,
            notification_requests_per_minute: 10,
            max_retries: 3,
        };
        let updated =
            RateConfig::from_request(&json!({"ai_requests_per_minute": 5}), current).unwrap();
        assert_eq!(updated.ai_requests_per_minute, 5);
        assert_eq!(updated.notification_requests_per_minute, 10);
        assert_eq!(updated.max_retries, 3);
        for bad in [
            json!({"ai_requests_per_minute": -1}),
            json!({"ai_requests_per_minute": 1.5}),
            json!({"ai_requests_per_minute": "10"}),
            json!({"max_retries": 11}),
            json!({"notification_requests_per_minute": 10001}),
            json!([]),
        ] {
            assert!(RateConfig::from_request(&bad, current).is_err(), "{bad}");
        }
    }
}
