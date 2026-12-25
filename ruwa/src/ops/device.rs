//! Accounts, server settings, and the server itself. Unlike every other action, these also work
//! for accounts that are not signed in.

use super::{Args, ROUTES, Reply};
use crate::{
    app::App,
    config::{MAX_FILE, MAX_IMAGE, MAX_VIDEO, VERSION, redact_proxy, validate_proxy},
    device::{Device, Passkey, webhook_fields},
    error::{ApiError, Result},
    proxy,
    store::{DeviceWebhook, now},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use whatsapp_rust::passkey::Assertion;

pub async fn run(app: &Arc<App>, op: &str, args: &Args) -> Result<Reply> {
    match op {
        "app.info" => return Ok(Reply::new("Fetch app info success", info(app))),
        "app.metrics" => return Ok(Reply::new("Fetch app metrics success", metrics(app))),
        "app.routes" => {
            let route = |r: &super::Route| json!({"method": r.method, "path": r.path, "op": r.op, "summary": r.summary, "fields": r.fields});
            return Ok(Reply::new("Success get routes", ROUTES.iter().map(route).collect()));
        }
        "app.settings" => return Ok(Reply::new("Success get settings", app.settings().public())),
        "app.settings_update" => return Ok(Reply::new("Settings updated", app.patch_settings(&args.map)?.public())),
        "app.settings_reset" => return Ok(Reply::new("Settings reset", app.reset_settings()?.public())),
        "device.list" => return Ok(Reply::new("List devices", app.devices().iter().map(|d| d.json()).collect())),
        "device.add" => {
            let hook = webhook(&Default::default(), args)?;
            let name = args.opt("display_name")?.trim().to_owned();
            let dev = Device::create(app, args.opt("device_id")?.trim(), &name, args.opt("proxy_url")?.trim(), hook).await?;
            return Ok(Reply::new("Device added", dev.json()));
        }
        _ => {}
    }
    let dev = app.device(&args.str("device_id")?)?;
    match op {
        "device.info" => Ok(Reply::new("Device info", dev.json())),
        "device.rename" => {
            dev.rename(app, &args.opt("display_name")?)?;
            app.notify(&dev.id, "LIST_DEVICES", "Device renamed", Value::Null);
            Ok(Reply::new("Device renamed", dev.json()))
        }
        "device.remove" => {
            dev.remove(app).await?;
            Ok(Reply::new("Device removed", Value::Null))
        }
        "device.login" => {
            let qr = dev.login_qr(app).await?;
            let file = qr.image.file_name().unwrap_or_default().to_string_lossy();
            let results = json!({
                "device_id": dev.id, "qr_link": format!("{}/statics/qrcode/{file}", app.cfg.base_path),
                "qr_duration": (qr.expires_at - now()).clamp(1, qr.seconds as i64),
            });
            Ok(Reply::new("Login success", results))
        }
        "device.login_code" => {
            let code = dev.login_code(app, &args.str("phone")?).await?;
            Ok(Reply::new("Login with code started", json!({"device_id": dev.id, "pair_code": code})))
        }
        "device.logout" => {
            dev.logout(app).await?;
            Ok(Reply::new("Logout requested", Value::Null))
        }
        "device.reconnect" => {
            dev.reconnect(app).await?;
            Ok(Reply::new("Reconnect requested", Value::Null))
        }
        "device.status" => {
            let info = dev.info();
            let results = json!({"device_id": dev.id, "is_connected": dev.is_connected(), "is_logged_in": dev.is_logged_in(), "jid": info.jid});
            Ok(Reply::new("Device status", results))
        }
        "device.passkey" => {
            let state = dev.passkey.lock().unwrap().clone();
            let results = match state {
                Passkey::None => json!({"status": "none"}),
                Passkey::AwaitingResponse(challenge) => json!({"status": "awaiting_response", "challenge": challenge}),
                Passkey::AwaitingConfirmation { code, skip_handoff_ux } => {
                    json!({"status": "awaiting_confirmation", "code": code, "skip_handoff_ux": skip_handoff_ux})
                }
            };
            Ok(Reply::new("Passkey pairing status", results))
        }
        "device.passkey_response" => {
            let client = dev.client().ok_or_else(|| ApiError::not_ready("start signing in first"))?;
            client.send_passkey_response(assertion(&args.map)?).await?;
            Ok(Reply::new("Passkey response sent", Value::Null))
        }
        "device.passkey_confirm" => {
            let client = dev.client().ok_or_else(|| ApiError::not_ready("start signing in first"))?;
            client.send_passkey_confirmation().await?;
            Ok(Reply::new("Passkey pairing confirmed", Value::Null))
        }
        "device.webhook" => Ok(Reply::new("Device webhook retrieved", webhook_fields(&dev.info().webhook))),
        "device.webhook_update" => {
            dev.set_webhook(app, webhook(&dev.info().webhook, args)?)?;
            Ok(Reply::new("Device webhook updated", webhook_fields(&dev.info().webhook)))
        }
        "device.proxy" => Ok(Reply::new("Device proxy retrieved", proxy_json(app, &dev, false))),
        "device.proxy_update" => {
            if !args.map.contains_key("proxy_url") {
                return Err(ApiError::invalid("proxy_url is required; send an empty string to use the global proxy"));
            }
            let reconnected = dev.set_proxy(app, args.opt("proxy_url")?.trim()).await?;
            Ok(Reply::new("Device proxy updated", proxy_json(app, &dev, reconnected)))
        }
        "device.proxy_check" => {
            let given = args.opt("proxy_url")?.trim().to_owned();
            validate_proxy(&given)?;
            let used = if given.is_empty() { effective_proxy(app, &dev) } else { given };
            let mut out = json!({"proxy_url": redact_proxy(&used)});
            let message = match proxy::check(&used).await {
                Ok(ms) => {
                    out["reachable"] = json!(true);
                    out["latency_ms"] = json!(ms as u64);
                    "Proxy reaches WhatsApp"
                }
                Err(err) => {
                    out["reachable"] = json!(false);
                    out["error"] = json!(err);
                    "Proxy cannot reach WhatsApp"
                }
            };
            Ok(Reply::new(message, out))
        }
        _ => Err(ApiError::not_found(format!("unknown action {op}"))),
    }
}

fn info(app: &App) -> Value {
    let mut out = json!({
        "version": VERSION, "os": app.cfg.os, "base_path": app.cfg.base_path, "statics_require_auth": app.cfg.statics_require_auth,
        "max_file_size": MAX_FILE, "max_video_size": MAX_VIDEO, "max_image_size": MAX_IMAGE,
        "mcp_enabled": app.settings().mcp_enabled,
    });
    // Clients of the Go server read these to know what they may offer.
    for (name, on) in [
        ("scheduled_sends", true), ("remove_avatar", true), ("newsletter_management", true), ("profile_about", true),
        ("group_membership_settings", true), ("poll_vote", true), ("chat_mute", true), ("delete_chat", true), ("status_styling", true),
        ("custom_link_preview", true), ("device_proxy", true), ("webhook_headers", true), ("login_code_body", true), ("labels", true),
        ("privacy_update", true), ("video_note", true), ("ws_events", true), ("chatwoot_enabled", false), ("blast_sends", false),
        ("voice_calls", false), ("video_calls", false), ("call_media", false),
    ] {
        out[name] = json!(on);
    }
    out
}

fn metrics(app: &App) -> Value {
    let devices = app.devices();
    let count = |test: fn(&Device) -> bool| devices.iter().filter(|d| test(d)).count();
    json!({
        "version": VERSION, "session_store": "sqlite", "system": {"uptime_seconds": now() - app.started_at},
        "devices": {"total": devices.len(), "logged_in": count(Device::is_logged_in), "connected": count(Device::is_connected)},
    })
}

fn effective_proxy(app: &App, dev: &Device) -> String {
    Some(dev.info().proxy_url).filter(|p| !p.is_empty()).unwrap_or(app.settings().proxy)
}

fn proxy_json(app: &App, dev: &Device, reconnected: bool) -> Value {
    json!({
        "device_id": dev.id, "proxy_url": redact_proxy(&dev.info().proxy_url),
        "effective_proxy_url": redact_proxy(&effective_proxy(app, dev)), "reconnected": reconnected,
    })
}

/// Fields left out keep their value. Credentials are dropped when the address changes, so they
/// never reach a server they were not meant for.
fn webhook(old: &DeviceWebhook, args: &Args) -> Result<DeviceWebhook> {
    let mut hook = old.clone();
    let given = |key: &str| args.map.contains_key(key);
    if given("webhook_url") {
        hook.webhook_url = args.opt("webhook_url")?.trim().to_owned();
        if hook.webhook_url != old.webhook_url {
            hook.webhook_secret.clear();
            hook.webhook_headers.clear();
        }
    }
    if given("webhook_secret") {
        hook.webhook_secret = args.opt("webhook_secret")?;
    }
    if given("webhook_events") {
        hook.webhook_events = args.list("webhook_events")?.join(",");
    }
    if given("webhook_insecure_skip_verify") {
        hook.webhook_insecure_skip_verify = args.flag("webhook_insecure_skip_verify")?;
    }
    if given("webhook_headers") {
        let raw = args.map["webhook_headers"].clone();
        let raw = if let Value::String(text) = &raw { serde_json::from_str(text).unwrap_or(raw) } else { raw };
        hook.webhook_headers = serde_json::from_value(raw).map_err(|_| ApiError::invalid("webhook_headers: must be an object of texts."))?;
    }
    Ok(hook)
}

/// The answer a browser gives to a passkey request, in the shape of its `toJSON()`.
fn assertion(map: &Map<String, Value>) -> Result<Assertion> {
    let part = |key: &str| {
        let text = map.get("response").and_then(|r| r[key].as_str()).unwrap_or_default();
        if text.is_empty() { Err(ApiError::invalid(format!("response.{key}: cannot be blank."))) } else { Ok(text) }
    };
    let raw_id = map.get("rawId").and_then(Value::as_str).unwrap_or_default().trim_end_matches('=');
    let id = URL_SAFE_NO_PAD.decode(raw_id).ok().filter(|id| !id.is_empty()).ok_or_else(|| ApiError::invalid("rawId: must be base64url."))?;
    let answer = json!({
        "id": raw_id, "rawId": raw_id, "type": "public-key",
        "response": {
            "clientDataJSON": part("clientDataJSON")?, "authenticatorData": part("authenticatorData")?, "signature": part("signature")?,
            "userHandle": map["response"]["userHandle"],
        },
    });
    Ok(Assertion::new(answer.to_string().into_bytes(), id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passkey_answers_need_every_part() {
        let mut map = json!({"id": "x", "rawId": "AQID", "response": {"clientDataJSON": "a", "authenticatorData": "b", "signature": "c"}});
        assert_eq!(assertion(map.as_object().unwrap()).unwrap().credential_id, [1, 2, 3]);
        map["response"]["signature"] = json!("");
        assert!(assertion(map.as_object().unwrap()).is_err() && assertion(&Map::new()).is_err());
    }

    #[test]
    fn a_new_webhook_address_drops_old_credentials() {
        let old = DeviceWebhook {
            webhook_url: "https://a.test".into(),
            webhook_secret: "key".into(),
            webhook_headers: [("X-Key".to_owned(), "1".to_owned())].into(),
            ..Default::default()
        };
        let patch = |v: Value| webhook(&old, &Args::from_json(v)).unwrap();
        let same = patch(json!({"webhook_url": "https://a.test", "webhook_events": ["message", "group"]}));
        assert_eq!((same.webhook_secret.as_str(), same.webhook_events.as_str(), same.webhook_headers.len()), ("key", "message,group", 1));
        let moved = patch(json!({"webhook_url": "https://b.test", "webhook_headers": "{\"X-New\":\"2\"}"}));
        assert_eq!((moved.webhook_secret.as_str(), moved.webhook_headers.get("X-New").map(String::as_str)), ("", Some("2")));
        assert!(webhook(&old, &Args::from_json(json!({"webhook_headers": 5}))).is_err());
    }
}
