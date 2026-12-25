//! Delivers events to webhook addresses and to open websockets.

use crate::{
    app::App,
    config::{Settings, csv},
    device::Device,
    store::{now, rfc3339},
};
use hmac::{Hmac, KeyInit, Mac};
use rand::Rng;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

/// A message for websocket clients. `event` is set for webhook events, which clients opt in to.
#[derive(Clone)]
pub struct Frame {
    pub device_id: String,
    pub event: Option<String>,
    pub text: String,
}

struct Target {
    url: String,
    secret: String,
    headers: BTreeMap<String, String>,
    insecure: bool,
}

pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    format!("sha256={}", crate::content::hex(&mac.finalize().into_bytes()))
}

fn listed(events: &[String], event: &str) -> bool {
    // A QR code signs in whoever scans it, so it is only sent when asked for by name.
    if events.is_empty() { event != "device.qr" } else { events.iter().any(|e| e.eq_ignore_ascii_case(event)) }
}

pub fn ignored(ignore: &[String], payload: &Map<String, Value>) -> bool {
    ["chat_id", "from", "chat_lid", "from_lid", "group_jid"].iter().filter_map(|k| payload.get(*k)?.as_str()).any(|jid| {
        ignore.iter().any(|rule| if rule.starts_with('@') { jid.ends_with(rule.as_str()) } else { jid == rule })
    })
}

fn targets(app: &App, dev: &Device, settings: &Settings, event: &str) -> Vec<Target> {
    let own = dev.info().webhook;
    let mut out = Vec::new();
    if (own.webhook_url.is_empty() || settings.webhook_device_merge_global) && listed(&settings.webhook_events, event) {
        for url in settings.webhook_urls.iter().filter(|u| **u != own.webhook_url) {
            out.push(Target {
                url: url.clone(),
                secret: settings.webhook_secret.clone(),
                headers: settings.webhook_headers.clone(),
                insecure: settings.webhook_insecure_skip_verify,
            });
        }
    }
    if !own.webhook_url.is_empty() && listed(&csv(&own.webhook_events), event) {
        out.push(Target {
            url: own.webhook_url,
            secret: own.webhook_secret,
            headers: own.webhook_headers,
            insecure: own.webhook_insecure_skip_verify,
        });
    }
    for t in &mut out {
        if t.secret.is_empty() {
            t.secret = app.fallback_secret.clone();
        }
    }
    out
}

/// Sends one event to every listener. Never blocks the caller.
pub fn publish(app: &Arc<App>, dev: &Device, event: &str, payload: Map<String, Value>) {
    let info = dev.info();
    let mut body = json!({"event": event, "device_id": dev.id, "timestamp": rfc3339(now())});
    if !info.jid.is_empty() {
        body["device_jid"] = json!(info.jid);
    }
    let settings = app.settings();
    let skip = ignored(&settings.webhook_ignore_jids, &payload);
    body["payload"] = Value::Object(payload);
    let frame = json!({"code": "WEBHOOK_EVENT", "message": event, "result": body});
    let _ = app.frames.send(Frame { device_id: dev.id.clone(), event: Some(event.into()), text: frame.to_string() });
    if skip {
        return;
    }
    let raw = Arc::new(body.to_string());
    for target in targets(app, dev, &settings, event) {
        let (app, raw, event) = (app.clone(), raw.clone(), event.to_owned());
        let (attempts, timeout) = (settings.webhook_max_attempts, Duration::from_secs(settings.webhook_timeout_seconds));
        tokio::spawn(async move {
            if let Err(err) = deliver(&app, &target, &raw, attempts, timeout).await {
                log::warn!("webhook {event} to {} failed after {attempts} attempts: {err}", host(&target.url));
            }
        });
    }
}

/// Only the host is logged: webhook addresses often carry tokens.
fn host(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default()
}

async fn deliver(app: &App, t: &Target, body: &str, attempts: u32, timeout: Duration) -> Result<(), String> {
    let client = if t.insecure { &app.http_insecure } else { &app.http };
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut limit = 1.0_f64;
    let mut last = String::new();
    for attempt in 1..=attempts {
        let ts = now().to_string();
        let mut request = client.post(&t.url).timeout(timeout);
        for (name, value) in &t.headers {
            request = request.header(name, value);
        }
        let result = request
            .header("Content-Type", "application/json")
            .header("X-Hub-Signature-256", sign(&t.secret, body.as_bytes()))
            .header("X-Webhook-Request-Id", &request_id)
            .header("X-Webhook-Attempt", attempt)
            .header("X-Webhook-Timestamp", &ts)
            .header("X-Webhook-Signature-256", sign(&t.secret, format!("{ts}.{body}").as_bytes()))
            .body(body.to_owned())
            .send()
            .await;
        match result {
            Ok(r) if r.status().is_success() => return Ok(()),
            Ok(r) => last = format!("HTTP {}", r.status()),
            Err(e) => last = e.without_url().to_string(),
        }
        if attempt < attempts {
            let wait = rand::rng().random_range(limit / 2.0..=limit);
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            limit = (limit * 2.0).min(60.0);
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_matches_openssl() {
        // printf '{"a":1}' | openssl dgst -sha256 -hmac key
        assert_eq!(sign("key", b"{\"a\":1}"), "sha256=88a67f24bbcdaed0e6c997404bb79a743baf44c6bab2f4c27328e3009d22e342");
    }

    #[test]
    fn qr_events_need_to_be_asked_for() {
        assert!(listed(&[], "message") && !listed(&[], "device.qr"));
        assert!(listed(&["device.qr".into()], "device.qr") && !listed(&["message".into()], "message.ack"));
    }

    #[test]
    fn ignore_rules_match_exact_and_wildcard() {
        let p = json!({"chat_id": "1@g.us", "from": "2@s.whatsapp.net"});
        let p = p.as_object().unwrap();
        assert!(ignored(&["@g.us".into()], p) && ignored(&["2@s.whatsapp.net".into()], p));
        assert!(!ignored(&["@lid".into(), "3@s.whatsapp.net".into()], p));
    }
}
