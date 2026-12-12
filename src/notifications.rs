use crate::network::SafeSend;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub async fn send(
    notification: &Value,
    message: &str,
    client: &reqwest::Client,
    rate: &crate::limits::RateControl,
) -> Result<()> {
    let kind = notification
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let url = notification
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("notification is missing url"))?;
    let build = || -> Result<reqwest::RequestBuilder> {
        Ok(match kind {
        "discord" => client.post(url).json(&json!({"content":bounded(message,1900),"allowed_mentions":{"parse":[]}})),
        "slack" => client.post(url).json(&json!({"text":bounded(message,35000)})),
        "teams" => client.post(url).json(&json!({"type":"message","attachments":[{"contentType":"application/vnd.microsoft.card.adaptive","contentUrl":null,"content":{"$schema":"http://adaptivecards.io/schemas/adaptive-card.json","type":"AdaptiveCard","version":"1.2","body":[{"type":"TextBlock","text":"Diffrook review","weight":"Bolder"},{"type":"TextBlock","text":bounded(message,20000),"wrap":true}]}}]})),
        "webhook" => client.post(url).json(&json!({"text":bounded(message,28000)})),
        _ => bail!("unsupported external notification kind: {kind}"),
        })
    };
    let key = format!("notify:{url}");
    let mut attempt = 0u32;
    let response = loop {
        rate.limiter
            .acquire(&key, rate.config.notification_requests_per_minute)
            .await;
        let response = build()?
            .send_safe()
            .await
            .context("sending external notification")?;
        if let Some(pause) = rate.retry_delay(response.status(), response.headers(), attempt) {
            rate.limiter.note_retry(pause);
            tokio::time::sleep(pause).await;
            attempt += 1;
            continue;
        }
        break response;
    };
    if !response.status().is_success() {
        bail!("notification endpoint returned HTTP {}", response.status());
    }
    Ok(())
}

fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1
    }
    format!("{}\n\nOutput was truncated.", &text[..end])
}

pub fn render_findings(summary: &str, findings: &[crate::types::Finding]) -> String {
    let mut out = format!("## Diffrook\n\n{summary}\n");
    if findings.is_empty() {
        out.push_str("\nNo findings.\n");
    }
    for f in findings {
        out.push_str(&format!("\n- **{}: {}**", f.severity, f.title));
        if !f.file.is_empty() {
            if let Some(line) = f.line {
                out.push_str(&format!(" (`{}:{line}`)", f.file));
            } else {
                out.push_str(&format!(" (`{}`)", f.file));
            }
        }
        out.push_str(&format!("\n  {}", f.explanation));
        if !f.suggestion.is_empty() {
            out.push_str(&format!("\n  Suggestion: {}", f.suggestion));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn findings_render_with_paths_and_summary() {
        let text = render_findings(
            "Review complete",
            &[crate::types::Finding {
                severity: "high".into(),
                title: "Null panic".into(),
                file: "src/a.rs".into(),
                line: Some(9),
                explanation: "Value may be absent.".into(),
                suggestion: "Check it first.".into(),
            }],
        );
        assert!(text.contains("src/a.rs:9"));
        assert!(text.contains("Review complete"));
    }

    #[tokio::test]
    async fn a_429_from_a_webhook_is_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            for status in [429, 204] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = socket.read(&mut buf).await;
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reply = format!("HTTP/1.1 {status} X\r\nretry-after: 0\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let mut rate = crate::limits::RateControl::new(
            crate::limits::RateConfig::default(),
            Default::default(),
        );
        rate.backoff_base = std::time::Duration::from_millis(1);
        let notification = json!({"kind":"webhook","url":format!("http://{addr}/hook")});
        crate::network::with_private_mock(async {
            send(&notification, "hi", &reqwest::Client::new(), &rate)
                .await
                .unwrap()
        })
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
