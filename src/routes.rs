use crate::{
    auth,
    core::{error, AppState, RunSlot},
    db,
    limits::{RateLimits, Requeue, RunControl},
};
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use sqlx::Row;
use std::collections::HashSet;
use std::time::Duration;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/api/status", get(status))
        .route(
            "/api/plans",
            get(|| async { Json(crate::licensing::catalog()) }),
        )
        .route(
            "/api/setup",
            post(auth::setup).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/login",
            post(auth::login).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/logout", post(auth::logout))
        .route("/api/auth/oidc/start", get(crate::sso::start))
        .route("/api/auth/oidc/callback", get(crate::sso::callback))
        .route("/api/dashboard", get(dashboard))
        .route("/api/rewind", get(rewind))
        .route("/api/license", get(license_status))
        .route(
            "/api/rate-limits",
            get(get_rate_limits).put(put_rate_limits),
        )
        .route(
            "/api/license/beta-plan",
            post(select_beta_plan).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/updates", get(crate::updates::api))
        .route(
            "/api/updates/check",
            axum::routing::post(crate::updates::check_now),
        )
        .route(
            "/api/updates/policy",
            axum::routing::post(crate::updates::set_policy),
        )
        .route(
            "/api/updates/channel",
            axum::routing::post(crate::updates::set_channel),
        )
        .route(
            "/api/updates/apply",
            axum::routing::post(crate::updates::apply),
        )
        .route(
            "/api/updates/cancel",
            axum::routing::post(crate::updates::cancel_pending),
        )
        .route(
            "/api/connections",
            get(list_connections).post(create_connection),
        )
        .route("/api/providers", get(list_providers).post(create_provider))
        .route(
            "/api/notification-providers",
            get(list_notification_providers).post(create_notification_provider),
        )
        .route(
            "/api/automations",
            get(list_automations).post(create_automation),
        )
        .route("/api/runs", get(list_runs))
        .route(
            "/api/connections/{id}",
            put(update_connection).delete(delete_connection),
        )
        .route(
            "/api/providers/{id}",
            put(update_provider).delete(delete_provider),
        )
        .route(
            "/api/notification-providers/{id}",
            put(update_notification_provider).delete(delete_notification_provider),
        )
        .route(
            "/api/automations/{id}",
            put(update_automation).delete(delete_automation),
        )
        .route("/api/connections/{id}/test", post(test_connection))
        .route("/api/providers/{id}/test", post(test_provider))
        .route(
            "/api/notification-providers/{id}/test",
            post(test_notification_provider),
        )
        .route("/api/automations/{id}/run", post(run_automation))
        .route("/api/runs/{id}", get(get_run))
        .route("/api/runs/{id}/cancel", post(cancel_run))
        .route("/api/runs/{id}/retry", post(retry_run))
        .route("/api/schedule/preview", post(schedule_preview))
        .route("/api/webhooks/{connection_id}", post(webhook))
        .route("/api/{*path}", axum::routing::any(api_not_found))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::security::protect,
        ))
        .with_state(state)
}
async fn health(State(state): State<AppState>) -> Response {
    match sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.db)
        .await
    {
        Ok(1) => Json(json!({"ok":true})).into_response(),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "Database unavailable"),
    }
}
async fn api_not_found() -> Response {
    error(StatusCode::NOT_FOUND, "API route not found")
}

// Axum handlers return the response directly; boxing here would add an allocation per rejection.
#[allow(clippy::result_large_err)]
pub(crate) async fn guard(state: &AppState, h: &HeaderMap, mutating: bool) -> Result<(), Response> {
    match auth::authenticate(state, h).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(error(StatusCode::UNAUTHORIZED, "Authentication required")),
        Err(e) => return Err(error(StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
    if mutating && !state.security.origin_ok(h) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Invalid request origin or CSRF header",
        ));
    }
    Ok(())
}
async fn status(State(s): State<AppState>, h: HeaderMap) -> Response {
    let setup = s.security.local_login && auth::is_setup_required(&s).await.unwrap_or(true);
    let sso = s.security.oidc.is_some() && s.license.can_start_sso(&s.db).await.unwrap_or(false);
    Json(json!({"setup_required":setup,"authenticated":auth::authenticate(&s,&h).await.ok().flatten().is_some(),"version":env!("CARGO_PKG_VERSION"),"sso_enabled":sso,"sso_requires_license":s.security.oidc.is_some() && !sso,"installation_id":s.license.installation_id,"local_login_enabled":s.security.local_login})).into_response()
}
async fn license_status(State(s): State<AppState>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    match s.license.status(&s.db).await {
        Ok(status) => Json(status).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BetaPlanSelection {
    edition: String,
}

async fn select_beta_plan(
    State(s): State<AppState>,
    h: HeaderMap,
    Json(selection): Json<BetaPlanSelection>,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    if !s.license.can_select_beta_plan()
        || !matches!(
            selection.edition.as_str(),
            "individual" | "freelancer" | "teams"
        )
    {
        return error(StatusCode::FORBIDDEN, "Individual is free and included by default. The free Freelancer and Teams beta offer has ended; paid plans are Coming soon. Existing signed licenses remain valid.");
    }
    if s.license
        .select_beta_plan(&s.db, &selection.edition)
        .await
        .is_err()
    {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to save the beta plan",
        );
    }
    match s.license.status(&s.db).await {
        Ok(status) => Json(status).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn list_objects(s: &AppState, h: &HeaderMap, kind: &str) -> Response {
    if let Err(r) = guard(s, h, false).await {
        return r;
    }
    match db::objects(&s.db, kind).await {
        Ok(mut rows) => {
            for row in &mut rows {
                if let Err(e) = s.mask(kind, row) {
                    return error(StatusCode::INTERNAL_SERVER_ERROR, e);
                }
            }
            Json(rows).into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn list_connections(State(s): State<AppState>, h: HeaderMap) -> Response {
    list_objects(&s, &h, "connections").await
}
async fn list_providers(State(s): State<AppState>, h: HeaderMap) -> Response {
    list_objects(&s, &h, "providers").await
}
async fn list_notification_providers(State(s): State<AppState>, h: HeaderMap) -> Response {
    list_objects(&s, &h, "notification_providers").await
}
async fn list_automations(State(s): State<AppState>, h: HeaderMap) -> Response {
    list_objects(&s, &h, "automations").await
}

async fn get_rate_limits(State(s): State<AppState>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    let delayed = sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(SUM(json_extract(body,'$.delayed_requests')),0) FROM runs",
    )
    .fetch_one(&s.db)
    .await;
    match (RateLimits::load(&s.db).await, delayed) {
        (Ok(limits), Ok(delayed)) => {
            Json(json!({"limits":limits,"delayed_requests":delayed})).into_response()
        }
        (Err(e), _) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        (_, Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn put_rate_limits(
    State(s): State<AppState>,
    h: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let mut limits: RateLimits = match serde_json::from_value(value) {
        Ok(limits) => limits,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    if let Err(e) = limits.validate() {
        return error(StatusCode::BAD_REQUEST, e);
    }
    // Entries for providers deleted meanwhile are dropped.
    for (kind, ids) in [
        (
            "providers",
            limits.providers.keys().cloned().collect::<Vec<_>>(),
        ),
        (
            "notification_providers",
            limits.notification_providers.keys().cloned().collect(),
        ),
    ] {
        for id in ids {
            match db::object(&s.db, kind, &id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if kind == "providers" {
                        limits.providers.remove(&id);
                    } else {
                        limits.notification_providers.remove(&id);
                    }
                }
                Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
    }
    match limits.save(&s.db).await {
        Ok(()) => Json(limits).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
/// A connection test is a request too: refuse it rather than exceed the limit.
async fn over_limit(s: &AppState, key: &str, limit: u32) -> Option<Response> {
    let wait = s.throttle.take(key, limit).await.err()?;
    let message = format!("Rate limit reached; try again in {}s", wait.as_secs() + 1);
    Some(Json(json!({"ok":false,"message":message})).into_response())
}

const MAX_FALLBACKS: usize = 3;

fn fallbacks(automation: &Value) -> impl Iterator<Item = &Value> {
    automation["fallbacks"].as_array().into_iter().flatten()
}

fn validate(kind: &str, v: &Value) -> Result<(), String> {
    if !v.is_object() {
        return Err("Expected a JSON object".into());
    }
    let strf = |k: &str| v[k].as_str().unwrap_or("");
    match kind {
        "connections" => {
            let Some(scm_kind) = crate::scm::Kind::parse(strf("kind")) else {
                return Err("Connection name and supported kind are required".into());
            };
            if strf("name").trim().is_empty() {
                return Err("Connection name and supported kind are required".into());
            }
            let base = if strf("base_url").is_empty() {
                scm_kind.default_base().unwrap_or("")
            } else {
                strf("base_url")
            };
            if !base.is_empty() {
                crate::network::validate_url(base).map_err(|e| e.to_string())?;
                let u = url::Url::parse(base).map_err(|_| "Invalid connection URL")?;
                if !["http", "https"].contains(&u.scheme())
                    || u.username() != ""
                    || u.password().is_some()
                {
                    return Err(
                        "Connection URL must be HTTP(S) without embedded credentials".into(),
                    );
                }
            } else {
                return Err(format!("{} instance URL is required", scm_kind.label()));
            }
        }
        "providers" => {
            if strf("name").trim().is_empty()
                || !["openai", "ollama", "anthropic"].contains(&strf("kind"))
            {
                return Err("Provider name and supported kind are required".into());
            }
            if strf("default_model").trim().is_empty() {
                return Err("Default model is required".into());
            }
            if strf("kind") == "openai" && strf("base_url").is_empty() {
                return Err("OpenAI-compatible API base URL is required".into());
            }
            if !strf("token_parameter").is_empty()
                && !["max_tokens", "max_completion_tokens"].contains(&strf("token_parameter"))
            {
                return Err("Unsupported token parameter".into());
            }
            if !strf("base_url").is_empty() {
                crate::network::validate_url(strf("base_url")).map_err(|e| e.to_string())?;
                let u = url::Url::parse(strf("base_url")).map_err(|_| "Invalid provider URL")?;
                if !["http", "https"].contains(&u.scheme())
                    || u.username() != ""
                    || u.password().is_some()
                {
                    return Err("Provider URL must be HTTP(S) without embedded credentials".into());
                }
            }
        }
        "notification_providers" => {
            if strf("name").trim().is_empty()
                || !["discord", "slack", "teams", "webhook"].contains(&strf("kind"))
            {
                return Err("Notification provider name and supported type are required".into());
            }
            let raw = strf("url");
            if !raw.starts_with("enc:") {
                crate::network::validate_url(raw).map_err(|e| e.to_string())?;
                let u = url::Url::parse(raw).map_err(|_| "Notification URL is required")?;
                if !["http", "https"].contains(&u.scheme())
                    || !u.username().is_empty()
                    || u.password().is_some()
                {
                    return Err(
                        "Notification URL must use HTTP(S) without embedded credentials".into(),
                    );
                }
            }
        }
        "automations" => {
            if strf("name").trim().is_empty()
                || !["review", "fix_pr", "solve_issue", "audit"].contains(&strf("action"))
            {
                return Err("Automation name and supported action are required".into());
            }
            for field in ["trigger", "filters", "limits", "fix"] {
                if !v[field].is_object() {
                    return Err(format!("{field} must be an object"));
                }
            }
            let mode = v["fix"]["mode"].as_str().unwrap_or("new_branch");
            if !["new_branch", "existing_branch"].contains(&mode)
                || (strf("action") == "solve_issue" && mode == "existing_branch")
            {
                return Err(
                    "Issue fixes require a new branch; existing branch mode is only for PR fixes"
                        .into(),
                );
            }
            let destinations = v["notifications"]
                .as_array()
                .ok_or("notifications must be an array")?;
            for n in destinations {
                let kind = n["kind"].as_str().unwrap_or("");
                if !n.is_object()
                    || ![
                        "pr_comment",
                        "issue_comment",
                        "discord",
                        "slack",
                        "teams",
                        "webhook",
                    ]
                    .contains(&kind)
                {
                    return Err("Unsupported notification destination".into());
                }
                if !["pr_comment", "issue_comment"].contains(&kind)
                    && n["provider_id"].as_str().is_none_or(str::is_empty)
                {
                    let raw = n["url"].as_str().unwrap_or("");
                    if !raw.starts_with("enc:") {
                        crate::network::validate_url(raw).map_err(|e| e.to_string())?;
                        let u = url::Url::parse(raw).map_err(|_| "Notification URL is required")?;
                        if !["http", "https"].contains(&u.scheme())
                            || !u.username().is_empty()
                            || u.password().is_some()
                        {
                            return Err(
                                "Notification URL must use HTTP(S) without embedded credentials"
                                    .into(),
                            );
                        }
                    }
                }
            }
            for k in ["connection_id", "provider_id"] {
                if strf(k).is_empty() {
                    return Err(format!("{k} is required"));
                }
            }
            if fallbacks(v).count() > MAX_FALLBACKS {
                return Err(format!(
                    "At most {MAX_FALLBACKS} fallback models are allowed"
                ));
            }
            if fallbacks(v).any(|f| f["provider_id"].as_str().is_none_or(str::is_empty)) {
                return Err("Choose an AI provider for every fallback model".into());
            }
            if v["repositories"]
                .as_array()
                .is_none_or(|a| a.is_empty() || a.len() > 100)
            {
                return Err("Provide between 1 and 100 repositories".into());
            }
            for r in v["repositories"].as_array().unwrap() {
                let Some(r) = r.as_str() else {
                    return Err("Repository entries must be strings".into());
                };
                // owner/name everywhere; GitLab also allows nested groups. The
                // connection's own limit is enforced when the repository is used.
                let parts: Vec<_> = r.split('/').collect();
                if parts.len() < 2
                    || parts.len() > crate::scm::Kind::GitLab.max_repository_segments()
                    || parts.iter().any(|p| {
                        p.is_empty() || *p == "." || *p == ".." || p.contains([' ', ':', '\\'])
                    })
                {
                    return Err(format!("Invalid repository: {r}"));
                }
            }
            let l = &v["limits"];
            for (field, min, max) in [
                ("max_files", 1, 2000),
                ("max_file_bytes", 1024, 2_000_000),
                ("max_context_chars", 1000, 2_000_000),
                ("max_output_tokens", 100, 100_000),
                ("timeout_seconds", 5, 3600),
                ("max_fix_files", 1, 100),
            ] {
                let n = l[field].as_i64().unwrap_or(-1);
                if n < min || n > max {
                    return Err(format!("limits.{field} must be between {min} and {max}"));
                }
            }
            if v["trigger"]["schedule_enabled"] == true {
                let c = v["trigger"]["cron"].as_str().unwrap_or("");
                let normalized = normalize_cron(c).map_err(|_| "Invalid cron expression")?;
                cron::Schedule::from_str(&normalized).map_err(|_| "Invalid cron expression")?;
                let tz = v["trigger"]["timezone"].as_str().unwrap_or("UTC");
                tz.parse::<chrono_tz::Tz>()
                    .map_err(|_| "Invalid timezone")?;
            }
        }
        _ => return Err("Unknown object kind".into()),
    }
    Ok(())
}
use std::str::FromStr;
pub(crate) fn normalize_cron(expression: &str) -> Result<String, ()> {
    let fields: Vec<_> = expression.split_whitespace().collect();
    match fields.len() {
        5 => {
            let mut f = fields.iter().map(|x| x.to_string()).collect::<Vec<_>>();
            f[4] = normalize_weekdays(&f[4])?;
            Ok(format!("0 {}", f.join(" ")))
        }
        6 | 7 => Ok(expression.to_owned()),
        _ => Err(()),
    }
}
fn normalize_weekdays(field: &str) -> Result<String, ()> {
    let mut out = Vec::new();
    for part in field.split(',') {
        let (base, step) = part
            .split_once('/')
            .map_or((part, None), |(a, b)| (a, Some(b)));
        let (lo, hi) = if base == "*" {
            (0, 6)
        } else if let Some((lo, hi)) = base.split_once('-') {
            (day_number(lo)?, day_number(hi)?)
        } else {
            let start = day_number(base)?;
            (start, if step.is_some() { 7 } else { start })
        };
        let step = step
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| ())?
            .unwrap_or(1);
        if step == 0 || lo > hi {
            return Err(());
        }
        for day in (lo..=hi).step_by(step) {
            out.push(day_name(&day.to_string())?);
        }
    }
    Ok(out.join(","))
}
fn day_number(value: &str) -> Result<u8, ()> {
    let upper = value.to_ascii_uppercase();
    if let Some(day) = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"]
        .iter()
        .position(|name| *name == upper)
    {
        return Ok(day as u8);
    }
    let day = value.parse::<u8>().map_err(|_| ())?;
    if day > 7 {
        return Err(());
    }
    Ok(day)
}
fn day_name(value: &str) -> Result<String, ()> {
    let n = value.parse::<u8>().map_err(|_| ())?;
    Ok(match n {
        0 | 7 => "SUN",
        1 => "MON",
        2 => "TUE",
        3 => "WED",
        4 => "THU",
        5 => "FRI",
        6 => "SAT",
        _ => return Err(()),
    }
    .to_owned())
}
async fn object_write(
    s: AppState,
    h: HeaderMap,
    kind: &'static str,
    id: Option<String>,
    Json(mut v): Json<Value>,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    if !v.is_object() {
        return error(StatusCode::BAD_REQUEST, "Expected a JSON object");
    }
    v = match crate::input::sanitize(kind, v) {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let is_create = id.is_none();
    let object_id = id.clone();
    if let Some(id) = id {
        if let Some(prev) = db::object(&s.db, kind, &id).await.ok().flatten() {
            let secrets = match kind {
                "connections" => vec!["token", "webhook_secret"],
                "providers" => vec!["api_key"],
                "notification_providers" => vec!["url"],
                _ => vec![],
            };
            for f in secrets {
                if v[f].as_str().unwrap_or("").is_empty() {
                    v[f] = prev[f].clone()
                }
            }
            if kind == "automations" {
                if let (Some(new), Some(old)) = (
                    v["notifications"].as_array_mut(),
                    prev["notifications"].as_array(),
                ) {
                    let mut new_counts = std::collections::HashMap::<String, usize>::new();
                    for n in new.iter() {
                        *new_counts
                            .entry(n["kind"].as_str().unwrap_or("").to_owned())
                            .or_default() += 1;
                    }
                    let mut old_counts = std::collections::HashMap::<String, usize>::new();
                    for o in old {
                        *old_counts
                            .entry(o["kind"].as_str().unwrap_or("").to_owned())
                            .or_default() += 1;
                    }
                    for n in new.iter_mut() {
                        if n["provider_id"].as_str().is_some() {
                            n["url"] = json!("");
                            continue;
                        }
                        if !n["url"].as_str().unwrap_or("").is_empty() {
                            continue;
                        }
                        let by_id = n["id"].as_str().and_then(|nid| {
                            old.iter()
                                .find(|o| o["id"].as_str() == Some(nid) && o["kind"] == n["kind"])
                        });
                        let kind_name = n["kind"].as_str().unwrap_or("");
                        let by_kind = if n["id"].is_null()
                            && new_counts.get(kind_name) == Some(&1)
                            && old_counts.get(kind_name) == Some(&1)
                        {
                            old.iter().find(|o| o["kind"].as_str() == Some(kind_name))
                        } else {
                            None
                        };
                        if let Some(o) = by_id.or(by_kind) {
                            n["url"] = o["url"].clone();
                        }
                    }
                }
            }
            v["id"] = json!(id);
            v["created_at"] = prev["created_at"].clone();
        } else {
            return error(StatusCode::NOT_FOUND, "Object not found");
        }
    }
    if let Err(e) = validate(kind, &v) {
        return error(StatusCode::BAD_REQUEST, e);
    }
    if kind == "automations" {
        for (table, key) in [
            ("connections", "connection_id"),
            ("providers", "provider_id"),
        ] {
            if db::object(&s.db, table, v[key].as_str().unwrap_or(""))
                .await
                .ok()
                .flatten()
                .is_none()
            {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown {}", key.replace("_id", "")),
                );
            }
        }
        for fallback in fallbacks(&v) {
            if db::object(
                &s.db,
                "providers",
                fallback["provider_id"].as_str().unwrap_or(""),
            )
            .await
            .ok()
            .flatten()
            .is_none()
            {
                return error(StatusCode::BAD_REQUEST, "Unknown fallback provider");
            }
        }
        for n in v["notifications"].as_array().into_iter().flatten() {
            let Some(id) = n["provider_id"].as_str() else {
                continue;
            };
            let provider = db::object(&s.db, "notification_providers", id)
                .await
                .ok()
                .flatten();
            if provider.as_ref().is_none_or(|p| p["kind"] != n["kind"]) {
                return error(
                    StatusCode::BAD_REQUEST,
                    "Notification provider is missing or its type does not match",
                );
            }
        }
        if let Some(restriction) = s.license.organization_repository_restriction() {
            if let Some(repo) = organization_repository(&s, &v).await {
                return error(StatusCode::FORBIDDEN, format!("{repo} {restriction}"));
            }
        }
    }
    if kind == "notification_providers" {
        if let Some(id) = object_id.as_deref() {
            let type_changed = db::object(&s.db, kind, id)
                .await
                .ok()
                .flatten()
                .is_some_and(|old| old["kind"] != v["kind"]);
            if type_changed
                && db::objects(&s.db, "automations").await.is_ok_and(|items| {
                    items.iter().any(|a| {
                        a["notifications"].as_array().is_some_and(|ns| {
                            ns.iter().any(|n| n["provider_id"].as_str() == Some(id))
                        })
                    })
                })
            {
                return error(
                    StatusCode::CONFLICT,
                    "Cannot change the type of a notification provider used by an automation",
                );
            }
        }
    }
    let now = chrono::Utc::now().to_rfc3339();
    if is_create {
        v["id"] = json!(uuid::Uuid::new_v4().to_string());
        v["created_at"] = json!(now.clone());
    }
    if kind == "automations" {
        if let Some(items) = v["notifications"].as_array_mut() {
            let mut ids = std::collections::HashSet::new();
            for item in items {
                if item["id"].as_str().is_none() {
                    item["id"] = json!(uuid::Uuid::new_v4().to_string())
                }
                if !ids.insert(item["id"].as_str().unwrap_or("").to_owned()) {
                    return error(StatusCode::BAD_REQUEST, "Notification ids must be unique");
                }
            }
        }
    }
    v["updated_at"] = json!(now);
    if let Err(e) = s.protect(kind, &mut v) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let mut result = v.clone();
    let mut show_star_prompt = false;
    if kind == "automations" {
        let saved = if is_create {
            db::create_automation_with_onboarding(&s.db, &v, s.license.limits().automations)
                .await
                .map(|(saved, first)| {
                    show_star_prompt = first;
                    saved
                })
        } else {
            db::update_automation(&s.db, &v).await
        };
        match saved {
            Ok(true) => (),
            Ok(false) if is_create => return error(StatusCode::FORBIDDEN, "Automation limit reached for this plan. Delete an automation or upgrade your self-hosted plan."),
            Ok(false) => return error(StatusCode::NOT_FOUND, "Automation not found"),
            Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
        }
    } else if let Err(e) = db::save_object(&s.db, kind, &v).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = s.mask(kind, &mut result) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let mut response = Json(result).into_response();
    if show_star_prompt {
        response.headers_mut().insert(
            "x-diffrook-star-prompt",
            axum::http::HeaderValue::from_static("1"),
        );
    }
    response
}
/// First configured repository that its code host reports as organization
/// owned. A failed lookup does not block saving: every run checks again and
/// fails closed.
async fn organization_repository(s: &AppState, automation: &Value) -> Option<String> {
    let id = automation["connection_id"].as_str()?;
    let mut conn = db::object(&s.db, "connections", id).await.ok()??;
    s.reveal("connections", &mut conn).ok()?;
    let scm = crate::scm::Scm::from_connection(&conn, &s.client).ok()?;
    for repo in automation["repositories"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
    {
        if scm.organization_owned(repo).await.unwrap_or(false) {
            return Some(repo.to_owned());
        }
    }
    None
}
async fn create_connection(State(s): State<AppState>, h: HeaderMap, v: Json<Value>) -> Response {
    let response = object_write(s.clone(), h, "connections", None, v).await;
    if response.status().is_success() {
        // Remember that setup happened once, so the first-run guidance does not
        // come back when the last connection is deleted later on.
        if let Err(e) = sqlx::query("INSERT INTO app_settings(key,value) VALUES('onboarding.connection_configured','1') ON CONFLICT(key) DO NOTHING")
            .execute(&s.db)
            .await
        {
            tracing::warn!("could not record the first connection: {e:#}");
        }
    }
    response
}
async fn update_connection(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    v: Json<Value>,
) -> Response {
    object_write(s, h, "connections", Some(id), v).await
}
async fn create_provider(State(s): State<AppState>, h: HeaderMap, v: Json<Value>) -> Response {
    object_write(s, h, "providers", None, v).await
}
async fn update_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    v: Json<Value>,
) -> Response {
    object_write(s, h, "providers", Some(id), v).await
}
async fn create_notification_provider(
    State(s): State<AppState>,
    h: HeaderMap,
    v: Json<Value>,
) -> Response {
    object_write(s, h, "notification_providers", None, v).await
}
async fn update_notification_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    v: Json<Value>,
) -> Response {
    object_write(s, h, "notification_providers", Some(id), v).await
}
async fn create_automation(State(s): State<AppState>, h: HeaderMap, v: Json<Value>) -> Response {
    object_write(s, h, "automations", None, v).await
}
async fn update_automation(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    v: Json<Value>,
) -> Response {
    object_write(s, h, "automations", Some(id), v).await
}
async fn object_delete(s: AppState, h: HeaderMap, kind: &str, id: String) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    if ["connections", "providers", "notification_providers"].contains(&kind) {
        let field = match kind {
            "connections" => "connection_id",
            "providers" => "provider_id",
            _ => "notification_provider_id",
        };
        if db::objects(&s.db, "automations").await.is_ok_and(|items| {
            items.iter().any(|a| {
                if kind == "notification_providers" {
                    a["notifications"]
                        .as_array()
                        .is_some_and(|ns| ns.iter().any(|n| n["provider_id"].as_str() == Some(&id)))
                } else {
                    a[field].as_str() == Some(&id)
                        || (kind == "providers"
                            && fallbacks(a).any(|f| f["provider_id"].as_str() == Some(&id)))
                }
            })
        }) {
            return error(StatusCode::CONFLICT, "Object is used by an automation");
        }
    }
    match db::delete_object(&s.db, kind, &id).await {
        Ok(true) => (StatusCode::NO_CONTENT, ()).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "Object not found"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn delete_connection(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    object_delete(s, h, "connections", id).await
}
async fn delete_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    object_delete(s, h, "providers", id).await
}
async fn delete_notification_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    object_delete(s, h, "notification_providers", id).await
}
async fn delete_automation(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    object_delete(s, h, "automations", id).await
}

pub(crate) async fn run_queue(
    s: AppState,
    automation_id: String,
    trigger: Value,
) -> anyhow::Result<Value> {
    let automation = db::object(&s.db, "automations", &automation_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("automation not found"))?;
    if automation["enabled"] != true {
        return Err(anyhow::anyhow!("automation is disabled"));
    }
    let kind = trigger["kind"].as_str().unwrap_or("");
    let repo = trigger["repository"].as_str().unwrap_or("");
    if !automation["repositories"]
        .as_array()
        .is_some_and(|rs| rs.iter().any(|r| r.as_str() == Some(repo)))
    {
        anyhow::bail!("repository is outside this automation's configured repositories");
    }
    let action = automation["action"].as_str().unwrap_or("");
    if !["pull_request", "issue", "repository"].contains(&kind)
        || (action == "solve_issue" && kind != "issue")
        || (action == "fix_pr" && kind != "pull_request")
        || (kind != "repository" && trigger["number"].as_u64().is_none_or(|n| n == 0))
    {
        anyhow::bail!("run target is incompatible with the automation action");
    }
    if db::object(
        &s.db,
        "connections",
        automation["connection_id"].as_str().unwrap_or(""),
    )
    .await?
    .is_none()
        || db::object(
            &s.db,
            "providers",
            automation["provider_id"].as_str().unwrap_or(""),
        )
        .await?
        .is_none()
    {
        return Err(anyhow::anyhow!("automation configuration is incomplete"));
    }
    let id = if let Some(slot) = trigger["scheduled_at"].as_str() {
        use sha2::Digest;
        let identity = format!("{automation_id}|{repo}|{kind}|{}|{slot}", trigger["number"]);
        format!(
            "schedule-{}",
            &hex::encode(Sha256::digest(identity.as_bytes()))[..32]
        )
    } else if let Some(delivery) = trigger["delivery_identity"].as_str() {
        use sha2::Digest;
        let identity = format!("{automation_id}|{delivery}");
        format!(
            "webhook-{}",
            hex::encode(Sha256::digest(identity.as_bytes()))
        )
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let now = chrono::Utc::now().to_rfc3339();
    let run = json!({"id":id,"automation_id":automation_id,"automation_name":automation["name"],"automation_version":automation["updated_at"],"connection_id":automation["connection_id"],"status":"queued","trigger":trigger,"created_at":now,"started_at":null,"finished_at":null,"error":null,"output":null});
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO runs(id,automation_id,body,created_at,status) SELECT ?,?,?,?,? WHERE (SELECT COUNT(*) FROM runs WHERE status='queued') < 1000",
    )
    .bind(&id)
    .bind(&automation_id)
    .bind(run.to_string())
    .bind(&now)
    .bind("queued")
    .execute(&s.db)
    .await?;
    if inserted.rows_affected() == 0 {
        let saved: Option<String> = sqlx::query_scalar("SELECT body FROM runs WHERE id=?")
            .bind(&id)
            .fetch_optional(&s.db)
            .await?;
        return Ok(serde_json::from_str(&saved.ok_or_else(|| {
            anyhow::anyhow!("Run queue is full; retry later")
        })?)?);
    }
    Ok(run)
}
async fn persist_run(s: &AppState, v: &Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE runs SET body=?,status=? WHERE id=?")
        .bind(v.to_string())
        .bind(v["status"].as_str().unwrap_or("queued"))
        .bind(v["id"].as_str().unwrap_or(""))
        .execute(&s.db)
        .await?;
    Ok(())
}
pub fn start_worker(state: AppState) {
    tokio::spawn(async move {
        if let Err(e) = recover_runs(&state).await {
            tracing::error!("run recovery failed: {e}")
        }
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            loop {
                match claim_run(&state).await {
                    Ok(Some(job)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = job.execute(&state).await {
                                tracing::error!("worker error: {e}");
                            }
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::error!("worker error: {e}");
                        break;
                    }
                }
            }
        }
    });
}
async fn recover_runs(s: &AppState) -> anyhow::Result<()> {
    let rows = sqlx::query("SELECT id,body FROM runs WHERE status='running'")
        .fetch_all(&s.db)
        .await?;
    for row in rows {
        let mut run: Value = serde_json::from_str(&row.get::<String, _>("body"))?;
        run["status"] = json!("failed");
        run["finished_at"] = json!(chrono::Utc::now().to_rfc3339());
        run["error"] = json!("Process restarted before run completed");
        persist_run(s, &run).await?;
    }
    Ok(())
}
/// Releases what a run occupies, even if its task panics.
struct SlotGuard {
    running: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, RunSlot>>>,
    id: String,
}
impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

struct Job {
    run: Value,
    limits: RateLimits,
    cancel: tokio::sync::watch::Receiver<bool>,
    slot: SlotGuard,
}

/// What the run would occupy, or None while a configured limit leaves no room.
async fn free_slot(
    s: &AppState,
    limits: &RateLimits,
    run: &Value,
) -> anyhow::Result<Option<RunSlot>> {
    let automation = db::object(
        &s.db,
        "automations",
        run["automation_id"].as_str().unwrap_or(""),
    )
    .await?
    .unwrap_or_default();
    let mut providers: Vec<String> = std::iter::once(&automation)
        .chain(fallbacks(&automation))
        .filter_map(|m| m["provider_id"].as_str().map(str::to_owned))
        .collect();
    providers.dedup();
    // Runs that publish code to the same repository stay one at a time.
    let writes_to = matches!(
        automation["action"].as_str(),
        Some("fix_pr" | "solve_issue")
    )
    .then(|| format!("{}|{}", run["connection_id"], run["trigger"]["repository"]));
    let running = s
        .running
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if writes_to.is_some() && running.values().any(|r| r.writes_to == writes_to) {
        return Ok(None);
    }
    for id in &providers {
        let max = limits.provider(id).max_concurrent_runs as usize;
        let busy = running
            .values()
            .filter(|r| r.providers.contains(id))
            .count();
        if max > 0 && busy >= max {
            return Ok(None);
        }
    }
    if let Some(primary) = providers.first() {
        let rpm = limits.provider(primary).requests_per_minute;
        if !s.throttle.has_slot(&format!("p:{primary}"), rpm) {
            return Ok(None);
        }
    }
    Ok(Some(RunSlot {
        providers,
        writes_to,
    }))
}

/// Marks the oldest run that fits the limits as running. Only the worker calls
/// this, so two claims never race.
async fn claim_run(s: &AppState) -> anyhow::Result<Option<Job>> {
    let update_guard = s.update_lock.lock().await;
    if *s.restart.borrow() {
        return Ok(None);
    }
    let limits = RateLimits::load(&s.db).await?;
    let busy = s
        .running
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();
    if busy >= limits.max_concurrent_runs as usize {
        return Ok(None);
    }
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT body FROM runs WHERE status='queued' ORDER BY created_at",
    )
    .fetch_all(&s.db)
    .await?;
    for body in rows {
        let mut run: Value = serde_json::from_str(&body)?;
        let waiting = run["not_before"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .is_some_and(|t| t > chrono::Utc::now());
        if waiting {
            continue;
        }
        let Some(slot) = free_slot(s, &limits, &run).await? else {
            continue;
        };
        let id = run["id"].as_str().unwrap_or("").to_owned();
        run["status"] = json!("running");
        run["started_at"] = json!(chrono::Utc::now().to_rfc3339());
        if let Some(fields) = run.as_object_mut() {
            fields.remove("not_before");
        }
        let update =
            sqlx::query("UPDATE runs SET status='running',body=? WHERE id=? AND status='queued'")
                .bind(run.to_string())
                .bind(&id)
                .execute(&s.db)
                .await?;
        // Cancelled since it was read.
        if update.rows_affected() == 0 {
            continue;
        }
        s.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.clone(), slot);
        let (cancel_tx, cancel) = tokio::sync::watch::channel(false);
        s.cancellations.lock().await.insert(id.clone(), cancel_tx);
        drop(update_guard);
        return Ok(Some(Job {
            run,
            limits,
            cancel,
            slot: SlotGuard {
                running: s.running.clone(),
                id,
            },
        }));
    }
    Ok(None)
}

impl Job {
    async fn execute(self, s: &AppState) -> anyhow::Result<()> {
        let Job {
            mut run,
            limits,
            mut cancel,
            slot,
        } = self;
        // Spend and delays from before the run was queued again still count.
        let earlier = &run["usage"];
        let usage = std::sync::Arc::new(std::sync::Mutex::new(crate::providers::TokenUsage {
            input: earlier["input_tokens"].as_u64(),
            output: earlier["output_tokens"].as_u64(),
            reported: earlier.is_object(),
        }));
        let requeues = run["rate_limit_requeues"].as_u64().unwrap_or(0) as u32;
        let control = std::sync::Arc::new(RunControl::new(
            limits,
            s.throttle.clone(),
            Duration::from_secs(600),
            requeues,
        ));
        let result = execute_run(s, &run, &mut cancel, &usage, &control).await;
        let reported = *usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (key, mut lines) in [
            ("model_attempts", control.attempts()),
            ("invalid_responses", control.invalid_responses()),
        ] {
            if !lines.is_empty() {
                let mut all: Vec<String> =
                    serde_json::from_value(run[key].take()).unwrap_or_default();
                all.append(&mut lines);
                run[key] = json!(all);
            }
        }
        if control.delayed() > 0 {
            run["delayed_requests"] =
                json!(run["delayed_requests"].as_u64().unwrap_or(0) + control.delayed());
        }
        let requeue = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<Requeue>())
            .map(|r| r.wait);
        if let Some(wait) = requeue {
            run["status"] = json!("queued");
            run["started_at"] = Value::Null;
            run["rate_limit_requeues"] = json!(requeues + 1);
            run["not_before"] =
                json!((chrono::Utc::now() + chrono::Duration::from_std(wait)?).to_rfc3339());
            if reported.reported {
                run["usage"] = reported.json();
            }
        } else {
            match result {
                Ok(output) => finish_run(&mut run, Some(output), None, reported)?,
                Err(e) => {
                    let message = redact_error(s, &run, &e.to_string()).await;
                    finish_run(&mut run, None, Some(message), reported)?;
                }
            }
            run["finished_at"] = json!(chrono::Utc::now().to_rfc3339());
        }
        let id = slot.id.clone();
        // Drop the cancel channel first: once the run reads as queued, a cancel
        // request must take the queued path.
        s.cancellations.lock().await.remove(&id);
        // Free the slot before the run can be claimed again, or releasing it
        // later would free the new claim's slot.
        drop(slot);
        persist_run(s, &run).await?;
        Ok(())
    }
}

#[cfg(test)]
async fn process_queued(s: &AppState) -> anyhow::Result<bool> {
    match claim_run(s).await? {
        Some(job) => job.execute(s).await.map(|()| true),
        None => Ok(false),
    }
}
async fn execute_run(
    s: &AppState,
    run: &Value,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    usage: &std::sync::Arc<std::sync::Mutex<crate::providers::TokenUsage>>,
    control: &std::sync::Arc<RunControl>,
) -> anyhow::Result<crate::types::RunOutput> {
    let mut automation = db::object(
        &s.db,
        "automations",
        run["automation_id"].as_str().unwrap_or(""),
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("automation not found"))?;
    if automation["enabled"] != true {
        anyhow::bail!("automation was paused before execution")
    }
    if !run["automation_version"].is_null() && run["automation_version"] != automation["updated_at"]
    {
        anyhow::bail!(
            "automation changed after this run was queued; retry to use the new configuration"
        )
    }
    s.reveal("automations", &mut automation)?;
    resolve_notification_providers(s, &mut automation).await?;
    let mut conn = db::object(
        &s.db,
        "connections",
        automation["connection_id"].as_str().unwrap_or(""),
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("connection not found"))?;
    s.reveal("connections", &mut conn)?;
    let mut provider = db::object(
        &s.db,
        "providers",
        automation["provider_id"].as_str().unwrap_or(""),
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("provider not found"))?;
    s.reveal("providers", &mut provider)?;
    let mut fallback_models = Vec::new();
    for fallback in fallbacks(&automation) {
        let mut provider = db::object(
            &s.db,
            "providers",
            fallback["provider_id"].as_str().unwrap_or(""),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("fallback provider not found"))?;
        s.reveal("providers", &mut provider)?;
        fallback_models.push(crate::types::Fallback {
            provider,
            model: fallback["model"]
                .as_str()
                .filter(|m| !m.is_empty())
                .map(str::to_owned),
        });
    }
    let timeout = automation["limits"]["timeout_seconds"]
        .as_u64()
        .unwrap_or(600)
        .clamp(1, 3600);
    let trigger = run["trigger"].clone();
    let context = crate::types::EngineContext {
        run_id: run["id"].as_str().unwrap_or("").to_owned(),
        automation,
        connection: conn,
        provider,
        trigger,
        fallbacks: fallback_models,
        control: control.clone(),
        client: s.client.clone(),
        usage: usage.clone(),
        organization_restriction: s.license.organization_repository_restriction(),
    };
    control.start(Duration::from_secs(timeout));
    let future = crate::engine::execute(context);
    tokio::pin!(future);
    loop {
        // Waiting for our own request limit moves the deadline, so re-read it.
        let deadline = control.deadline();
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                if tokio::time::Instant::now() >= control.deadline() {
                    anyhow::bail!("Run timed out after {timeout} seconds");
                }
            }
            _ = cancel_rx.changed() => anyhow::bail!("Run cancelled"),
            result = &mut future => return result,
        }
    }
}
async fn resolve_notification_providers(
    s: &AppState,
    automation: &mut Value,
) -> anyhow::Result<()> {
    let Some(notifications) = automation["notifications"].as_array_mut() else {
        return Ok(());
    };
    for notification in notifications {
        let Some(id) = notification["provider_id"].as_str().map(str::to_owned) else {
            continue;
        };
        let mut provider = db::object(&s.db, "notification_providers", &id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("notification provider not found"))?;
        s.reveal("notification_providers", &mut provider)?;
        anyhow::ensure!(
            provider["kind"] == notification["kind"],
            "notification provider type does not match automation"
        );
        notification["url"] = provider["url"].clone();
    }
    Ok(())
}
async fn redact_error(s: &AppState, run: &Value, error: &str) -> String {
    let mut secrets = vec![];
    if let Ok(Some(mut a)) = db::object(
        &s.db,
        "automations",
        run["automation_id"].as_str().unwrap_or(""),
    )
    .await
    {
        let _ = s.reveal("automations", &mut a);
        let _ = resolve_notification_providers(s, &mut a).await;
        for n in a["notifications"].as_array().into_iter().flatten() {
            if let Some(x) = n["url"].as_str() {
                if !x.is_empty() {
                    secrets.push(x.to_owned())
                }
            }
        }
        if let Ok(Some(mut c)) = db::object(
            &s.db,
            "connections",
            a["connection_id"].as_str().unwrap_or(""),
        )
        .await
        {
            let _ = s.reveal("connections", &mut c);
            for key in ["token", "webhook_secret"] {
                if let Some(x) = c[key].as_str() {
                    if !x.is_empty() {
                        secrets.push(x.to_owned())
                    }
                }
                if let Some(x) = c["base_url"].as_str() {
                    if !x.is_empty() {
                        secrets.push(x.to_owned())
                    }
                }
            }
        }
        for id in std::iter::once(&a)
            .chain(fallbacks(&a))
            .filter_map(|model| model["provider_id"].as_str())
        {
            if let Ok(Some(mut p)) = db::object(&s.db, "providers", id).await {
                let _ = s.reveal("providers", &mut p);
                for key in ["api_key", "base_url"] {
                    if let Some(x) = p[key].as_str() {
                        if !x.is_empty() {
                            secrets.push(x.to_owned())
                        }
                    }
                }
            }
        }
    }
    let mut out = error.to_owned();
    for secret in secrets {
        out = out.replace(&secret, "[redacted]")
    }
    out.chars().take(2000).collect()
}
async fn run_automation(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    Json(trigger): Json<Value>,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    if !["pull_request", "issue", "repository"].contains(&trigger["kind"].as_str().unwrap_or("")) {
        return error(StatusCode::BAD_REQUEST, "Invalid run kind");
    }
    match run_queue(s, id, trigger).await {
        Ok(r) => Json(r).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}
async fn get_run(State(s): State<AppState>, Path(id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    match sqlx::query_scalar::<_, String>("SELECT body FROM runs WHERE id=?")
        .bind(id)
        .fetch_optional(&s.db)
        .await
    {
        Ok(Some(b)) => match serde_json::from_str::<Value>(&b) {
            Ok(v) => Json(v).into_response(),
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        Ok(None) => error(StatusCode::NOT_FOUND, "Run not found"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn list_runs(State(s): State<AppState>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    match sqlx::query_scalar::<_, String>(
        "SELECT body FROM runs ORDER BY created_at DESC LIMIT 200",
    )
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => {
            let vals: Result<Vec<Value>, _> =
                rows.iter().map(|r| serde_json::from_str(r)).collect();
            match vals {
                Ok(v) => Json(v).into_response(),
                Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn dashboard(State(s): State<AppState>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    let autos = db::objects(&s.db, "automations").await.unwrap_or_default();
    let recent: Vec<Value> = match sqlx::query_scalar::<_, String>(
        "SELECT body FROM runs ORDER BY created_at DESC LIMIT 8",
    )
    .fetch_all(&s.db)
    .await
    {
        Ok(x) => x
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect(),
        Err(_) => vec![],
    };
    let all: Vec<Value> = match sqlx::query_scalar::<_, String>("SELECT body FROM runs")
        .fetch_all(&s.db)
        .await
    {
        Ok(x) => x
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect(),
        Err(_) => vec![],
    };
    let mut body = run_metrics(&all, &autos);
    body["automations"] = json!(autos.len());
    body["active_automations"] = json!(autos.iter().filter(|a| a["enabled"] == true).count());
    // First-run guidance is history, not current state: an instance that once
    // had a connection keeps the banner away even after deleting it.
    body["connection_configured"] = json!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='connections') OR EXISTS(SELECT 1 FROM app_settings WHERE key='onboarding.connection_configured')",
        )
        .fetch_one(&s.db)
        .await
        .unwrap_or(false)
    );
    body["recent_runs"] = json!(recent);
    Json(body).into_response()
}

#[derive(serde::Deserialize)]
struct RewindQuery {
    year: Option<i32>,
    timezone: Option<String>,
}

async fn rewind(
    State(s): State<AppState>,
    h: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<RewindQuery>,
) -> Response {
    use chrono::Datelike;
    if let Err(r) = guard(&s, &h, false).await {
        return r;
    }
    let zone: chrono_tz::Tz = match query.timezone.as_deref().unwrap_or("UTC").parse() {
        Ok(zone) => zone,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Unknown timezone"),
    };
    let year = query
        .year
        .unwrap_or_else(|| chrono::Utc::now().with_timezone(&zone).year());
    let runs: Vec<Value> = match sqlx::query_scalar::<_, String>("SELECT body FROM runs")
        .fetch_all(&s.db)
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect(),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    Json(crate::rewind::summarize(
        &runs,
        year,
        zone,
        run_moment,
        pull_request_key,
        run_tokens,
    ))
    .into_response()
}

/// The status the queue writes when a run finishes cleanly. Metrics and the
/// queue share this constant so the overview can never drift from it again.
const RUN_SUCCEEDED: &str = "succeeded";

/// Records how a run ended. The queue writes this shape and `run_metrics` reads
/// it, so the status strings and the token fields cannot drift apart again.
fn finish_run(
    run: &mut Value,
    output: Option<crate::types::RunOutput>,
    failure: Option<String>,
    usage: crate::providers::TokenUsage,
) -> anyhow::Result<()> {
    match output {
        Some(output) => {
            run["status"] = json!(RUN_SUCCEEDED);
            run["output"] = serde_json::to_value(output)?;
        }
        None => {
            let message = failure.unwrap_or_else(|| "unknown failure".to_owned());
            run["status"] = json!(if message == "Run cancelled" {
                "cancelled"
            } else {
                "failed"
            });
            run["error"] = json!(message);
            if usage.reported {
                // A run that died after a provider answered still spent tokens.
                run["usage"] = usage.json();
            }
        }
    }
    Ok(())
}
const CHART_DAYS: i64 = 7;

/// One day of the activity chart.
#[derive(Default)]
struct DayMetrics {
    completed: i64,
    failed: i64,
    findings: i64,
    tokens: u64,
    /// Runs in that day whose provider actually reported a token count. Without
    /// it, a week of zero measured spend is indistinguishable from a week where
    /// nothing was spent.
    measured: i64,
}

/// When a run's work belongs on the timeline: the moment it ended, falling back
/// to the moment it was queued.
fn run_moment(run: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    ["finished_at", "created_at"]
        .iter()
        .filter_map(|key| run[key].as_str())
        .filter_map(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc))
        .next()
}

/// Tokens a run reported, in its output or on the run body when it failed after
/// the provider had already answered. `None` means the provider never reported
/// usage, which is not the same as spending nothing.
fn run_tokens(run: &Value) -> Option<(u64, u64)> {
    let pick = |key: &str| {
        run["output"]["usage"][key]
            .as_u64()
            .or_else(|| run["usage"][key].as_u64())
    };
    let input = pick("input_tokens");
    let output = pick("output_tokens");
    if input.is_none() && output.is_none() {
        return None;
    }
    Some((input.unwrap_or(0), output.unwrap_or(0)))
}

/// Pull request identity for a run. The code host comes from the connection the
/// run was queued for, so the same `owner/repo#7` on two hosts is two reviews
/// while a webhook run and a scheduled run of the same pull request are one.
fn pull_request_key(run: &Value) -> Option<String> {
    if run["trigger"]["kind"].as_str() != Some("pull_request") {
        return None;
    }
    let number = run["trigger"]["number"].as_u64()?;
    // Older runs only carried the connection inside the webhook delivery id.
    let host = run["connection_id"]
        .as_str()
        .or_else(|| {
            run["trigger"]["delivery_identity"]
                .as_str()
                .and_then(|identity| identity.split('|').next())
        })
        .unwrap_or("");
    Some(format!(
        "{}:{}#{}",
        host,
        run["trigger"]["repository"].as_str().unwrap_or(""),
        number
    ))
}

/// Everything the overview shows, counted from the runs the instance already
/// has, so the page reflects real work instead of static placeholders.
fn run_metrics(runs: &[Value], automations: &[Value]) -> Value {
    let window_start = chrono::Utc::now().date_naive() - chrono::Duration::days(CHART_DAYS - 1);
    let mut days: std::collections::BTreeMap<chrono::NaiveDate, DayMetrics> = (0..CHART_DAYS)
        .map(|offset| {
            (
                window_start + chrono::Duration::days(offset),
                DayMetrics::default(),
            )
        })
        .collect();
    let configured: HashSet<&str> = automations
        .iter()
        .filter_map(|automation| automation["id"].as_str())
        .collect();
    let mut completed = 0i64;
    let mut failed = 0i64;
    let mut findings = 0i64;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut runs_with_usage = 0usize;
    // Runs that ended: succeeded, failed or cancelled. A queued or still-running
    // run can never report usage, so it belongs on neither side of "measured in
    // N of M runs". A failed run is counted whether or not the provider was
    // reached, which the stored run does not say; that only ever makes the
    // measured share read lower, never higher.
    let mut ended_runs = 0usize;
    let mut severities: std::collections::BTreeMap<String, i64> = Default::default();
    let mut used_automations: HashSet<String> = Default::default();
    let mut prs: HashSet<String> = Default::default();
    let mut weekly_prs: HashSet<String> = Default::default();
    for run in runs {
        let status = run["status"].as_str().unwrap_or("");
        // A run that is over. A cancelled one may already have paid for its
        // provider call, so it belongs with the runs that can show spend; one
        // still queued or running has nothing to measure yet.
        let ended = status == RUN_SUCCEEDED || status == "failed" || status == "cancelled";
        if ended {
            ended_runs += 1;
        }
        if status == RUN_SUCCEEDED {
            completed += 1;
        } else if status == "failed" {
            failed += 1;
        }
        // An automation counts as used once it really started a run, and only
        // while it still exists, so "used" can never exceed the automation count.
        if let Some(id) = run["automation_id"].as_str() {
            if !run["started_at"].is_null() && configured.contains(id) {
                used_automations.insert(id.to_owned());
            }
        }
        let moment = run_moment(run);
        let day = moment.map(|value| value.date_naive());
        if status == RUN_SUCCEEDED {
            if let Some(key) = pull_request_key(run) {
                prs.insert(key.clone());
                if day.is_some_and(|value| value >= window_start) {
                    weekly_prs.insert(key);
                }
            }
        }
        // Findings belong to runs that finished: the card says "from N completed
        // runs", so a partial run's leftovers must not inflate the total.
        let found = if status == RUN_SUCCEEDED {
            run["output"]["findings"]
                .as_array()
                .map_or(0, |list| list.len())
        } else {
            0
        };
        findings += found as i64;
        if let Some(bucket) = day.and_then(|value| days.get_mut(&value)) {
            // Severity breakdown follows the chart window, so the row under the
            // week's chart never reads as if it were the week's own totals. It
            // counts the same runs the findings figure counts, so the chips sum
            // to the number above them.
            if status == RUN_SUCCEEDED {
                for finding in run["output"]["findings"].as_array().into_iter().flatten() {
                    *severities
                        .entry(finding["severity"].as_str().unwrap_or("info").to_owned())
                        .or_default() += 1;
                }
            }
            if status == RUN_SUCCEEDED {
                bucket.completed += 1;
            } else if status == "failed" {
                bucket.failed += 1;
            }
            bucket.findings += found as i64;
            if ended {
                if let Some((input, output)) = run_tokens(run) {
                    bucket.tokens = bucket.tokens.saturating_add(input + output);
                    bucket.measured += 1;
                }
            }
        }
        if ended {
            if let Some((input, output)) = run_tokens(run) {
                runs_with_usage += 1;
                input_tokens = input_tokens.saturating_add(input);
                output_tokens = output_tokens.saturating_add(output);
            }
        }
    }
    let weekly: Vec<Value> = days
        .iter()
        .map(|(day, metrics)| {
            json!({
                "date": day.format("%Y-%m-%d").to_string(),
                "completed": metrics.completed,
                "failed": metrics.failed,
                "findings": metrics.findings,
                "tokens": metrics.tokens,
                "measured": metrics.measured,
            })
        })
        .collect();
    let weekly_totals = weekly.iter().fold(
        json!({"completed": 0, "failed": 0, "findings": 0, "tokens": 0, "runs_with_usage": 0}),
        |mut acc, day| {
            for key in ["completed", "failed", "findings", "tokens"] {
                acc[key] = json!(acc[key].as_i64().unwrap_or(0) + day[key].as_i64().unwrap_or(0));
            }
            acc["runs_with_usage"] = json!(
                acc["runs_with_usage"].as_i64().unwrap_or(0)
                    + day["measured"].as_i64().unwrap_or(0)
            );
            acc
        },
    );
    json!({
        "runs": runs.len(),
        "completed_runs": completed,
        "failed_runs": failed,
        "automations_used": used_automations.len(),
        "findings": findings,
        "prs_analyzed": prs.len(),
        "prs_last_7d": weekly_prs.len(),
        "tokens": {
            "input": input_tokens,
            "output": output_tokens,
            "total": input_tokens + output_tokens,
            "runs_with_usage": runs_with_usage,
            "ended_runs": ended_runs,
        },
        "weekly_severities": severities,
        "weekly": weekly,
        "weekly_totals": weekly_totals,
    })
}

async fn cancel_run(State(s): State<AppState>, Path(id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let map = s.cancellations.lock().await;
    if let Some(tx) = map.get(&id) {
        let _ = tx.send(true);
        return Json(json!({"ok":true})).into_response();
    }
    drop(map);
    let row = match sqlx::query("SELECT body FROM runs WHERE id=? AND status='queued'")
        .bind(&id)
        .fetch_optional(&s.db)
        .await
    {
        Ok(x) => x,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(row) = row else {
        return error(StatusCode::CONFLICT, "Run is not queued or running");
    };
    let mut run: Value = match serde_json::from_str(&row.get::<String, _>("body")) {
        Ok(x) => x,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    run["status"] = json!("cancelled");
    run["finished_at"] = json!(chrono::Utc::now().to_rfc3339());
    run["error"] = json!("Cancelled before execution");
    match persist_run(&s, &run).await {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
async fn retry_run(State(s): State<AppState>, Path(id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    match sqlx::query_scalar::<_, String>("SELECT body FROM runs WHERE id=?")
        .bind(id)
        .fetch_optional(&s.db)
        .await
    {
        Ok(Some(b)) => match serde_json::from_str::<Value>(&b) {
            Ok(mut v) => {
                if matches!(v["status"].as_str(), Some("queued" | "running")) {
                    return error(
                        StatusCode::CONFLICT,
                        "Wait for the current run to finish before retrying",
                    );
                }
                if let Some(trigger) = v["trigger"].as_object_mut() {
                    trigger.remove("scheduled_at");
                    trigger.insert("source".into(), json!("retry"));
                }
                match run_queue(
                    s,
                    v["automation_id"].as_str().unwrap_or("").to_owned(),
                    v["trigger"].clone(),
                )
                .await
                {
                    Ok(r) => Json(r).into_response(),
                    Err(e) => error(StatusCode::BAD_REQUEST, e),
                }
            }
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        Ok(None) => error(StatusCode::NOT_FOUND, "Run not found"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct Preview {
    cron: String,
    timezone: String,
}
async fn schedule_preview(
    State(s): State<AppState>,
    h: HeaderMap,
    Json(p): Json<Preview>,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let normalized = match normalize_cron(&p.cron) {
        Ok(x) => x,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid cron expression"),
    };
    let schedule = match cron::Schedule::from_str(&normalized) {
        Ok(x) => x,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid cron expression"),
    };
    let tz = match p.timezone.parse::<chrono_tz::Tz>() {
        Ok(x) => x,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid timezone"),
    };
    let now = chrono::Utc::now().with_timezone(&tz);
    let next: Vec<String> = schedule
        .after(&now)
        .take(5)
        .map(|d| d.with_timezone(&chrono::Utc).to_rfc3339())
        .collect();
    Json(json!({"next":next})).into_response()
}

async fn test_connection(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let mut c = match db::object(&s.db, "connections", &id).await {
        Ok(Some(x)) => x,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Connection not found"),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Err(e) = s.reveal("connections", &mut c) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match crate::scm::test_connection(&c, &s.client).await {
        Ok(m) => Json(json!({"ok":true,"message":m})).into_response(),
        Err(e) => Json(json!({"ok":false,"message":e.to_string()})).into_response(),
    }
}
async fn test_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let mut p = match db::object(&s.db, "providers", &id).await {
        Ok(Some(x)) => x,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Provider not found"),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Err(e) = s.reveal("providers", &mut p) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let limits = match RateLimits::load(&s.db).await {
        Ok(limits) => limits,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let rpm = limits.provider(&id).requests_per_minute;
    if let Some(refused) = over_limit(&s, &format!("p:{id}"), rpm).await {
        return refused;
    }
    match crate::providers::test_provider(&p, &s.client).await {
        Ok(m) => Json(json!({"ok":true,"message":m})).into_response(),
        Err(e) => Json(json!({"ok":false,"message":e.to_string()})).into_response(),
    }
}
async fn test_notification_provider(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    if let Err(r) = guard(&s, &h, true).await {
        return r;
    }
    let mut p = match db::object(&s.db, "notification_providers", &id).await {
        Ok(Some(x)) => x,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Notification provider not found"),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Err(e) = s.reveal("notification_providers", &mut p) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let limits = match RateLimits::load(&s.db).await {
        Ok(limits) => limits,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Some(refused) = over_limit(&s, &format!("n:{id}"), limits.notification_rpm(&id)).await {
        return refused;
    }
    match crate::notifications::send(
        &p,
        "Diffrook test notification. This channel is configured correctly.",
        &s.client,
    )
    .await
    {
        Ok(()) => Json(json!({"ok":true,"message":"Test notification sent"})).into_response(),
        Err(e) => Json(json!({"ok":false,"message":e.to_string()})).into_response(),
    }
}

async fn webhook(
    State(s): State<AppState>,
    Path(connection_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let mut c = match db::object(&s.db, "connections", &connection_id).await {
        Ok(Some(x)) => x,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Connection not found"),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let Some(kind) = c["kind"].as_str().and_then(crate::scm::Kind::parse) else {
        return error(StatusCode::BAD_REQUEST, "Unsupported connection kind");
    };
    let Some(d) = crate::webhooks::delivery(kind, &headers) else {
        return error(
            StatusCode::UNAUTHORIZED,
            "Missing signature or delivery headers",
        );
    };
    let (delivery, event) = (d.id, d.event);
    if let Err(e) = s.reveal("connections", &mut c) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let secret = c["webhook_secret"].as_str().unwrap_or("");
    if secret.is_empty() {
        return error(StatusCode::UNAUTHORIZED, "Webhook secret is not configured");
    }
    if !crate::webhooks::verify(kind, d.signature, &body, secret) {
        return error(StatusCode::UNAUTHORIZED, "Invalid webhook signature");
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(x) => x,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid JSON body"),
    };
    let received = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM webhook_deliveries WHERE connection_id=? AND delivery_id=?",
    )
    .bind(&connection_id)
    .bind(delivery)
    .fetch_one(&s.db)
    .await;
    match received {
        Ok(1) => return Json(json!({"ok":true,"duplicate":true,"queued":0})).into_response(),
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
        _ => (),
    }
    let Some(ev) = crate::webhooks::parse(kind, event, &payload) else {
        return Json(json!({"ok":true,"queued":0})).into_response();
    };
    let (action, repo, actor) = (ev.action, ev.repo.as_str(), ev.actor.as_str());
    let bot = c["bot_username"].as_str().unwrap_or("");
    if !bot.is_empty() && actor.eq_ignore_ascii_case(bot) {
        return Json(json!({"ok":true,"queued":0,"ignored":"bot event"})).into_response();
    }
    let autos = match db::objects(&s.db, "automations").await {
        Ok(x) => x,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut queued = 0;
    for a in autos {
        if a["enabled"] != true
            || a["connection_id"].as_str() != Some(&connection_id)
            || !a["repositories"]
                .as_array()
                .is_some_and(|rs| rs.iter().any(|r| r.as_str() == Some(repo)))
        {
            continue;
        }
        let events = a["trigger"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !events.iter().any(|e| e.as_str() == Some(action)) {
            continue;
        }
        if (a["action"] == "solve_issue" && ev.kind != "issue")
            || (a["action"] == "fix_pr" && ev.kind != "pull_request")
        {
            continue;
        }
        if action == "issue_comment.command"
            && !matches_command(
                &ev.command,
                a["trigger"]["command"].as_str().unwrap_or("/diffrook"),
            )
        {
            continue;
        }
        let filters = &a["filters"];
        if filters["ignore_drafts"] == true && ev.draft {
            continue;
        }
        let allowed = filters["allowed_actors"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let auth_actor = actor;
        if !allowed.is_empty()
            && !allowed.iter().any(|x| {
                x.as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(auth_actor))
            })
        {
            continue;
        }
        if action == "issue_comment.command" && allowed.is_empty() && !ev.trusted_commenter {
            continue;
        }
        if auth_actor.is_empty()
            || auth_actor.eq_ignore_ascii_case(c["bot_username"].as_str().unwrap_or(""))
        {
            continue;
        }
        let configured_labels = filters["labels"].as_array().cloned().unwrap_or_default();
        if !configured_labels.is_empty()
            && !ev.labels.iter().any(|l| {
                configured_labels
                    .iter()
                    .any(|f| f.as_str().is_some_and(|x| x.eq_ignore_ascii_case(l)))
            })
        {
            continue;
        }
        let id = a["id"].as_str().unwrap_or("").to_owned();
        let tr = json!({"kind":ev.kind,"repository":repo,"number":ev.number,"branch":ev.branch,"event":event,"actor":actor,"payload":payload,"delivery_identity":format!("{connection_id}|{delivery}")});
        match run_queue(s.clone(), id, tr).await {
            Ok(_) => queued += 1,
            Err(_) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Webhook could not be queued; retry this delivery",
                )
            }
        }
    }
    // Mark complete only after all matching jobs are durable. Stable run IDs make
    // retries safe even if an earlier attempt queued only some of the automations.
    if let Err(e) = sqlx::query("INSERT OR IGNORE INTO webhook_deliveries(connection_id,delivery_id,created_at) VALUES(?,?,?)").bind(&connection_id).bind(delivery).bind(chrono::Utc::now().to_rfc3339()).execute(&s.db).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    Json(json!({"ok":true,"queued":queued})).into_response()
}
fn matches_command(body: &str, command: &str) -> bool {
    let line = body.trim_start();
    line.get(..command.len())
        .is_some_and(|x| x.eq_ignore_ascii_case(command))
        && line[command.len()..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}
#[cfg(test)]
mod fallback_tests;
#[cfg(test)]
mod limit_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, TimeZone, Timelike};
    #[tokio::test]
    async fn update_restart_prevents_claiming_queued_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(dir.path()).await.unwrap();
        let update_guard = state.update_lock.lock().await;
        let worker_state = state.clone();
        let worker = tokio::spawn(async move { process_queued(&worker_state).await });
        state.restart.send_replace(true);
        drop(update_guard);
        assert!(!worker.await.unwrap().unwrap());
    }
    #[test]
    fn five_field_cron_uses_standard_weekday_numbers() {
        let normalized = normalize_cron("0 9 * * 1").unwrap();
        assert_eq!(normalized, "0 0 9 * * MON");
        let schedule = cron::Schedule::from_str(&normalized).unwrap();
        let tz = "Europe/Lisbon".parse::<chrono_tz::Tz>().unwrap();
        let before = tz.with_ymd_and_hms(2025, 1, 5, 10, 0, 0).unwrap();
        let next = schedule.after(&before).next().unwrap();
        assert_eq!(next.weekday(), chrono::Weekday::Mon);
        assert_eq!(next.hour(), 9);
        assert_eq!(normalize_cron("0 9 * * MON").unwrap(), normalized);
        for pattern in ["0 9 * * 1-7", "0 9 * * MON-FRI", "0 9 * * */2"] {
            assert!(cron::Schedule::from_str(&normalize_cron(pattern).unwrap()).is_ok());
        }
    }
    #[test]
    fn comment_command_requires_exact_token_prefix() {
        assert!(matches_command("/diffrook please review", "/diffrook"));
        assert!(!matches_command("/diffrooking please review", "/diffrook"));
        assert!(!matches_command("hello /diffrook", "/diffrook"));
    }
    #[tokio::test]
    async fn interrupted_runs_are_persistently_marked_failed() {
        let dir = tempfile::tempdir().unwrap();
        let s = AppState::new(dir.path()).await.unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let run = json!({"id":"r1","automation_id":"a1","status":"running","created_at":now,"finished_at":null,"error":null});
        sqlx::query("INSERT INTO runs(id,automation_id,body,created_at,status) VALUES('r1','a1',?,?, 'running')").bind(run.to_string()).bind(&now).execute(&s.db).await.unwrap();
        recover_runs(&s).await.unwrap();
        let body: String = sqlx::query_scalar("SELECT body FROM runs WHERE id='r1'")
            .fetch_one(&s.db)
            .await
            .unwrap();
        let recovered: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(recovered["status"], "failed");
        assert_eq!(recovered["error"], "Process restarted before run completed");
    }

    fn metric_run(status: &str, created: String, body: Value) -> Value {
        json!({"status": status, "created_at": created, "finished_at": body["finished_at"], "started_at": body["started_at"], "connection_id": body["connection_id"], "usage": body["usage"], "output": body["output"], "trigger": body["trigger"], "automation_id": body["automation_id"]})
    }

    #[test]
    fn dashboard_metrics_count_the_statuses_the_queue_actually_writes() {
        let now = chrono::Utc::now();
        let today = now.to_rfc3339();
        let long_ago = (now - chrono::Duration::days(40)).to_rfc3339();
        let runs = vec![
            // A webhook review of a pull request.
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today, "finished_at": today, "connection_id":"c1","automation_id":"a1","trigger":{"kind":"pull_request","repository":"acme/api","number":7,"delivery_identity":"c1|d1"},"output":{"findings":[{"severity":"high"},{"severity":"low"}],"usage":{"input_tokens":120,"output_tokens":30}}}),
            ),
            // The same pull request, this time reached by schedule: still one review.
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today, "finished_at": today, "connection_id":"c1","automation_id":"a1","trigger":{"kind":"pull_request","repository":"acme/api","number":7},"output":{"findings":[],"usage":{"input_tokens":80,"output_tokens":20}}}),
            ),
            // A failed run whose provider already answered: its tokens count.
            metric_run(
                "failed",
                today.clone(),
                json!({"started_at": today, "finished_at": today, "connection_id":"c1","automation_id":"a2","trigger":{"kind":"repository"},"usage":{"input_tokens":500,"output_tokens":0},"output":{"findings":[],"usage":{"input_tokens":null,"output_tokens":null}}}),
            ),
            // The same owner/repo#number on another code host is another review.
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today, "finished_at": today, "connection_id":"c2","automation_id":"a1","trigger":{"kind":"pull_request","repository":"acme/api","number":7},"output":{"findings":[{"severity":"medium"}],"usage":{"input_tokens":60,"output_tokens":10}}}),
            ),
            // Older than the chart window, but a real pull request that really
            // spent tokens: it must count overall and not in the week.
            metric_run(
                RUN_SUCCEEDED,
                long_ago.clone(),
                json!({"started_at": long_ago.clone(), "finished_at": long_ago.clone(), "connection_id":"c1","automation_id":"a3","trigger":{"kind":"pull_request","repository":"acme/api","number":9},"output":{"findings":[{"severity":"medium"}],"usage":{"input_tokens":40,"output_tokens":8}}}),
            ),
            // Never started, so its automation is not counted as used.
            metric_run(
                "queued",
                today.clone(),
                json!({"started_at": null, "finished_at": null, "connection_id":"c1","automation_id":"a4","trigger":{"kind":"pull_request","repository":"acme/api","number":11},"output":{}}),
            ),
            // A run of an automation that no longer exists.
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today, "finished_at": today, "connection_id":"c1","automation_id":"deleted","trigger":{"kind":"pull_request","repository":"acme/api","number":10},"output":{"findings":[],"usage":{"input_tokens":5,"output_tokens":5}}}),
            ),
            // A run queued before runs carried a connection id: the host still
            // comes from its webhook delivery identity.
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today, "finished_at": today,"automation_id":"a1","trigger":{"kind":"pull_request","repository":"acme/web","number":3,"delivery_identity":"c3|d9"},"output":{"findings":[{"severity":"info"}],"usage":{"input_tokens":10,"output_tokens":1}}}),
            ),
        ];
        let automations = vec![
            json!({"id":"a1","enabled":true}),
            json!({"id":"a2","enabled":false}),
            json!({"id":"a3","enabled":true}),
            json!({"id":"a4","enabled":true}),
        ];
        let metrics = run_metrics(&runs, &automations);
        assert_eq!(metrics["runs"], 7 + 1);
        assert_eq!(metrics["completed_runs"], 6);
        assert_eq!(metrics["failed_runs"], 1);
        assert_eq!(
            metrics["automations_used"], 3,
            "queued runs and deleted automations do not count as used"
        );
        assert_eq!(metrics["findings"], 5);
        assert_eq!(
            metrics["prs_analyzed"], 5,
            "one per code host and pull request"
        );
        assert_eq!(
            metrics["prs_last_7d"], 4,
            "the review from outside the week is not counted twice"
        );
        assert_eq!(metrics["tokens"]["input"], 815);
        assert_eq!(metrics["tokens"]["output"], 74);
        assert_eq!(metrics["tokens"]["total"], 889);
        assert_eq!(
            metrics["tokens"]["runs_with_usage"], 7,
            "runs without usage metadata are not counted as spending nothing"
        );
        assert_eq!(metrics["weekly_severities"]["high"], 1);
        assert_eq!(metrics["weekly_severities"]["low"], 1);
        assert_eq!(metrics["weekly_severities"]["info"], 1);
        assert_eq!(
            metrics["weekly_severities"]["medium"], 1,
            "the week's breakdown leaves out the finding from outside it"
        );
        let severity_total: i64 = metrics["weekly_severities"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_i64().unwrap_or(0))
            .sum();
        assert_eq!(
            severity_total,
            metrics["weekly_totals"]["findings"].as_i64().unwrap(),
            "the chips under the chart sum to the findings shown beside them"
        );
        let weekly = metrics["weekly"].as_array().unwrap();
        assert_eq!(weekly.len(), 7, "the chart always shows a full week");
        let today_key = now.date_naive().format("%Y-%m-%d").to_string();
        let bucket = weekly.iter().find(|d| d["date"] == today_key).unwrap();
        assert_eq!(bucket["completed"], 5);
        assert_eq!(bucket["failed"], 1);
        assert_eq!(bucket["findings"], 4);
        assert_eq!(
            bucket["tokens"], 841,
            "runs outside the week are not counted"
        );
        assert_eq!(metrics["weekly_totals"]["tokens"], 841);
        assert_eq!(metrics["weekly_totals"]["completed"], 5);
        assert_eq!(
            metrics["weekly_totals"]["runs_with_usage"], 6,
            "the week's token figure stands on the runs that reported usage"
        );
    }

    #[test]
    fn findings_and_the_severity_row_count_the_same_runs() {
        let today = chrono::Utc::now().to_rfc3339();
        let runs = vec![
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{"findings":[{"severity":"high"}]}}),
            ),
            // A review that stopped halfway: its partial findings belong to no
            // completed run, so neither figure may show them.
            metric_run(
                "failed",
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{"findings":[{"severity":"critical"}]}}),
            ),
        ];
        let metrics = run_metrics(&runs, &[json!({"id":"a1","enabled":true})]);
        assert_eq!(metrics["findings"], 1);
        assert_eq!(metrics["weekly_totals"]["findings"], 1);
        assert_eq!(metrics["weekly_severities"]["high"], 1);
        assert!(
            metrics["weekly_severities"].get("critical").is_none(),
            "the chips cannot show a finding the number beside them does not: {}",
            metrics["weekly_severities"]
        );
    }

    #[test]
    fn a_run_that_never_ended_is_neither_spend_nor_a_missed_measurement() {
        let today = chrono::Utc::now().to_rfc3339();
        let runs = vec![
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{"findings":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
            ),
            // Cancelled after the provider answered: the tokens were really spent.
            metric_run(
                "cancelled",
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"usage":{"input_tokens":7,"output_tokens":2},"output":{}}),
            ),
            // Queued work can report nothing, so it must not appear on either
            // side of "measured in N of M runs", nor as spend.
            metric_run(
                "queued",
                today.clone(),
                json!({"started_at": null, "finished_at": null, "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{"usage":{"input_tokens":99,"output_tokens":99}}}),
            ),
        ];
        let metrics = run_metrics(&runs, &[json!({"id":"a1","enabled":true})]);
        assert_eq!(metrics["tokens"]["ended_runs"], 2);
        assert_eq!(metrics["tokens"]["runs_with_usage"], 2);
        assert!(
            metrics["tokens"]["runs_with_usage"].as_u64()
                <= metrics["tokens"]["ended_runs"].as_u64(),
            "the measured count can never exceed the runs it is divided by"
        );
        assert_eq!(
            metrics["tokens"]["total"], 20,
            "a run that never ended is not spend: {}",
            metrics["tokens"]["total"]
        );
        assert_eq!(metrics["weekly_totals"]["runs_with_usage"], 2);
        assert_eq!(metrics["weekly_totals"]["tokens"], 20);
    }

    #[test]
    fn a_week_that_measured_no_usage_cannot_be_read_as_spending_nothing() {
        let today = chrono::Utc::now().to_rfc3339();
        let runs = vec![
            metric_run(
                RUN_SUCCEEDED,
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{"findings":[{"severity":"high"}]}}),
            ),
            metric_run(
                "failed",
                today.clone(),
                json!({"started_at": today.clone(), "finished_at": today.clone(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"repository"},"output":{}}),
            ),
        ];
        let metrics = run_metrics(&runs, &[json!({"id":"a1","enabled":true})]);
        assert_eq!(metrics["weekly_totals"]["completed"], 1);
        assert_eq!(metrics["weekly_totals"]["findings"], 1);
        assert_eq!(metrics["weekly_totals"]["tokens"], 0);
        assert_eq!(
            metrics["weekly_totals"]["runs_with_usage"], 0,
            "a week nobody measured is told apart from a week that spent nothing"
        );
    }

    #[test]
    fn dashboard_metrics_place_a_run_on_the_day_it_finished() {
        let finished = chrono::Utc::now() - chrono::Duration::hours(1);
        let started = finished - chrono::Duration::hours(23);
        let runs = vec![metric_run(
            RUN_SUCCEEDED,
            started.to_rfc3339(),
            json!({"started_at": started.to_rfc3339(), "finished_at": finished.to_rfc3339(), "connection_id":"c1","automation_id":"a1","trigger":{"kind":"pull_request","repository":"acme/api","number":1},"output":{"findings":[],"usage":{"input_tokens":10,"output_tokens":2}}}),
        )];
        let metrics = run_metrics(&runs, &[json!({"id":"a1","enabled":true})]);
        let finished_key = finished.date_naive().format("%Y-%m-%d").to_string();
        let bucket = metrics["weekly"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["date"] == finished_key)
            .unwrap();
        assert_eq!(
            bucket["completed"], 1,
            "the run belongs to its finishing day"
        );
    }

    #[test]
    fn dashboard_metrics_handle_an_empty_instance() {
        let metrics = run_metrics(&[], &[]);
        assert_eq!(metrics["runs"], 0);
        assert_eq!(metrics["prs_analyzed"], 0);
        assert_eq!(metrics["tokens"]["total"], 0);
        assert_eq!(metrics["tokens"]["runs_with_usage"], 0);
        assert_eq!(metrics["weekly"].as_array().unwrap().len(), 7);
        assert!(metrics["weekly"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["completed"] == 0 && d["failed"] == 0));
    }

    #[test]
    fn the_run_the_queue_finishes_is_the_run_the_overview_counts() {
        // Nothing here copies the queue's strings: the run body is built by the
        // same helper the queue uses before `run_metrics` reads it.
        let now = chrono::Utc::now().to_rfc3339();
        let queued = || json!({"id":"r1","automation_id":"a1","connection_id":"c1","created_at":now,"started_at":now,"trigger":{"kind":"pull_request","repository":"acme/api","number":1},"output":null});
        let automations = [json!({"id":"a1","enabled":true})];

        let mut done = queued();
        finish_run(
            &mut done,
            Some(crate::types::RunOutput {
                summary: "Reviewed one file.".into(),
                findings: vec![crate::types::Finding {
                    severity: "high".into(),
                    title: "Double charge".into(),
                    file: "src/pay.py".into(),
                    line: Some(41),
                    explanation: "A retry can charge twice.".into(),
                    suggestion: "Use an idempotency key.".into(),
                }],
                logs: vec![],
                artifacts: json!({}),
                usage: json!({"model":"gpt-5.2","input_chars":1200,"passes":1}),
            }),
            None,
            crate::providers::TokenUsage::default(),
        )
        .unwrap();
        let counted = run_metrics(&[done], &automations);
        assert_eq!(counted["completed_runs"], 1);
        assert_eq!(counted["findings"], 1);
        assert_eq!(counted["prs_analyzed"], 1);
        assert_eq!(counted["automations_used"], 1);

        // A provider that answered before the run failed leaves its spend where
        // the overview can still find it.
        let mut broken = queued();
        finish_run(
            &mut broken,
            None,
            Some("provider exploded".into()),
            crate::providers::TokenUsage {
                input: Some(30),
                output: Some(12),
                reported: true,
            },
        )
        .unwrap();
        let counted = run_metrics(&[broken], &automations);
        assert_eq!(counted["failed_runs"], 1);
        assert_eq!(counted["completed_runs"], 0);
        assert_eq!(counted["tokens"]["total"], 42);

        let mut cancelled = queued();
        finish_run(
            &mut cancelled,
            None,
            Some("Run cancelled".into()),
            Default::default(),
        )
        .unwrap();
        let counted = run_metrics(&[cancelled], &automations);
        assert_eq!(counted["completed_runs"], 0);
        assert_eq!(counted["failed_runs"], 0);
    }
}
