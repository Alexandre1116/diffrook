//! Diffrook Rewind: a yearly recap computed from the runs the instance already stores.

use chrono::{DateTime, Datelike, NaiveDate, Timelike};
use chrono_tz::Tz;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const TOP: usize = 5;

/// Highest counts first; ties resolve by name so the recap is stable.
fn top(counts: &BTreeMap<String, u64>) -> Vec<Value> {
    let mut list: Vec<_> = counts.iter().collect();
    list.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    list.into_iter()
        .take(TOP)
        .map(|(name, count)| json!({"name": name, "count": count}))
        .collect()
}

fn longest_streak(days: &BTreeSet<NaiveDate>) -> u64 {
    let (mut best, mut current, mut previous) = (0, 0, None::<NaiveDate>);
    for day in days {
        current = if previous.and_then(|p| p.succ_opt()) == Some(*day) {
            current + 1
        } else {
            1
        };
        best = best.max(current);
        previous = Some(*day);
    }
    best
}

/// Recap of `year` as seen from `zone`. `moment`, `pr_key` and `tokens` are the
/// overview's own readers, so both pages agree on what a run is worth.
pub fn summarize(
    runs: &[Value],
    year: i32,
    zone: Tz,
    moment: impl Fn(&Value) -> Option<DateTime<chrono::Utc>>,
    pr_key: impl Fn(&Value) -> Option<String>,
    tokens: impl Fn(&Value) -> Option<(u64, u64)>,
) -> Value {
    let mut years = BTreeSet::new();
    let (mut total, mut completed, mut failed, mut findings) = (0u64, 0u64, 0u64, 0u64);
    let (mut spent, mut measured, mut seconds, mut clean) = (0u64, 0u64, 0u64, 0u64);
    let mut prs = HashSet::new();
    let mut repos = BTreeMap::new();
    let mut models = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut severities: BTreeMap<String, u64> = BTreeMap::new();
    let mut days: BTreeMap<NaiveDate, u64> = BTreeMap::new();
    let mut months = [0u64; 12];
    let mut hours = [0u64; 24];

    for run in runs {
        let status = run["status"].as_str().unwrap_or("");
        // Queued and running work has not happened yet.
        if !["succeeded", "failed", "cancelled"].contains(&status) {
            continue;
        }
        let Some(local) = moment(run).map(|m| m.with_timezone(&zone)) else {
            continue;
        };
        years.insert(local.year());
        if local.year() != year {
            continue;
        }
        total += 1;
        if let Some((input, output)) = tokens(run) {
            spent = spent.saturating_add(input.saturating_add(output));
            measured += 1;
        }
        if status == "failed" {
            failed += 1;
        }
        if status != "succeeded" {
            continue;
        }
        completed += 1;
        *days.entry(local.date_naive()).or_default() += 1;
        months[local.month0() as usize] += 1;
        hours[local.hour() as usize] += 1;
        if let Some(key) = pr_key(run) {
            prs.insert(key);
        }
        let repo = run["trigger"]["repository"]
            .as_str()
            .or_else(|| run["output"]["artifacts"]["repository"].as_str());
        if let Some(repo) = repo {
            *repos.entry(repo.to_owned()).or_default() += 1;
        }
        // A run whose passes were answered by different models lists them all.
        if let Some(used) = run["output"]["usage"]["model"].as_str() {
            for model in used.split(", ") {
                *models.entry(model.to_owned()).or_default() += 1;
            }
        }
        let parse = |key: &str| {
            run[key]
                .as_str()
                .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
        };
        if let (Some(start), Some(end)) = (parse("started_at"), parse("finished_at")) {
            seconds += u64::try_from((end - start).num_seconds()).unwrap_or(0);
        }
        let list = run["output"]["findings"].as_array();
        if list.is_none_or(|l| l.is_empty()) {
            clean += 1;
        }
        for finding in list.into_iter().flatten() {
            findings += 1;
            let severity = finding["severity"].as_str().unwrap_or("info");
            *severities.entry(severity.to_lowercase()).or_default() += 1;
            if let Some(file) = finding["file"].as_str().filter(|f| !f.is_empty()) {
                let name = match repo {
                    Some(repo) => format!("{repo}: {file}"),
                    None => file.to_owned(),
                };
                *files.entry(name).or_default() += 1;
            }
        }
    }

    // First of the tied entries wins: the earliest day or hour.
    let busiest = days
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        .map(|(day, count)| json!({"date": day.format("%Y-%m-%d").to_string(), "count": count}));
    let peak_hour = (0..24)
        .filter(|h| hours[*h] > 0)
        .max_by(|a, b| hours[*a].cmp(&hours[*b]).then(b.cmp(a)));

    json!({
        "year": year,
        "years": years.into_iter().rev().collect::<Vec<_>>(),
        "runs": total,
        "completed_runs": completed,
        "failed_runs": failed,
        "prs_reviewed": prs.len(),
        "findings": findings,
        "clean_runs": clean,
        "severities": severities,
        "tokens": spent,
        "measured_runs": measured,
        "run_seconds": seconds,
        "top_repositories": top(&repos),
        "top_models": top(&models),
        "top_files": top(&files),
        "months": months,
        "busiest_day": busiest,
        "peak_hour": peak_hour,
        "hours": hours,
        "active_days": days.len(),
        "longest_streak": longest_streak(&days.keys().copied().collect()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: &str, finished: &str, repo: &str, findings: Value) -> Value {
        json!({"status": status, "started_at": finished, "finished_at": finished,
            "trigger": {"repository": repo},
            "output": {"findings": findings, "usage": {"model": "m1"}}})
    }

    fn recap(runs: &[Value], year: i32, zone: Tz) -> Value {
        summarize(
            runs,
            year,
            zone,
            |r| {
                r["finished_at"]
                    .as_str()
                    .and_then(|v| v.parse::<DateTime<chrono::Utc>>().ok())
            },
            |_| None,
            |_| Some((2, 1)),
        )
    }

    #[test]
    fn counts_only_finished_work_of_the_requested_year() {
        let bug = json!([{"severity": "HIGH", "file": "a.rs"}]);
        let runs = [
            run("succeeded", "2026-03-01T10:00:00Z", "a/b", bug.clone()),
            run("succeeded", "2026-03-02T10:00:00Z", "a/b", json!([])),
            run("succeeded", "2026-03-04T09:00:00Z", "a/c", bug),
            run("failed", "2026-03-05T09:00:00Z", "a/c", json!([])),
            run("queued", "2026-03-06T09:00:00Z", "a/c", json!([])),
            run("succeeded", "2025-03-01T10:00:00Z", "old/repo", json!([])),
        ];
        let r = recap(&runs, 2026, Tz::UTC);
        assert_eq!(r["years"], json!([2026, 2025]));
        assert_eq!(r["runs"], 4);
        assert_eq!(r["completed_runs"], 3);
        assert_eq!(r["failed_runs"], 1);
        assert_eq!(r["findings"], 2);
        assert_eq!(r["clean_runs"], 1);
        assert_eq!(r["severities"]["high"], 2);
        assert_eq!(r["tokens"], 12);
        assert_eq!(r["top_repositories"][0], json!({"name": "a/b", "count": 2}));
        assert_eq!(r["top_files"].as_array().map(Vec::len), Some(2));
        assert_eq!(r["longest_streak"], 2);
        assert_eq!(r["active_days"], 3);
        assert_eq!(r["peak_hour"], 10);
        let hours: Vec<_> = r["hours"].as_array().unwrap().iter().collect();
        assert_eq!(hours.len(), 24);
        assert_eq!((hours[9], hours[10]), (&json!(1), &json!(2)));
        assert_eq!(r["busiest_day"]["date"], "2026-03-01");
    }

    #[test]
    fn a_run_answered_by_two_models_counts_each_one() {
        let mut mixed = run("succeeded", "2026-03-01T10:00:00Z", "a/b", json!([]));
        mixed["output"]["usage"]["model"] = json!("m1, m2");
        let plain = run("succeeded", "2026-03-02T10:00:00Z", "a/b", json!([]));
        let r = recap(&[mixed, plain], 2026, Tz::UTC);
        assert_eq!(
            r["top_models"],
            json!([{"name": "m1", "count": 2}, {"name": "m2", "count": 1}])
        );
    }

    #[test]
    fn year_and_hour_follow_the_viewer_timezone() {
        let runs = [run("succeeded", "2025-12-31T23:30:00Z", "a/b", json!([]))];
        let tokyo = recap(&runs, 2026, Tz::Asia__Tokyo);
        assert_eq!(tokyo["completed_runs"], 1);
        assert_eq!(tokyo["peak_hour"], 8);
        assert_eq!(recap(&runs, 2026, Tz::UTC)["runs"], 0);
    }

    #[test]
    fn an_empty_year_has_no_highlights() {
        let r = recap(&[], 2026, Tz::UTC);
        assert_eq!(r["runs"], 0);
        assert!(r["busiest_day"].is_null() && r["peak_hour"].is_null());
    }
}
