//! Chats, their stored messages, and labels.

use super::{Args, Reply, page, send, slice};
use crate::{
    app::App,
    device::Device,
    error::{ApiError, Result},
    events::display_name,
    jid::{self, canonical},
    store::{Chat, ChatField, ChatFilter, Message, MessageFilter, now, rfc3339},
};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::Arc};
use whatsapp_rust::{
    MessageId, MessageRef, message_range,
    prelude::*,
    wacore::types::labels::{ChatLabel, ChatLabelsView},
};

const LIST_TYPES: [&str; 6] = ["NONE", "UNREAD", "GROUPS", "FAVORITES", "PREDEFINED", "CUSTOM"];

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, op: &str, args: &Args) -> Result<Reply> {
    match op {
        "chat.list" => list(app, dev, args).await,
        "chat.messages" => messages(app, dev, args).await,
        "label.list" => {
            let (limit, offset) = args.page_or_all()?;
            let labels = labels(dev).await?.labels;
            Ok(Reply::new("Success get labels", slice(labels, limit, offset, |l| label_json(&l))))
        }
        "label.create" => create_label(dev, args).await,
        "label.update" | "label.delete" => change_label(dev, op, args).await,
        "chat.label" => label_chat(dev, args).await,
        _ => act(app, dev, op, args).await,
    }
}

// ---- reading ----

pub fn name(app: &App, dev: &Device, jid: &str, stored: &str) -> String {
    let person = jid.ends_with("@s.whatsapp.net") || jid.ends_with("@lid");
    if person || stored.is_empty() { display_name(app, dev, jid, stored) } else { stored.to_owned() }
}

fn chat_json(app: &App, dev: &Device, c: &Chat, labels: Option<&HashMap<String, Vec<String>>>) -> Value {
    let mut out = json!({
        "jid": c.jid, "name": name(app, dev, &c.jid, &c.name), "last_message_time": rfc3339(c.last_message_time),
        "ephemeral_expiration": c.ephemeral, "created_at": rfc3339(c.created_at), "updated_at": rfc3339(c.updated_at),
        "archived": c.archived, "pinned": c.pinned, "unread_count": c.unread, "muted": c.muted_until < 0 || c.muted_until > now(),
    });
    if let Some(labels) = labels {
        out["labels"] = json!(labels.get(&c.jid).cloned().unwrap_or_default());
    }
    out
}

/// Label IDs per chat, under the address storage uses.
async fn labels_by_chat(dev: &Device) -> Result<HashMap<String, Vec<String>>> {
    let client = dev.client().ok_or_else(|| ApiError::not_ready("this account is not signed in"))?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for m in labels(dev).await?.memberships {
        let chat = match m.chat_jid.to_string().parse::<Jid>() {
            Ok(jid) => canonical(&client, &jid).await.to_string(),
            Err(_) => continue,
        };
        let ids = out.entry(chat).or_default();
        if !ids.contains(&m.label_id) {
            ids.push(m.label_id);
        }
    }
    Ok(out)
}

async fn list(app: &App, dev: &Device, args: &Args) -> Result<Reply> {
    let (limit, offset) = args.page()?;
    let (label, with_labels) = (args.opt("label_id")?, args.flag("include_labels")? && dev.client().is_some());
    let labels = if label.is_empty() && !with_labels { None } else { Some(labels_by_chat(dev).await?) };
    let filter = ChatFilter {
        search: args.opt("search")?,
        has_media: args.flag("has_media")?,
        archived: args.opt_flag("archived")?,
        only: labels.as_ref().filter(|_| !label.is_empty()).map(|by_chat| {
            by_chat.iter().filter(|(_, ids)| ids.contains(&label)).map(|(chat, _)| chat.clone()).collect()
        }),
    };
    let (chats, total) = app.store.chats(&dev.id, &filter, limit, offset)?;
    let shown = labels.as_ref().filter(|_| with_labels);
    let data = chats.iter().map(|c| chat_json(app, dev, c, shown)).collect();
    Ok(Reply::new("Success get chat list", page(data, limit, offset, total)))
}

fn message_json(app: &App, dev: &Device, m: &Message) -> Value {
    let mut out = json!({
        "id": m.id, "chat_jid": m.chat_jid, "sender_jid": m.sender, "sender_display_name": display_name(app, dev, &m.sender, &m.sender_name),
        "content": m.content, "timestamp": rfc3339(m.timestamp), "is_from_me": m.from_me, "media_type": m.media_type,
        "filename": m.filename, "url": m.url, "file_length": m.file_length, "status": m.status,
        "created_at": rfc3339(m.timestamp), "updated_at": rfc3339(m.updated_at),
    });
    for (key, raw) in [("context_metadata", &m.context), ("call_metadata", &m.call_metadata)] {
        if !raw.is_empty() {
            out[key] = json!(raw);
        }
    }
    out
}

/// The address a stored chat is under.
async fn stored_jid(dev: &Device, raw: &str) -> Result<String> {
    let jid = jid::parse(raw)?;
    Ok(match dev.client() {
        Some(client) => canonical(&client, &jid).await,
        None => jid.to_non_ad(),
    }
    .to_string())
}

async fn messages(app: &App, dev: &Device, args: &Args) -> Result<Reply> {
    let (limit, offset) = args.page()?;
    let filter = MessageFilter {
        search: args.opt("search")?,
        start: args.time("start_time")?,
        end: args.time("end_time")?,
        media_only: args.flag("media_only")?,
        from_me: args.opt_flag("is_from_me")?,
    };
    let jid = stored_jid(dev, &args.str("chat_jid")?).await?;
    let labels = if args.flag("include_labels")? && dev.client().is_some() { Some(labels_by_chat(dev).await?) } else { None };
    // A chat without stored messages is an empty chat, not an error.
    let chat = app.store.chat(&dev.id, &jid)?.unwrap_or_else(|| Chat { jid: jid.clone(), ..Default::default() });
    let (found, total) = app.store.messages(&dev.id, &jid, &filter, limit, offset)?;
    let ids: Vec<&str> = found.iter().map(|m| m.id.as_str()).collect();
    let mut reactions: HashMap<String, Vec<Value>> = HashMap::new();
    for (id, sender, emoji, from_me, ts) in app.store.reactions(&dev.id, &jid, &ids)? {
        let name = display_name(app, dev, &sender, "");
        let reaction = json!({"emoji": emoji, "sender_jid": sender, "sender_display_name": name, "is_from_me": from_me, "timestamp": rfc3339(ts)});
        reactions.entry(id).or_default().push(reaction);
    }
    let data = found
        .iter()
        .map(|m| {
            let mut out = message_json(app, dev, m);
            if let Some(list) = reactions.remove(&m.id) {
                out["reactions"] = json!(list);
            }
            out
        })
        .collect();
    let mut results = page(data, limit, offset, total);
    results["chat_info"] = chat_json(app, dev, &chat, labels.as_ref());
    Ok(Reply::new("Success get chat messages", results))
}

// ---- changing a chat ----

async fn act(app: &Arc<App>, dev: &Arc<Device>, op: &str, args: &Args) -> Result<Reply> {
    let raw = args.str("chat_jid")?;
    let asked = jid::parse(&raw)?.to_non_ad();
    match op {
        "chat.delete" => return delete(app, dev, &raw, &asked).await,
        "chat.history" => return history(app, dev, &raw, args).await,
        _ => {}
    }
    // Everything is read before WhatsApp is asked, so a wrong value changes nothing.
    let on = match op {
        "chat.pin" => args.required_flag("pinned")?,
        "chat.archive" => args.required_flag("archived")?,
        "chat.read" => args.required_flag("read")?,
        "chat.mute" => args.required_flag("muted")?,
        "chat.disappearing" => false,
        _ => return Err(ApiError::not_found(format!("unknown action {op}"))),
    };
    let seconds = match (op, args.int("duration_seconds")?.unwrap_or(0), args.int("timer_seconds")?) {
        ("chat.mute", n @ (0 | 28_800 | 604_800), _) => n,
        ("chat.mute", ..) => return Err(ApiError::invalid("duration_seconds must be one of: 28800 (8h), 604800 (1 week), 0 (always)")),
        ("chat.disappearing", _, Some(n @ (0 | 86_400 | 604_800 | 7_776_000))) => n,
        ("chat.disappearing", ..) => {
            return Err(ApiError::invalid("timer_seconds must be one of: 0 (off), 86400 (24h), 604800 (7d), 7776000 (90d)"));
        }
        _ => 0,
    };
    let client = dev.ready()?;
    let to = send::recipient(&client, &raw).await?;
    let chat = canonical(&client, &to).await.to_string();
    let actions = client.chat_actions();
    let mut out = Map::from_iter([("status".to_owned(), json!("success")), ("chat_jid".to_owned(), json!(raw))]);
    let (message, field, value) = match op {
        "chat.pin" => {
            if on { actions.pin_chat(&to).await? } else { actions.unpin_chat(&to).await? }
            out.insert("pinned".into(), json!(on));
            (if on { "Chat pinned successfully" } else { "Chat unpinned successfully" }.to_owned(), ChatField::Pinned, on.into())
        }
        "chat.archive" => {
            let range = range(app, dev, &to, &chat)?;
            if on { actions.archive_chat(&to, range).await? } else { actions.unarchive_chat(&to, range).await? }
            out.insert("archived".into(), json!(on));
            (if on { "Chat archived successfully" } else { "Chat unarchived successfully" }.to_owned(), ChatField::Archived, on.into())
        }
        "chat.read" => {
            actions.mark_chat_as_read(&to, on, range(app, dev, &to, &chat)?).await?;
            out.insert("read".into(), json!(on));
            (format!("Chat marked as {} successfully", if on { "read" } else { "unread" }), ChatField::Unread, i64::from(!on))
        }
        "chat.mute" => {
            let until = now() + seconds;
            match (on, seconds) {
                (false, _) => actions.unmute_chat(&to).await?,
                (true, 0) => actions.mute_chat(&to).await?,
                (true, _) => actions.mute_chat_until(&to, until * 1000).await?,
            }
            out.insert("muted".into(), json!(on));
            if on && seconds > 0 {
                out.insert("duration_seconds".into(), json!(seconds));
                out.insert("muted_until".into(), json!(rfc3339(until)));
            }
            let value = match (on, seconds) {
                (false, _) => 0,
                (true, 0) => -1,
                _ => until,
            };
            (if on { "Chat muted successfully" } else { "Chat unmuted successfully" }.to_owned(), ChatField::MutedUntil, value)
        }
        _ => {
            if to.server == Server::Group {
                client.groups().set_ephemeral(&to, seconds as u32).await?;
            } else {
                client.set_chat_disappearing_timer(to.clone(), seconds as u32).await?;
            }
            out.insert("timer_seconds".into(), json!(seconds));
            let text = if seconds == 0 { "Disappearing messages disabled".into() } else { format!("Disappearing messages set to {seconds} seconds") };
            (text, ChatField::Ephemeral, seconds)
        }
    };
    app.store.update_chat(&dev.id, &chat, field, value)?;
    app.notify(&dev.id, "CHAT_UPDATED", message.clone(), json!({"chat_id": chat}));
    out.insert("message".into(), json!(message));
    Ok(Reply::new(message, Value::Object(out)))
}

/// Tells WhatsApp up to which message the change counts, so newer ones are not affected.
fn range(app: &App, dev: &Device, to: &Jid, chat: &str) -> Result<Option<wa::sync_action_value::SyncActionMessageRange>> {
    let (newest, _) = app.store.messages(&dev.id, chat, &MessageFilter::default(), 1, 0)?;
    let Some(m) = newest.first() else { return Ok(None) };
    let sender: Option<Jid> = if m.from_me || to.server != Server::Group { None } else { m.sender.parse().ok() };
    let key = MessageRef::new(to, MessageId::new(&m.id)?, sender.as_ref(), m.from_me).ok();
    Ok(Some(message_range(m.timestamp, None, key.map(|k| (k, m.timestamp)))))
}

async fn delete(app: &App, dev: &Device, raw: &str, asked: &Jid) -> Result<Reply> {
    if !(jid::is_person(asked) || asked.server == Server::Group) {
        return Err(ApiError::invalid("chat_jid: only private chats and groups can be deleted."));
    }
    let client = dev.ready()?;
    // The chat is taken as named: a lookup could point a deletion at another number.
    let chat = canonical(&client, asked).await.to_string();
    let range = range(app, dev, asked, &chat)?;
    client.chat_actions().delete_chat(asked, false, range).await?;
    app.store.delete_chat(&dev.id, &chat)?;
    app.notify(&dev.id, "CHAT_UPDATED", "Chat deleted", json!({"chat_id": chat}));
    Ok(Reply::new("Chat deleted", json!({"status": "success", "chat_jid": raw})))
}

async fn history(app: &App, dev: &Device, raw: &str, args: &Args) -> Result<Reply> {
    let count = args.int_in("count", 50, 1, 500)?;
    let chat = stored_jid(dev, raw).await?;
    let oldest = app
        .store
        .oldest_message(&dev.id, &chat)?
        .ok_or_else(|| ApiError::invalid("chat has no stored messages yet; nothing to anchor the history sync request on"))?;
    let client = dev.ready()?;
    client.fetch_message_history(&jid::parse(&chat)?, &oldest.id, oldest.from_me, oldest.timestamp * 1000, count as i32).await?;
    let results = json!({
        "status": "requested", "chat_jid": raw, "requested_count": count,
        "anchor_message_id": oldest.id, "anchor_timestamp": rfc3339(oldest.timestamp),
    });
    Ok(Reply::new("History sync requested successfully", results))
}

// ---- labels ----

async fn labels(dev: &Device) -> Result<ChatLabelsView> {
    let client = dev.client().ok_or_else(|| ApiError::not_ready("this account is not signed in"))?;
    let mut view = client.labels().view_all().await?;
    view.labels.retain(|l| l.is_active != Some(false));
    Ok(view)
}

fn list_type(l: &ChatLabel) -> &'static str {
    LIST_TYPES.get(l.list_type.unwrap_or(0) as usize).copied().unwrap_or("OTHER")
}

fn label_json(l: &ChatLabel) -> Value {
    json!({"id": l.id, "name": l.name, "color": l.color.unwrap_or(0), "type": list_type(l)})
}

fn editable(l: &ChatLabel) -> bool {
    matches!(list_type(l), "NONE" | "PREDEFINED" | "CUSTOM")
}

fn label_name(args: &Args) -> Result<String> {
    let name = args.str("name")?.trim().to_owned();
    if name.chars().count() > 100 {
        return Err(ApiError::invalid("name: the length must be no more than 100."));
    }
    Ok(name)
}

async fn create_label(dev: &Device, args: &Args) -> Result<Reply> {
    let name = label_name(args)?;
    if args.int("color")?.is_none() {
        return Err(ApiError::invalid("color: is required."));
    }
    let color = args.int_in("color", 0, 0, 19)? as i32;
    let client = dev.ready()?;
    // IDs of deleted labels stay taken, else their old chats would come back.
    let known = client.labels().view_all().await?;
    let ids = known.labels.iter().map(|l| &l.id).chain(known.memberships.iter().map(|m| &m.label_id));
    let id = ids.filter_map(|id| id.parse::<u64>().ok()).max().unwrap_or(0) + 1;
    client.labels().create_label(&id.to_string(), &name, color).await?;
    Ok(Reply::new("Label created", json!({"id": id.to_string(), "name": name, "color": color, "type": "NONE"})))
}

async fn find_label(dev: &Device, id: &str) -> Result<ChatLabel> {
    labels(dev).await?.labels.into_iter().find(|l| l.id == id).ok_or_else(|| ApiError::not_found("label not found"))
}

async fn change_label(dev: &Device, op: &str, args: &Args) -> Result<Reply> {
    let id = args.str("label_id")?;
    let name = if args.opt("name")?.is_empty() { None } else { Some(label_name(args)?) };
    let color = args.int("color")?.map(|_| args.int_in("color", 0, 0, 19)).transpose()?;
    if op == "label.update" && name.is_none() && color.is_none() {
        return Err(ApiError::invalid("name or color is required"));
    }
    let client = dev.ready()?;
    let mut label = find_label(dev, &id).await?;
    if label.is_immutable == Some(true) || !editable(&label) {
        return Err(ApiError::invalid(format!("label {id} is a built-in WhatsApp list and cannot be changed")));
    }
    if op == "label.delete" {
        client.labels().delete_label(&id).await?;
        return Ok(Reply::new("Label deleted", Value::Null));
    }
    if let Some(name) = name {
        label.name = name;
    }
    if let Some(color) = color {
        label.color = Some(color as i32);
    }
    client.labels().write_label(&label).await?;
    Ok(Reply::new("Label updated", label_json(&label)))
}

async fn label_chat(dev: &Device, args: &Args) -> Result<Reply> {
    let (raw, id, labeled) = (args.str("chat_jid")?, args.str("label_id")?, args.required_flag("labeled")?);
    jid::parse(&raw)?;
    let client = dev.ready()?;
    let label = find_label(dev, &id).await?;
    if !editable(&label) {
        let kind = list_type(&label);
        return Err(ApiError::invalid(format!("label {id} is the built-in WhatsApp list {kind}; chats cannot be labeled with it")));
    }
    let to = send::recipient(&client, &raw).await?;
    if labeled {
        client.labels().add_chat_label(&id, &to).await?;
    } else {
        client.labels().remove_chat_label(&id, &to).await?;
        // The phone may have labelled the same person under the other address.
        if let Ok(Some(entry)) = client.get_lid_pn_entry(&to).await {
            let other = if to.is_lid() { Jid::pn(&*entry.phone_number) } else { Jid::lid(&*entry.lid) };
            client.labels().remove_chat_label(&id, &other).await?;
        }
    }
    let message = if labeled { "Chat labeled successfully" } else { "Chat label removed successfully" };
    Ok(Reply::new(message, json!({"chat_jid": raw, "label_id": id, "labeled": labeled})))
}
