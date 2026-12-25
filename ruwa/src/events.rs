//! Turns what WhatsApp reports for one account into stored history and webhook events.

use crate::{
    app::App,
    config::MAX_DOWNLOAD,
    content,
    device::{Device, Passkey, Qr, qr_png},
    error::Result,
    jid::{self, canonical},
    media,
    store::{ChatField, Contact, Message, now, rfc3339},
    webhook::publish,
};
use serde_json::{Map, Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, mpsc};
use whatsapp_rust::{
    download::DownloadLimits,
    prelude::*,
    wacore::{
        poll::PollVoteCiphertext,
        stanza::groups::GroupNotificationAction as GroupChange,
        types::{
            call::{CallAction, ElsewhereOutcome, IncomingCall},
            events::{InboundMessage, LazyHistorySync, Receipt},
            message::MessageSource,
            presence::{ChatActivity, PresenceStatus, ReceiptType},
        },
    },
};
use whatsapp_rust::waproto::whatsapp::message::protocol_message::Type as ProtocolType;

/// Downloads run beside the event loop, a few at a time, so one big video delays nothing else.
static DOWNLOADS: Semaphore = Semaphore::const_new(8);

struct Ctx {
    app: Arc<App>,
    dev: Arc<Device>,
    client: Arc<Client>,
}

pub async fn run(app: Arc<App>, dev: Arc<Device>, client: Arc<Client>, mut rx: mpsc::UnboundedReceiver<Arc<Event>>) {
    let ctx = Arc::new(Ctx { app, dev, client });
    while let Some(event) = rx.recv().await {
        // A removed account or a newer connection makes late events meaningless.
        if !ctx.dev.client().is_some_and(|c| Arc::ptr_eq(&c, &ctx.client)) {
            continue;
        }
        if let Err(err) = ctx.handle(&event).await {
            log::error!("{}: could not process {event:?}: {err}", ctx.dev.id);
        }
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// The name shown for a sender: saved name, chosen name, business name, then the number.
pub fn display_name(app: &App, dev: &Device, jid: &str, push: &str) -> String {
    let user = jid.split('@').next().unwrap_or(jid);
    let info = dev.info();
    if jid == info.jid {
        return if info.push_name.is_empty() { user.into() } else { info.push_name };
    }
    let contact = app.store.contact(&dev.id, jid).ok().flatten().unwrap_or_default();
    [&contact.full_name, push, &contact.push_name, &contact.business_name]
        .into_iter()
        .find(|n| !n.is_empty())
        .unwrap_or(user)
        .to_owned()
}

impl Ctx {
    fn publish(&self, event: &str, payload: Value) {
        publish(&self.app, &self.dev, event, object(payload));
    }

    fn notify(&self, code: &str, message: &str, result: Value) {
        self.app.notify(&self.dev.id, code, message, result);
    }

    async fn canonical(&self, jid: &Jid) -> String {
        canonical(&self.client, jid).await.to_string()
    }

    /// `key` and, when WhatsApp used the private address, `<key>_lid` beside it.
    async fn address(&self, out: &mut Map<String, Value>, key: &str, lid_key: &str, jid: &Jid) -> String {
        let known = self.canonical(jid).await;
        if jid.is_lid() {
            out.insert(lid_key.into(), json!(jid.to_non_ad_string()));
        }
        out.insert(key.into(), json!(known));
        known
    }

    async fn handle(self: &Arc<Self>, event: &Event) -> Result<()> {
        match event {
            Event::Messages(batch) => {
                for message in batch.messages.iter() {
                    self.message(message).await?;
                }
            }
            Event::Receipt(receipt) => self.receipt(receipt).await?,
            Event::HistorySync(history) => self.history(history).await?,
            Event::ChatPresence(p) => {
                let mut out = self.source(&p.source, "").await;
                let (state, media) = match p.state {
                    ChatActivity::Typing => ("composing", ""),
                    ChatActivity::RecordingAudio => ("composing", "audio"),
                    _ => ("paused", ""),
                };
                out.extend(object(json!({"state": state, "media": media, "is_group": p.source.is_group})));
                self.publish("chat_presence", Value::Object(out));
            }
            Event::Presence(p) => {
                let mut out = Map::new();
                self.address(&mut out, "from", "from_lid", &p.from).await;
                out.insert("state".into(), json!(if p.status == PresenceStatus::Available { "available" } else { "unavailable" }));
                if let Some(seen) = p.last_seen {
                    out.insert("last_seen".into(), json!(rfc3339(seen.as_secs())));
                }
                self.publish("presence", Value::Object(out));
            }

            Event::ContactUpdate(c) => {
                let jid = match &c.action.pn_jid {
                    Some(pn) if !pn.is_empty() => pn.clone(),
                    _ => self.canonical(&c.jid).await,
                };
                self.app.store.save_contact(
                    &self.dev.id,
                    &Contact {
                        jid,
                        lid: c.action.lid_jid.clone().unwrap_or_default(),
                        full_name: c.action.full_name.clone().unwrap_or_default(),
                        first_name: c.action.first_name.clone().unwrap_or_default(),
                        ..Default::default()
                    },
                )?;
            }
            Event::ArchiveUpdate(u) => self.chat_field(&u.jid, ChatField::Archived, u.action.archived == Some(true)).await?,
            Event::PinUpdate(u) => self.chat_field(&u.jid, ChatField::Pinned, u.action.pinned == Some(true)).await?,
            Event::MuteUpdate(u) => {
                // WhatsApp sends milliseconds, or -1 for "always".
                let until = match (u.action.muted, u.action.mute_end_timestamp) {
                    (Some(true), Some(end)) if end > 0 => end / 1000,
                    (Some(true), _) => -1,
                    _ => 0,
                };
                self.app.store.update_chat(&self.dev.id, &self.canonical(&u.jid).await, ChatField::MutedUntil, until)?;
            }
            Event::MarkChatAsReadUpdate(u) => self.chat_field(&u.jid, ChatField::Unread, u.action.read == Some(false)).await?,
            Event::DeleteChatUpdate(u) if !u.from_full_sync => {
                self.app.store.delete_chat(&self.dev.id, &self.canonical(&u.jid).await)?;
            }
            Event::DeleteMessageForMeUpdate(u) if !u.from_full_sync => self.deleted_for_me(u).await?,
            Event::LabelEditUpdate(u) => {
                let a = &u.action;
                let mut out = json!({
                    "label_id": u.label_id, "name": a.name, "color": a.color,
                    "predefined_id": a.predefined_id.map(|id| id.to_string()), "deleted": a.deleted, "order_index": a.order_index,
                    "is_active": a.is_active, "is_immutable": a.is_immutable, "mute_end_time_ms": a.mute_end_time_ms,
                });
                out.as_object_mut().expect("built as an object").retain(|_, v| !v.is_null());
                self.publish("label.edit", out);
            }
            Event::LabelAssociationUpdate(u) => {
                let mut out = object(json!({"label_id": u.label_id, "labeled": u.action.labeled == Some(true)}));
                self.address(&mut out, "chat_id", "chat_lid", &u.chat_jid).await;
                self.publish("label.association", Value::Object(out));
            }

            Event::GroupUpdate(u) => self.group(u).await?,
            Event::PictureUpdate(u) if u.jid.server == Server::Group => {
                let mut out = object(json!({
                    "chat_id": u.jid.to_non_ad_string(), "changes": ["picture"], "picture_removed": u.removed,
                }));
                if let Some(id) = &u.picture_id {
                    out.insert("picture_id".into(), json!(id));
                }
                if let Some(author) = &u.author {
                    out.insert("changed_by".into(), json!(self.canonical(author).await));
                }
                self.publish("group.info", Value::Object(out));
            }

            Event::NewsletterLiveUpdate(u) => {
                let messages: Vec<Value> = u
                    .messages
                    .iter()
                    .map(|m| {
                        let reactions: Map<String, Value> = m.reactions.iter().map(|r| (r.code.clone(), json!(r.count))).collect();
                        let mut out = json!({"server_id": m.server_id, "reaction_counts": reactions});
                        if let Some(n) = m.forwards_count {
                            out["forwards_count"] = json!(n);
                        }
                        out
                    })
                    .collect();
                self.publish("newsletter.message", json!({"newsletter_id": u.newsletter_jid.to_string(), "messages": messages}));
            }
            Event::MexNotification(n) => {
                if let Some((event, payload)) = newsletter_change(&n.payload) {
                    if event == "newsletter.left"
                        && let Some(id) = payload["newsletter_id"].as_str()
                    {
                        self.app.store.remove_live_update(&self.dev.id, id)?;
                    }
                    self.publish(event, payload);
                }
            }

            Event::IncomingCall(call) => self.call(call).await?,
            Event::CallEndedElsewhere(c) => {
                let event = if matches!(c.outcome, ElsewhereOutcome::Accepted) { "call.accept" } else { "call.reject" };
                self.publish(event, json!({"call_id": c.call_id, "from": self.canonical(&c.from).await, "by": self.dev.info().jid}));
            }

            _ => self.connection(event).await?,
        }
        Ok(())
    }

    async fn chat_field(&self, chat: &Jid, field: ChatField, on: bool) -> Result<()> {
        self.app.store.update_chat(&self.dev.id, &self.canonical(chat).await, field, i64::from(on))
    }

    // ---- connection and sign-in ----

    async fn connection(self: &Arc<Self>, event: &Event) -> Result<()> {
        let sequence = chrono::Utc::now().timestamp_millis();
        match event {
            Event::PairingQrCode(qr) => {
                let seconds = qr.timeout.as_secs();
                let expires_at = now() + seconds as i64;
                let image = self.app.cfg.data_dir.join(format!("statics/qrcode/scan-{}.png", uuid::Uuid::new_v4()));
                tokio::fs::write(&image, qr_png(&qr.code)?).await?;
                self.dev.set_qr(Some(Qr { code: qr.code.clone(), seconds, expires_at, image }));
                self.publish(
                    "device.qr",
                    json!({"status": "code", "sequence": sequence, "qr_code": qr.code, "expires_in_seconds": seconds, "expires_at": rfc3339(expires_at)}),
                );
            }
            Event::PairingQrCodesExhausted(_) => {
                self.publish("device.qr", json!({"status": "timeout", "sequence": sequence}));
                self.notify("QR_TIMEOUT", "The QR codes ran out, start the sign-in again", Value::Null);
                let ctx = self.clone();
                tokio::spawn(async move { ctx.dev.stop_if_current(&ctx.client).await });
            }
            Event::QrScannedWithoutMultidevice(_) => {
                self.publish("device.qr", json!({"status": "err-scanned-without-multidevice", "sequence": sequence}));
            }
            Event::PairSuccess(p) => {
                self.paired(&p.id, &p.lid)?;
                let mut out = json!({"jid": p.id.to_non_ad_string(), "sequence": sequence});
                for (key, value) in [("lid", p.lid.to_non_ad_string()), ("platform", p.platform.clone()), ("business_name", p.business_name.clone())] {
                    if !value.is_empty() {
                        out[key] = json!(value);
                    }
                }
                self.publish("device.paired", out);
                self.notify("LOGIN_SUCCESS", &format!("Successfully pair with {}", p.id.to_non_ad_string()), Value::Null);
            }
            Event::PairError(p) => {
                self.publish("device.qr", json!({"status": "error", "sequence": sequence}));
                self.notify("LOGIN_FAILED", &format!("Linking failed: {}", p.error), Value::Null);
            }
            Event::PairPasskeyRequest(p) => {
                let options = serde_json::from_str(&p.request_options_json).unwrap_or(Value::Null);
                *self.dev.passkey.lock().unwrap() = Passkey::AwaitingResponse(options);
                self.notify("PASSKEY_REQUEST", "WhatsApp asks for a passkey to link this account", Value::Null);
            }
            Event::PairPasskeyConfirmation(p) => {
                *self.dev.passkey.lock().unwrap() =
                    Passkey::AwaitingConfirmation { code: p.code.clone(), skip_handoff_ux: p.skip_handoff_ux };
                self.notify("PASSKEY_CONFIRMATION", "Confirm the code shown on the phone", Value::Null);
            }
            Event::PairPasskeyError(p) => {
                *self.dev.passkey.lock().unwrap() = Passkey::None;
                self.notify("PASSKEY_ERROR", &format!("The passkey step failed: {p:?}"), Value::Null);
            }

            Event::Connected(_) => self.connected().await?,
            Event::Disconnected(_) => {
                let paired = !self.dev.info().jid.is_empty();
                self.disconnected(json!({"reason": "connection_lost", "auto_reconnect": paired}));
            }
            Event::StreamReplaced(_) => {
                self.disconnected(json!({"reason": "stream_replaced", "auto_reconnect": false}));
            }
            Event::ClientOutdated(_) => {
                self.disconnected(json!({"reason": "client_outdated", "auto_reconnect": false}));
            }
            Event::ConnectFailure(f) => {
                let retry = f.reason.should_reconnect();
                self.disconnected(
                    json!({"reason": "connect_failure", "auto_reconnect": retry, "code": f.reason.code(), "message": f.message}),
                );
            }
            Event::LoggedOut(out) => {
                if self.dev.is_leaving() {
                    return Ok(());
                }
                let reason = match out.reason.code() {
                    401 => "logged out from another device",
                    403 => "primary device was logged out",
                    _ => "logged out for unknown reason",
                };
                self.publish("device.logged_out", json!({"code": out.reason.code(), "reason": reason, "on_connect": out.on_connect}));
                let ctx = self.clone();
                tokio::spawn(async move { ctx.dev.removed_by_phone(&ctx.app, &ctx.client).await });
            }
            Event::TemporaryBan(ban) => {
                let seconds = ban.expire.as_secs();
                let text = ban.code.to_string();
                let reason = text.split_once(": ").map_or(text.as_str(), |(_, reason)| reason);
                let mut out = json!({"code": ban.code.code(), "reason": reason, "expires_in_seconds": seconds});
                if seconds > 0 {
                    out["expires_at"] = json!(rfc3339(now() + seconds as i64));
                }
                self.publish("device.temporary_ban", out);
                self.notify("DEVICE_BANNED", &format!("WhatsApp blocked this account for a while: {reason}"), Value::Null);
            }
            Event::ReachoutTimelockUpdate(u) => {
                let state = json!(u.state);
                let mut out = json!({"is_active": state["is_active"] == json!(true)});
                if let Some(kind) = state["enforcement_type"].as_str().filter(|k| !k.is_empty()) {
                    out["enforcement_type"] = json!(kind);
                }
                let ends = &state["time_enforcement_ends"];
                if let Some(at) = ends.as_i64().or_else(|| ends.as_str()?.parse().ok()).filter(|at| *at > 0) {
                    out["ends_at"] = json!(rfc3339(at));
                }
                self.publish("device.reachout_timelock", out);
            }
            Event::SelfPushNameUpdated(p) => self.dev.set_push_name(&p.new_name),
            _ => {}
        }
        Ok(())
    }

    fn paired(&self, jid: &Jid, lid: &Jid) -> Result<()> {
        self.dev.set_identity(&self.app, &jid.to_non_ad_string(), &lid.to_non_ad_string())?;
        self.dev.set_qr(None);
        *self.dev.passkey.lock().unwrap() = Passkey::None;
        Ok(())
    }

    async fn connected(self: &Arc<Self>) -> Result<()> {
        if let Some(jid) = self.client.pn() {
            let info = self.dev.info();
            let lid = self.client.lid().unwrap_or_default();
            if info.jid != jid.to_non_ad_string() || (info.lid.is_empty() && !lid.user.is_empty()) {
                self.paired(&jid, &lid)?;
            }
        }
        self.dev.set_push_name(&self.client.push_name());
        self.publish("device.connected", json!({}));
        self.notify("DEVICE_CONNECTED", "Connected to WhatsApp", self.dev.json());
        let ctx = self.clone();
        tokio::spawn(async move {
            let presence = ctx.app.settings().presence_on_connect;
            let result = match presence.as_str() {
                "available" => ctx.client.presence().set_available().await,
                "unavailable" => ctx.client.presence().set_unavailable().await,
                _ => Ok(()),
            };
            if let Err(err) = result {
                log::warn!("{}: could not set presence: {err}", ctx.dev.id);
            }
        });
        Ok(())
    }

    fn disconnected(&self, payload: Value) {
        self.publish("device.disconnected", payload);
        self.notify("DEVICE_DISCONNECTED", "Disconnected from WhatsApp", self.dev.json());
    }

    // ---- messages ----

    /// Chat and sender fields every message-like event starts with.
    async fn source(&self, source: &MessageSource, push: &str) -> Map<String, Value> {
        let mut out = Map::new();
        self.address(&mut out, "chat_id", "chat_lid", &source.chat).await;
        let from = self.address(&mut out, "from", "from_lid", &source.sender).await;
        for (key, alt, taken) in [("chat_lid", &source.recipient_alt, source.is_from_me), ("from_lid", &source.sender_alt, true)] {
            if let Some(alt) = alt.as_ref().filter(|a| a.is_lid() && taken) {
                out.entry(key).or_insert_with(|| json!(alt.to_non_ad_string()));
            }
        }
        out.insert("sender_display_name".into(), json!(display_name(&self.app, &self.dev, &from, push)));
        out
    }

    async fn message(self: &Arc<Self>, inbound: &InboundMessage) -> Result<()> {
        let (info, msg) = (&inbound.info, &*inbound.message);
        let base = msg.get_base_message();
        let ts = info.timestamp.as_secs();
        let from_me = info.source.is_from_me;
        let mut out = self.source(&info.source, &info.push_name).await;
        out.extend(object(json!({"id": info.id.to_string(), "timestamp": rfc3339(ts), "is_from_me": from_me})));
        if !info.push_name.is_empty() {
            out.insert("from_name".into(), json!(info.push_name.to_string()));
        }
        if let Some(name) = &info.verified_name {
            out.insert("is_business".into(), json!(true));
            out.insert("verified_name".into(), json!(name.name));
        }
        let field = |key: &str| out[key].as_str().unwrap_or_default().to_owned();
        let (chat, sender) = (field("chat_id"), field("from"));
        if !from_me && !info.push_name.is_empty() && jid::is_person(&info.source.sender) {
            let lid = out.get("from_lid").and_then(Value::as_str).unwrap_or_default().to_owned();
            let contact = Contact { jid: sender.clone(), lid, push_name: info.push_name.to_string(), ..Default::default() };
            self.app.store.save_contact(&self.dev.id, &contact)?;
        }

        if let Some(p) = base.protocol_message.as_option() {
            return self.protocol(p, out, &chat, &sender).await;
        }
        if let Some(r) = base.reaction_message.as_option() {
            let target = r.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
            let emoji = r.text.clone().unwrap_or_default();
            let old = self.app.store.react(&self.dev.id, &chat, &target, &sender, &emoji, from_me, ts)?;
            out.insert("reaction".into(), json!(emoji));
            out.insert("reacted_message_id".into(), json!(target));
            if let Some(old) = old.filter(|_| emoji.is_empty()) {
                out.insert("removed_reaction".into(), json!(old));
            }
            self.publish("message.reaction", Value::Object(out));
            return Ok(());
        }
        if let Some(vote) = base.poll_update_message.as_option() {
            let voter = &info.source.sender;
            let (body, poll) = self.vote(vote, &chat, voter).await?;
            out.insert("body".into(), json!(body));
            out.insert("poll".into(), poll);
            self.publish("message", Value::Object(out));
            return Ok(());
        }

        let record = content::record(msg, &info.id, &chat, &sender, &info.push_name, ts, from_me);
        out.extend(content::payload(msg, &info.id));
        self.known_addresses(&mut out, base.context_info()).await;
        if record.content.is_empty() && record.media_type.is_empty() && out.get("poll").is_none() {
            // Key exchanges and other technical messages have nothing to show.
            if content::payload(msg, &info.id).is_empty() {
                return Ok(());
            }
        }
        self.remember_chat(&info.source.chat, &chat, &info.push_name, ts, !from_me).await?;
        let new = self.app.store.save_message(&self.dev.id, &record)?;
        if !new {
            return Ok(());
        }
        if let Some(seconds) = inbound.ephemeral_expiration {
            self.app.store.update_chat(&self.dev.id, &chat, ChatField::Ephemeral, seconds.into())?;
        }
        self.notify("CHAT_UPDATED", "New message", json!({"chat_id": chat}));
        self.after_message(inbound, base);
        if let Some(m) = content::media(msg) {
            let settings = self.app.settings();
            let skip = !settings.auto_download_media || (settings.ignore_status_media && jid::is_status(&info.source.chat));
            if !skip && m.length <= MAX_DOWNLOAD {
                let (ctx, message) = (self.clone(), inbound.message.clone());
                tokio::spawn(async move {
                    let _slot = DOWNLOADS.acquire().await;
                    ctx.publish_media(&message, out, true).await;
                });
                return Ok(());
            }
            self.publish_media(msg, out, false).await;
            return Ok(());
        }
        self.publish("message", Value::Object(out));
        Ok(())
    }

    async fn publish_media(&self, msg: &wa::Message, mut out: Map<String, Value>, fetch: bool) {
        let Some(m) = content::media(msg) else { return };
        let mut value = json!({"url": m.url});
        if fetch {
            match download(&self.app, &self.client, &m).await {
                Ok(path) => value = json!({"path": path}),
                Err(err) => log::warn!("{}: could not download the {}: {err}", self.dev.id, m.kind),
            }
        }
        if !m.caption.is_empty() {
            value["caption"] = json!(m.caption);
        }
        // A plain path when there is nothing else to say, as webhook receivers expect.
        let value = match value.as_object() {
            Some(map) if map.len() == 1 && map.contains_key("path") => map["path"].clone(),
            _ => value,
        };
        out.insert(if m.kind == "ptt" { "audio" } else { m.kind }.into(), value);
        self.publish("message", Value::Object(out));
    }

    /// Replaces private addresses in mentions and replies by phone numbers where known.
    async fn known_addresses(&self, out: &mut Map<String, Value>, ctx: Option<&wa::ContextInfo>) {
        let Some(ctx) = ctx else { return };
        let (mut mentions, mut lids) = (Vec::new(), Vec::new());
        for raw in &ctx.mentioned_jid {
            let Ok(jid) = raw.parse::<Jid>() else { continue };
            if jid.is_lid() {
                lids.push(jid.to_non_ad_string());
            }
            let known = self.canonical(&jid).await;
            if let Some(body) = out.get("body").and_then(Value::as_str) {
                let named = body.replace(&format!("@{}", jid.user), &format!("@{}", known.split('@').next().unwrap_or_default()));
                out.insert("body".into(), json!(named));
            }
            if !mentions.contains(&known) {
                mentions.push(known);
            }
        }
        if !mentions.is_empty() {
            out.insert("mentions".into(), json!(mentions));
        }
        if !lids.is_empty() {
            out.insert("mentions_lid".into(), json!(lids));
        }
        if let Some(author) = ctx.participant.as_ref().and_then(|p| p.parse::<Jid>().ok())
            && out.contains_key("replied_to_id")
        {
            self.address(out, "replied_to_sender", "replied_to_sender_lid", &author).await;
        }
    }

    /// Creates or refreshes the chat. Group names are asked for once.
    async fn remember_chat(&self, raw: &Jid, chat: &str, push: &str, ts: i64, unread: bool) -> Result<()> {
        let known = self.app.store.chat(&self.dev.id, chat)?.map(|c| c.name).filter(|n| !n.is_empty());
        let name = if jid::is_status(raw) {
            "Status".into()
        } else if jid::is_person(raw) {
            // The push name of our own messages is ours, not the other person's.
            let name = display_name(&self.app, &self.dev, chat, if unread { push } else { "" });
            if chat.starts_with(&name) { known.unwrap_or(name) } else { name }
        } else if let Some(name) = known {
            name
        } else {
            let lookup = async {
                match raw.server {
                    Server::Group => self.client.groups().fetch_metadata(raw).await.ok().and_then(|g| g.subject),
                    Server::Newsletter => self.client.newsletter().get_metadata(raw).await.ok().map(|n| n.name.to_string()),
                    _ => None,
                }
            };
            tokio::time::timeout(Duration::from_secs(10), lookup).await.ok().flatten().unwrap_or_default()
        };
        self.app.store.touch_chat(&self.dev.id, chat, &name, ts, unread)
    }

    /// Optional automatic answers. They never hold up the next event.
    fn after_message(self: &Arc<Self>, inbound: &InboundMessage, base: &wa::Message) {
        let (settings, info) = (self.app.settings(), inbound.info.clone());
        if info.source.is_from_me {
            return;
        }
        let private = !info.source.is_group && jid::is_person(&info.source.chat);
        let reply = private && !settings.auto_reply.is_empty() && base.text_content().is_some_and(|t| !t.is_empty());
        if !reply && !settings.auto_mark_read {
            return;
        }
        let ctx = self.clone();
        tokio::spawn(async move {
            if settings.auto_mark_read {
                let sender = (!private).then_some(&info.source.sender);
                if let Err(err) = ctx.client.mark_as_read(&info.source.chat, sender, &[&info.id]).await {
                    log::warn!("{}: could not mark a message as read: {err}", ctx.dev.id);
                }
            }
            if reply {
                let to = info.source.sender.to_non_ad();
                let msg = wa::Message::text(settings.auto_reply);
                if let Err(err) = crate::ops::send::deliver(&ctx.app, &ctx.dev, &ctx.client, &to, msg, Default::default()).await {
                    log::warn!("{}: could not send the automatic reply: {err}", ctx.dev.id);
                }
            }
        });
    }

    async fn protocol(&self, p: &wa::message::ProtocolMessage, mut out: Map<String, Value>, chat: &str, sender: &str) -> Result<()> {
        let Some(key) = p.key.as_option() else { return Ok(()) };
        let target = key.id.clone().unwrap_or_default();
        let original = self.app.store.message(&self.dev.id, Some(chat), &target)?;
        // Anyone could name another person's message; only its author or a group admin may change it.
        let author = original.as_ref().is_none_or(|m| m.sender == sender);
        match p.r#type {
            Some(ProtocolType::REVOKE) => {
                if !author && !self.is_admin(chat, sender).await {
                    log::warn!("{}: ignored a deletion by someone who is not the author or an admin", self.dev.id);
                    return Ok(());
                }
                out.insert("revoked_message_id".into(), json!(target));
                out.insert("revoked_from_me".into(), json!(original.as_ref().map_or(key.from_me == Some(true), |m| m.from_me)));
                out.insert("revoked_chat".into(), json!(chat));
                self.publish("message.revoked", Value::Object(out));
            }
            Some(ProtocolType::MESSAGE_EDIT) if author => {
                let Some(edited) = p.edited_message.as_option() else { return Ok(()) };
                let body = content::text(edited);
                self.app.store.edit_message(&self.dev.id, chat, &target, &body)?;
                out.insert("original_message_id".into(), json!(target));
                out.insert("body".into(), json!(body));
                self.publish("message.edited", Value::Object(out));
            }
            Some(ProtocolType::EPHEMERAL_SETTING) => {
                self.app.store.update_chat(&self.dev.id, chat, ChatField::Ephemeral, p.ephemeral_expiration.unwrap_or(0).into())?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn is_admin(&self, group: &str, who: &str) -> bool {
        let Ok(jid) = jid::group(group) else { return false };
        let Ok(meta) = self.client.groups().fetch_metadata(&jid).await else { return false };
        for p in meta.participants.iter().filter(|p| p.is_admin()) {
            let pn = p.phone_number.as_ref().unwrap_or(&p.jid);
            if self.canonical(pn).await == who {
                return true;
            }
        }
        false
    }

    /// Opens an encrypted vote with the secret of the stored poll.
    async fn vote(&self, vote: &wa::message::PollUpdateMessage, chat: &str, voter: &Jid) -> Result<(String, Value)> {
        let id = vote.poll_creation_message_key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
        let stored = self.app.store.message(&self.dev.id, Some(chat), &id)?;
        let original = stored.as_ref().and_then(|m| protobuf_codec::message_decode(&m.raw).ok());
        let definition = original.as_ref().and_then(content::poll);
        let mut out = match &definition {
            Some(p) => content::poll_json("vote", &id, p),
            None => json!({"type": "vote", "poll_id": id}),
        };
        let failed = |mut out: Value| {
            out["resolution_status"] = json!("decrypt_failed");
            Ok(("Poll vote".to_owned(), out))
        };
        let secret = original.as_ref().and_then(content::secret);
        let creator = stored.as_ref().and_then(|m| m.sender.parse::<Jid>().ok());
        let (Some(secret), Some(creator), Some(enc)) = (secret, creator, vote.vote.as_option()) else { return failed(out) };
        let (Some(enc_payload), Some(enc_iv)) = (&enc.enc_payload, &enc.enc_iv) else { return failed(out) };
        let sealed = PollVoteCiphertext { enc_payload, enc_iv };
        let Ok(picked) = self.client.polls().decrypt_vote_raw(sealed, secret, &id, &creator, voter).await else { return failed(out) };
        let hashes: Vec<String> = picked.iter().map(|h| content::hex(h)).collect();
        let options = definition.map(|p| p.options).unwrap_or_default();
        let names: Vec<&String> = options.iter().filter(|o| hashes.contains(&content::option_hash(o))).collect();
        out["resolution_status"] = json!(match names.len() {
            n if n == hashes.len() => "resolved",
            _ if options.is_empty() => "definition_missing",
            _ => "partially_resolved",
        });
        let body = match (hashes.is_empty(), names.is_empty()) {
            (true, _) => "Poll vote cleared".into(),
            (_, true) => "Poll vote".into(),
            _ => format!("Poll vote: {}", names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")),
        };
        out["selected_options"] = json!(names);
        out["selected_option_hashes"] = json!(hashes);
        Ok((body, out))
    }

    async fn deleted_for_me(&self, u: &whatsapp_rust::wacore::types::events::DeleteMessageForMeUpdate) -> Result<()> {
        let mut out = object(json!({"deleted_message_id": u.message_id, "timestamp": rfc3339(u.timestamp.as_secs())}));
        let chat = self.address(&mut out, "chat_id", "chat_lid", &u.chat_jid).await;
        let own = self.dev.info().jid;
        out.insert("sender_display_name".into(), json!(display_name(&self.app, &self.dev, &own, "")));
        out.insert("from".into(), json!(own));
        if let Some(m) = self.app.store.message(&self.dev.id, Some(&chat), &u.message_id)? {
            out.extend(object(json!({
                "original_content": m.content, "original_sender": m.sender, "original_timestamp": rfc3339(m.timestamp), "was_from_me": m.from_me,
            })));
            if !m.media_type.is_empty() {
                out.insert("original_media_type".into(), json!(m.media_type));
                out.insert("original_filename".into(), json!(m.filename));
            }
            self.app.store.delete_message(&self.dev.id, &chat, &u.message_id)?;
        }
        self.publish("message.deleted", Value::Object(out));
        self.notify("CHAT_UPDATED", "Message deleted", json!({"chat_id": chat}));
        Ok(())
    }

    async fn receipt(&self, r: &Receipt) -> Result<()> {
        let (kind, description) = match &r.r#type {
            ReceiptType::Delivered => ("delivered", "means the message was delivered to the device (but the user might not have noticed)."),
            ReceiptType::Sender => ("sender", "sent by your other devices when a message you sent is delivered to them."),
            ReceiptType::Read => ("read", "the user opened the chat and saw the message."),
            ReceiptType::ReadSelf => (
                "read-self",
                "the current user read a message from a different device, and has read receipts disabled in privacy settings.",
            ),
            ReceiptType::Played => (
                "played",
                "the media was played; when the current user played it, it means the media should be removed from all devices.",
            ),
            ReceiptType::PlayedSelf => ("played-self", "the current user opened a view-once media message from a different device."),
            _ => return Ok(()),
        };
        let mut out = self.source(&r.source, "").await;
        let chat = out["chat_id"].as_str().unwrap_or_default().to_owned();
        if r.source.is_from_me {
            // Read on the phone: nothing is unread here any more.
            if matches!(kind, "read" | "read-self") {
                self.app.store.update_chat(&self.dev.id, &chat, ChatField::Unread, 0)?;
            }
        } else if matches!(kind, "delivered" | "read" | "played") {
            for id in &r.message_ids {
                self.app.store.set_status(&self.dev.id, id, kind)?;
            }
        }
        self.notify("CHAT_UPDATED", "Receipt", json!({"chat_id": chat, "ids": r.message_ids, "status": kind}));
        // Every linked device confirms delivery; one confirmation per person is enough.
        let linked = r.source.sender.device != 0;
        let single = matches!(kind, "read" | "played") || (kind == "read-self" && r.source.is_from_me);
        if linked && !single && !self.app.settings().webhook_all_device_receipts {
            return Ok(());
        }
        out.insert("ids".into(), json!(r.message_ids));
        out.insert("receipt_type".into(), json!(kind));
        out.insert("receipt_type_description".into(), json!(description));
        self.publish("message.ack", Value::Object(out));
        Ok(())
    }

    // ---- groups and calls ----

    async fn group(&self, u: &whatsapp_rust::wacore::types::events::GroupUpdate) -> Result<()> {
        let chat = u.group_jid.to_non_ad_string();
        let by = match u.participant_pn.as_ref().or(u.participant.as_ref()) {
            Some(jid) => Some(self.canonical(jid).await),
            None => None,
        };
        let members = match &*u.action {
            GroupChange::Add { participants, .. } => Some(("join", participants)),
            GroupChange::Remove { participants, .. } => Some(("leave", participants)),
            GroupChange::Promote { participants, .. } => Some(("promote", participants)),
            GroupChange::Demote { participants, .. } => Some(("demote", participants)),
            _ => None,
        };
        if let Some((kind, participants)) = members {
            let mut jids = Vec::new();
            for p in participants {
                jids.push(self.canonical(p.phone_number.as_ref().unwrap_or(&p.jid)).await);
            }
            let own = self.dev.info().jid;
            if kind == "join" && jids.contains(&own) {
                let name = self.app.store.chat(&self.dev.id, &chat)?.map(|c| c.name).unwrap_or_default();
                self.publish("group.joined", json!({"chat_id": chat, "type": "join", "jids": [own], "group_name": name}));
            }
            self.publish("group.participants", json!({"chat_id": chat, "type": kind, "jids": jids}));
            return Ok(());
        }
        let (name, fields) = match &*u.action {
            GroupChange::Create { .. } => {
                self.remember_chat(&u.group_jid, &chat, "", u.timestamp.as_secs(), false).await?;
                let name = self.app.store.chat(&self.dev.id, &chat)?.map(|c| c.name).unwrap_or_default();
                self.publish("group.joined", json!({"chat_id": chat, "type": "join", "jids": [self.dev.info().jid], "group_name": name}));
                return Ok(());
            }
            GroupChange::Subject { subject, .. } => {
                self.app.store.touch_chat(&self.dev.id, &chat, subject, 0, false)?;
                ("name", json!({"name": subject, "name_set_by": by}))
            }
            GroupChange::Description { description, .. } => {
                let text = description.clone().unwrap_or_default();
                ("topic", json!({"topic": text, "topic_deleted": text.is_empty(), "topic_set_by": by}))
            }
            GroupChange::Locked { .. } => ("locked", json!({"locked": true})),
            GroupChange::Unlocked => ("locked", json!({"locked": false})),
            GroupChange::Announce => ("announce", json!({"announce": true})),
            GroupChange::NotAnnounce => ("announce", json!({"announce": false})),
            GroupChange::Ephemeral { expiration, .. } => {
                self.app.store.update_chat(&self.dev.id, &chat, ChatField::Ephemeral, (*expiration).into())?;
                ("ephemeral", json!({"disappearing_timer": expiration}))
            }
            GroupChange::MembershipApprovalMode { enabled, .. } => ("join_approval", json!({"join_approval_required": enabled})),
            GroupChange::Invite { code, .. } => ("invite_link", json!({"invite_link": format!("https://chat.whatsapp.com/{code}")})),
            GroupChange::Delete { reason, .. } => ("deleted", json!({"deleted": true, "delete_reason": reason})),
            GroupChange::Suspended => ("suspended", json!({"suspended": true})),
            GroupChange::Unsuspended => ("suspended", json!({"suspended": false})),
            _ => return Ok(()),
        };
        let mut out = object(fields);
        out.extend(object(json!({"chat_id": chat, "changes": [name], "changed_by": by})));
        out.retain(|_, v| !v.is_null());
        self.publish("group.info", Value::Object(out));
        Ok(())
    }

    async fn call(self: &Arc<Self>, call: &IncomingCall) -> Result<()> {
        let ts = call.timestamp.map_or_else(now, |t| t.as_secs());
        let mut out = Map::new();
        let caller = match &call.action {
            CallAction::Offer { caller_pn: Some(pn), .. } => pn,
            action => action.call_creator(),
        };
        let from = self.address(&mut out, "from", "from_lid", caller).await;
        out.insert("call_id".into(), json!(call.action.call_id()));
        let client_info = |out: &mut Map<String, Value>| {
            for (key, value) in [("remote_platform", &call.platform), ("remote_version", &call.version)] {
                if let Some(v) = value {
                    out.insert(key.into(), json!(v));
                }
            }
        };
        let event = match &call.action {
            CallAction::Offer { is_video, group_jid, call_id, .. } => {
                let reject = self.app.settings().auto_reject_call && !call.call_ended;
                let mut rejected = false;
                if reject {
                    let done = tokio::time::timeout(Duration::from_secs(10), self.client.voip().reject(call)).await;
                    rejected = matches!(done, Ok(Ok(())));
                }
                out.insert("auto_rejected".into(), json!(rejected));
                client_info(&mut out);
                if let Some(group) = group_jid {
                    out.insert("group_jid".into(), json!(group.to_non_ad_string()));
                }
                let mut meta = out.clone();
                meta.retain(|k, _| !k.starts_with("from"));
                let push = call.notify.as_deref().unwrap_or_default();
                out.insert("sender_display_name".into(), json!(display_name(&self.app, &self.dev, &from, push)));
                if *is_video {
                    out.insert("video".into(), json!(true));
                }
                let message = Message {
                    chat_jid: from.clone(),
                    id: call_id.clone(),
                    sender: from.clone(),
                    sender_name: push.into(),
                    content: "Incoming call".into(),
                    timestamp: ts,
                    media_type: "call".into(),
                    call_metadata: Value::Object(meta).to_string(),
                    ..Default::default()
                };
                self.remember_chat(caller, &from, push, ts, true).await?;
                self.app.store.save_message(&self.dev.id, &message)?;
                self.notify("CHAT_UPDATED", "Incoming call", json!({"chat_id": from}));
                "call.offer"
            }
            CallAction::Accept { .. } => {
                client_info(&mut out);
                "call.accept"
            }
            CallAction::Reject { .. } => "call.reject",
            CallAction::Terminate { reason, .. } => {
                if let Some(reason) = reason {
                    out.insert("reason".into(), json!(reason));
                }
                "call.terminate"
            }
            _ => return Ok(()),
        };
        if event != "call.offer" {
            out.insert("by".into(), json!(self.canonical(&call.from).await));
        }
        self.publish(event, Value::Object(out));
        Ok(())
    }

    // ---- history sent by the phone after linking ----

    async fn history(&self, sync: &LazyHistorySync) -> Result<()> {
        let dev = &self.dev.id;
        let store = &self.app.store;
        let own = self.dev.info().jid;
        // Older pages asked for later must not overwrite the current state of a chat.
        let on_demand = sync.sync_type() == 6;
        let mut stream = sync.stream();
        let mut count = 0;
        while let Some(conv) = stream.next_conversation()? {
            let Ok(raw) = conv.id.parse::<Jid>() else { continue };
            let chat = self.canonical(&raw).await;
            let mut latest = 0;
            for item in &conv.messages {
                let Some(item) = item.message.as_option() else { continue };
                let (Some(key), Some(msg)) = (item.key.as_option(), item.message.as_option()) else { continue };
                let id = key.id.clone().unwrap_or_default();
                let ts = item.message_timestamp.unwrap_or(0) as i64;
                let from_me = key.from_me == Some(true);
                let sender = if from_me {
                    own.clone()
                } else {
                    let author = key.participant.as_ref().or(item.participant.as_ref()).filter(|p| !p.is_empty());
                    match author.and_then(|p| p.parse::<Jid>().ok()) {
                        Some(jid) => self.canonical(&jid).await,
                        None if raw.server == Server::Group => continue,
                        None => chat.clone(),
                    }
                };
                latest = latest.max(ts);
                if let Some(r) = msg.get_base_message().reaction_message.as_option() {
                    let target = r.key.as_option().and_then(|k| k.id.clone()).unwrap_or_default();
                    store.react(dev, &chat, &target, &sender, r.text.as_deref().unwrap_or_default(), from_me, ts)?;
                    continue;
                }
                let mut record = content::record(msg, &id, &chat, &sender, item.push_name.as_deref().unwrap_or_default(), ts, from_me);
                if id.is_empty() || (record.content.is_empty() && record.media_type.is_empty()) {
                    continue;
                }
                // Polls in old history carry their secret beside the message.
                if let Some(secret) = item.message_secret.as_ref().filter(|_| content::secret(msg).is_none()) {
                    let mut with_secret = msg.clone();
                    with_secret.message_context_info.get_or_insert_default().message_secret = Some(secret.clone());
                    record.raw = protobuf_codec::message_to_vec(&with_secret);
                }
                store.save_message(dev, &record)?;
                for r in &item.reactions {
                    let Some(key) = r.key.as_option() else { continue };
                    let mine = key.from_me == Some(true);
                    let who = match key.participant.as_ref().and_then(|p| p.parse::<Jid>().ok()) {
                        _ if mine => own.clone(),
                        Some(jid) => self.canonical(&jid).await,
                        None => chat.clone(),
                    };
                    let at = r.sender_timestamp_ms.unwrap_or(0) / 1000;
                    store.react(dev, &chat, &id, &who, r.text.as_deref().unwrap_or_default(), mine, at)?;
                }
            }
            if latest == 0 && on_demand {
                continue;
            }
            let name = if jid::is_person(&raw) {
                store.contact(dev, &chat)?.and_then(|c| c.best_name().map(str::to_owned)).or(conv.display_name.clone())
            } else {
                conv.name.clone().or(conv.display_name.clone())
            };
            store.touch_chat(dev, &chat, name.as_deref().unwrap_or_default(), latest, false)?;
            if !on_demand {
                store.update_chat(dev, &chat, ChatField::Archived, i64::from(conv.archived == Some(true)))?;
                store.update_chat(dev, &chat, ChatField::Pinned, i64::from(conv.pinned.unwrap_or(0) > 0))?;
                store.update_chat(dev, &chat, ChatField::MutedUntil, conv.mute_end_time.unwrap_or(0) as i64)?;
                store.update_chat(dev, &chat, ChatField::Unread, conv.unread_count.unwrap_or(0).into())?;
                store.update_chat(dev, &chat, ChatField::Ephemeral, conv.ephemeral_expiration.unwrap_or(0).into())?;
            }
            count += 1;
        }
        let rest = stream.remainder()?;
        for p in &rest.pushnames {
            let (Some(id), Some(name)) = (&p.id, &p.pushname) else { continue };
            let Ok(raw) = id.parse::<Jid>() else { continue };
            let contact = Contact { jid: self.canonical(&raw).await, push_name: name.clone(), ..Default::default() };
            store.save_contact(dev, &contact)?;
        }
        if count > 0 {
            self.notify("HISTORY_SYNCED", &format!("{count} chats received from the phone"), json!({"progress": sync.progress()}));
        }
        Ok(())
    }
}

/// Fetches the media of a message and stores it, returning the path clients can open.
pub async fn download(app: &App, client: &Client, m: &content::MediaRef<'_>) -> Result<String> {
    let data = client.download(m.source, DownloadLimits::new(MAX_DOWNLOAD, MAX_DOWNLOAD)).await?;
    media::save(app, m.filename, m.mimetype, &data).await
}

/// Channel changes made on any device arrive as raw JSON.
fn newsletter_change(payload: &Value) -> Option<(&'static str, Value)> {
    let data = payload.get("data").unwrap_or(payload);
    let id = |v: &Value| v["id"].as_str().map(str::to_owned);
    if let Some(v) = data.get("xwa2_notify_newsletter_on_join") {
        let meta = &v["thread_metadata"];
        let text = |key: &str| meta[key]["text"].as_str().unwrap_or_default().to_owned();
        return Some(("newsletter.joined", json!({"newsletter_id": id(v)?, "name": text("name"), "description": text("description")})));
    }
    if let Some(v) = data.get("xwa2_notify_newsletter_on_leave") {
        return Some(("newsletter.left", json!({"newsletter_id": id(v)?, "role": v["role"].as_str().unwrap_or_default().to_lowercase()})));
    }
    let v = data.get("xwa2_notify_newsletter_on_mute_change")?;
    Some(("newsletter.mute", json!({"newsletter_id": id(v)?, "mute": v["mute"].as_str().unwrap_or_default().to_lowercase()})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_channel_changes() {
        let joined = json!({"data": {"xwa2_notify_newsletter_on_join": {"id": "1@newsletter", "thread_metadata": {"name": {"text": "News"}}}}});
        assert_eq!(newsletter_change(&joined).unwrap().1, json!({"newsletter_id": "1@newsletter", "name": "News", "description": ""}));
        let muted = json!({"xwa2_notify_newsletter_on_mute_change": {"id": "1@newsletter", "mute": "ON"}});
        assert_eq!(newsletter_change(&muted).unwrap(), ("newsletter.mute", json!({"newsletter_id": "1@newsletter", "mute": "on"})));
        assert!(newsletter_change(&json!({"data": {"other": 1}})).is_none());
    }
}
