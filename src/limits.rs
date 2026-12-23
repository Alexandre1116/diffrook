//! Configurable rate limits: the stored settings, the per-provider request
//! window and the state a run shares with the queue while it executes.
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};
use tokio::time::Instant;

const SETTINGS_KEY: &str = "rate_limits";
/// Longest wait a run is put back in the queue for.
pub const MAX_REQUEUE_WAIT: Duration = Duration::from_secs(3600);

/// The defaults reproduce an unconfigured instance: one run at a time, no
/// retries, no request limits and no stored model responses. Zero means
/// unlimited.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimits {
    pub max_concurrent_runs: u32,
    pub max_retries: u32,
    pub keep_invalid_responses: bool,
    pub providers: BTreeMap<String, ProviderLimit>,
    pub notification_providers: BTreeMap<String, NotificationLimit>,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            max_concurrent_runs: 1,
            max_retries: 0,
            keep_invalid_responses: false,
            providers: BTreeMap::new(),
            notification_providers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderLimit {
    pub requests_per_minute: u32,
    pub max_concurrent_runs: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationLimit {
    pub requests_per_minute: u32,
}

impl RateLimits {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=10).contains(&self.max_concurrent_runs) {
            return Err("Simultaneous runs must be between 1 and 10");
        }
        if self.max_retries > 10 {
            return Err("Retries must be between 0 and 10");
        }
        if self.providers.values().any(|p| p.max_concurrent_runs > 10) {
            return Err("Simultaneous runs per provider must be between 0 and 10");
        }
        if self
            .providers
            .values()
            .map(|p| p.requests_per_minute)
            .chain(
                self.notification_providers
                    .values()
                    .map(|p| p.requests_per_minute),
            )
            .any(|rpm| rpm > 10_000)
        {
            return Err("Requests per minute must be between 0 and 10000");
        }
        Ok(())
    }

    pub fn provider(&self, id: &str) -> ProviderLimit {
        self.providers.get(id).cloned().unwrap_or_default()
    }

    pub fn notification_rpm(&self, id: &str) -> u32 {
        self.notification_providers
            .get(id)
            .map_or(0, |p| p.requests_per_minute)
    }

    pub async fn load(db: &SqlitePool) -> anyhow::Result<Self> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT value FROM app_settings WHERE key=?")
                .bind(SETTINGS_KEY)
                .fetch_optional(db)
                .await?;
        Ok(match stored {
            Some(text) => serde_json::from_str(&text)?,
            None => Self::default(),
        })
    }

    pub async fn save(&self, db: &SqlitePool) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
            .bind(SETTINGS_KEY)
            .bind(serde_json::to_string(self)?)
            .execute(db)
            .await?;
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sliding window of the requests sent per destination. Limited requests are
/// also written to the database, so a restart does not open a fresh window.
pub struct Throttle {
    window: Duration,
    db: Option<SqlitePool>,
    writing: tokio::sync::Mutex<()>,
    sent: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new(Duration::from_secs(60))
    }
}

impl Throttle {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            db: None,
            writing: Default::default(),
            sent: Mutex::default(),
        }
    }

    /// The one-minute window, restored from what was sent before a restart.
    pub async fn persistent(db: SqlitePool) -> anyhow::Result<Self> {
        let mut throttle = Self::default();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT substr(key,10),value FROM app_settings WHERE key LIKE 'throttle.%'",
        )
        .fetch_all(&db)
        .await?;
        let now = chrono::Utc::now().timestamp_millis();
        for (key, value) in rows {
            let times: Vec<i64> = serde_json::from_str(&value)?;
            let times = times
                .into_iter()
                .filter_map(|at| {
                    let age = Duration::from_millis(now.saturating_sub(at).max(0) as u64);
                    (age < throttle.window)
                        .then(|| Instant::now().checked_sub(age))
                        .flatten()
                })
                .collect();
            lock(&throttle.sent).insert(key, times);
        }
        throttle.db = Some(db);
        Ok(throttle)
    }

    /// `try_take`, recorded durably before the caller sends the request.
    pub async fn take(&self, key: &str, limit: u32) -> Result<(), Duration> {
        self.try_take(key, limit)?;
        let Some(db) = self.db.as_ref().filter(|_| limit > 0) else {
            return Ok(());
        };
        let _writing = self.writing.lock().await;
        let now = chrono::Utc::now().timestamp_millis();
        let times: Vec<i64> = lock(&self.sent)
            .get(key)
            .into_iter()
            .flatten()
            .map(|t| now - t.elapsed().as_millis() as i64)
            .collect();
        let saved = sqlx::query("INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
            .bind(format!("throttle.{key}"))
            .bind(serde_json::json!(times).to_string())
            .execute(db)
            .await;
        if let Err(e) = saved {
            tracing::warn!("could not record a rate limited request: {e}");
        }
        Ok(())
    }

    fn check(&self, key: &str, limit: u32, take: bool) -> Result<(), Duration> {
        if limit == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut sent = lock(&self.sent);
        let times = sent.entry(key.to_owned()).or_default();
        while times.front().is_some_and(|t| now - *t >= self.window) {
            times.pop_front();
        }
        if times.len() >= limit as usize {
            // Room appears when enough of the oldest requests leave the window.
            return Err(self.window - (now - times[times.len() - limit as usize]));
        }
        if take {
            times.push_back(now);
        }
        Ok(())
    }

    /// Records a request if it fits, otherwise says how long to wait.
    pub fn try_take(&self, key: &str, limit: u32) -> Result<(), Duration> {
        self.check(key, limit, true)
    }

    pub fn has_slot(&self, key: &str, limit: u32) -> bool {
        self.check(key, limit, false).is_ok()
    }

    /// Waits for a slot. The wait is added to the run's deadline, so our own
    /// limit can never time a run out.
    pub async fn acquire(&self, key: &str, limit: u32, run: &RunControl) {
        let mut delayed = false;
        while let Err(wait) = self.take(key, limit).await {
            if !delayed {
                delayed = true;
                run.count_delayed();
            }
            run.extend(wait);
            tokio::time::sleep(wait).await;
        }
    }
}

/// What a running job shares with the queue; it survives a failed, cancelled
/// or timed out engine future.
pub struct RunControl {
    pub limits: RateLimits,
    pub throttle: Arc<Throttle>,
    /// How often this run has already been put back in the queue.
    pub requeues: u32,
    deadline: Mutex<Instant>,
    delayed: AtomicU64,
    attempts: Mutex<Vec<String>>,
    invalid_responses: Mutex<Vec<String>>,
}

impl RunControl {
    pub fn new(
        limits: RateLimits,
        throttle: Arc<Throttle>,
        timeout: Duration,
        requeues: u32,
    ) -> Self {
        Self {
            limits,
            throttle,
            requeues,
            deadline: Mutex::new(Instant::now() + timeout),
            delayed: AtomicU64::new(0),
            attempts: Mutex::default(),
            invalid_responses: Mutex::default(),
        }
    }
    pub fn deadline(&self) -> Instant {
        *lock(&self.deadline)
    }
    pub fn start(&self, timeout: Duration) {
        *lock(&self.deadline) = Instant::now() + timeout;
    }
    pub fn extend(&self, by: Duration) {
        *lock(&self.deadline) += by;
    }
    pub fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }
    pub fn count_delayed(&self) {
        self.delayed.fetch_add(1, Ordering::Relaxed);
    }
    pub fn delayed(&self) -> u64 {
        self.delayed.load(Ordering::Relaxed)
    }
    pub fn record(&self, line: String) {
        lock(&self.attempts).push(line);
    }
    pub fn attempts(&self) -> Vec<String> {
        lock(&self.attempts).clone()
    }
    pub fn keep_invalid_response(&self, text: String) {
        let mut kept = lock(&self.invalid_responses);
        if kept.len() < 4 {
            kept.push(text);
        }
    }
    pub fn invalid_responses(&self) -> Vec<String> {
        lock(&self.invalid_responses).clone()
    }
}

/// The provider asked for a longer wait than the run has left.
#[derive(Debug)]
pub struct Requeue {
    pub wait: Duration,
}

impl std::fmt::Display for Requeue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "waiting {}s for the provider's rate limit",
            self.wait.as_secs()
        )
    }
}
impl std::error::Error for Requeue {}

const STORED_HALF: usize = 1500;
/// The words of the answer format. Every other word is masked.
const FORMAT_WORDS: [&str; 19] = [
    "json",
    "summary",
    "findings",
    "changes",
    "severity",
    "title",
    "file",
    "line",
    "explanation",
    "suggestion",
    "path",
    "content",
    "critical",
    "high",
    "medium",
    "low",
    "info",
    "true",
    "null",
];

/// Prepares an unusable model answer for storage. No scanner can recognise every
/// secret, so none of the answer's own text is kept: letters and digits become
/// `x` except the format's field names. Punctuation, spacing and length survive,
/// which is what shows truncation, stray prose or broken quoting. Only the start
/// and the end of a long answer are kept.
pub fn mask_response(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(|c: char| !c.is_alphanumeric()) {
        let end = piece
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(piece.len());
        let (word, separator) = piece.split_at(end);
        if FORMAT_WORDS.contains(&word) {
            out.push_str(word);
        } else {
            out.extend(word.chars().map(|_| 'x'));
        }
        out.push_str(separator);
    }
    let count = out.chars().count();
    if count <= STORED_HALF * 2 {
        return out;
    }
    let head: String = out.chars().take(STORED_HALF).collect();
    let tail: String = out.chars().skip(count - STORED_HALF).collect();
    format!(
        "{head}\n[... {} characters omitted ...]\n{tail}",
        count - STORED_HALF * 2
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_window_is_a_minute_and_never_holds_more_than_the_limit() {
        let throttle = Throttle::default();
        assert!(throttle.try_take("a", 2).is_ok());
        assert!(throttle.try_take("a", 2).is_ok());
        let wait = throttle.try_take("a", 2).unwrap_err();
        assert!(wait > Duration::from_secs(59) && wait <= Duration::from_secs(60));
        assert!(throttle.try_take("b", 2).is_ok());
        assert!(throttle.try_take("a", 0).is_ok(), "zero is unlimited");
    }

    #[tokio::test]
    async fn a_restart_does_not_open_a_fresh_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = crate::db::open(path.to_str().unwrap()).await.unwrap();
        let before = Throttle::persistent(db.clone()).await.unwrap();
        assert!(before.take("p:a", 1).await.is_ok());
        assert!(before.take("p:free", 0).await.is_ok());
        let after = Throttle::persistent(db).await.unwrap();
        assert!(after.take("p:a", 1).await.is_err());
    }

    #[test]
    fn stored_responses_keep_the_shape_and_none_of_the_text() {
        assert_eq!(
            mask_response(r#"Sure! {"summary": "pwd is hunter2", "line": 41,"#),
            r#"xxxx! {"summary": "xxx xx xxxxxxx", "line": xx,"#
        );
        let long = format!("{{{}]", "word ".repeat(2000));
        let out = mask_response(&long);
        assert!(out.starts_with('{') && out.ends_with(']') && out.len() < 3100);
        assert!(out.contains("characters omitted") && !out.contains("word"));
    }
}
