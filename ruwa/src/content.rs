//! Turns a WhatsApp protobuf message into the text, media details and webhook fields clients see.

use crate::store::Message;
use serde_json::{Map, Value, json};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::download::Downloadable;

pub struct MediaRef<'a> {
    pub kind: &'static str,
    pub mimetype: &'a str,
    pub caption: &'a str,
    pub filename: &'a str,
    pub url: &'a str,
    pub length: u64,
    pub source: &'a dyn Downloadable,
}

/// The downloadable part of a message, if it has one.
pub fn media(msg: &wa::Message) -> Option<MediaRef<'_>> {
    let m = msg.get_base_message();
    macro_rules! found {
        ($x:expr, $kind:expr, $caption:expr, $filename:expr) => {
            return Some(MediaRef {
                kind: $kind,
                mimetype: $x.mimetype.as_deref().unwrap_or_default(),
                caption: $caption,
                filename: $filename,
                url: $x.url.as_deref().unwrap_or_default(),
                length: $x.file_length.unwrap_or(0),
                source: $x,
            })
        };
    }
    if let Some(x) = m.image_message.as_option() {
        found!(x, "image", x.caption.as_deref().unwrap_or_default(), "");
    }
    if let Some(x) = m.video_message.as_option() {
        found!(x, "video", x.caption.as_deref().unwrap_or_default(), "");
    }
    if let Some(x) = m.ptv_message.as_option() {
        found!(x, "video_note", x.caption.as_deref().unwrap_or_default(), "");
    }
    if let Some(x) = m.audio_message.as_option() {
        found!(x, if x.ptt == Some(true) { "ptt" } else { "audio" }, "", "");
    }
    if let Some(x) = m.document_message.as_option() {
        found!(x, "document", x.caption.as_deref().unwrap_or_default(), x.file_name.as_deref().unwrap_or_default());
    }
    if let Some(x) = m.sticker_message.as_option() {
        found!(x, "sticker", "", "");
    }
    None
}

pub struct PollInfo {
    pub question: String,
    pub options: Vec<String>,
    pub selectable: u32,
}

pub fn poll(msg: &wa::Message) -> Option<PollInfo> {
    let m = msg.get_base_message();
    let p = [&m.poll_creation_message, &m.poll_creation_message_v2, &m.poll_creation_message_v3]
        .into_iter()
        .find_map(|p| p.as_option())?;
    Some(PollInfo {
        question: p.name.clone().unwrap_or_default(),
        options: p.options.iter().filter_map(|o| o.option_name.clone()).collect(),
        selectable: p.selectable_options_count.unwrap_or(0),
    })
}

pub fn option_hash(name: &str) -> String {
    hex(&whatsapp_rust::wacore::poll::compute_option_hash(name))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn poll_json(kind: &str, id: &str, p: &PollInfo) -> Value {
    let options: Vec<Value> = p.options.iter().map(|o| json!({"name": o, "hash": option_hash(o)})).collect();
    json!({"type": kind, "poll_id": id, "question": p.question, "options": options, "selectable_options_count": p.selectable})
}

/// First telephone number of a vCard.
pub fn vcard_phone(vcard: &str) -> String {
    vcard
        .lines()
        .find(|l| {
            let upper = l.to_ascii_uppercase();
            upper.starts_with("TEL") || upper.contains(".TEL")
        })
        .and_then(|l| l.split_once(':'))
        .map(|(_, phone)| phone.trim().to_owned())
        .unwrap_or_default()
}

fn contact_summary(name: &str, phone: &str) -> String {
    match (name, phone) {
        ("", "") => "Contact shared".into(),
        (name, "") => format!("👤 {name}"),
        ("", phone) => format!("👤 {phone}"),
        (name, phone) => format!("👤 {name} ({phone})"),
    }
}

/// One readable line for a message: its text, caption or a short summary.
pub fn text(msg: &wa::Message) -> String {
    let m = msg.get_base_message();
    if let Some(text) = m.text_content().or_else(|| m.get_caption()).filter(|t| !t.is_empty()) {
        return text.to_owned();
    }
    if let Some(m) = media(m) {
        return m.caption.to_owned();
    }
    if let Some(p) = poll(m) {
        return format!("Poll: {}", p.question);
    }
    if let Some(c) = m.contact_message.as_option() {
        return contact_summary(c.display_name.as_deref().unwrap_or(""), &vcard_phone(c.vcard.as_deref().unwrap_or("")));
    }
    if let Some(list) = m.contacts_array_message.as_option() {
        return format!("👤 {} contacts", list.contacts.len());
    }
    if let Some(l) = m.location_message.as_option() {
        return location_summary(l.name.as_deref(), l.degrees_latitude, l.degrees_longitude);
    }
    if let Some(l) = m.live_location_message.as_option() {
        return location_summary(l.caption.as_deref(), l.degrees_latitude, l.degrees_longitude);
    }
    if let Some(r) = m.list_response_message.as_option() {
        return r.title.clone().unwrap_or_default();
    }
    if let Some(r) = m.template_button_reply_message.as_option() {
        return r.selected_display_text.clone().unwrap_or_default();
    }
    if let Some(i) = m.interactive_message.as_option() {
        return i.body.as_option().and_then(|b| b.text.clone()).unwrap_or_default();
    }
    if let Some(i) = m.interactive_response_message.as_option() {
        return i.body.as_option().and_then(|b| b.text.clone()).unwrap_or_default();
    }
    if let Some(g) = m.group_invite_message.as_option() {
        return g.caption.clone().filter(|c| !c.is_empty()).or(g.group_name.clone()).unwrap_or_default();
    }
    if let Some(l) = m.list_message.as_option() {
        return l.description.clone().or(l.title.clone()).unwrap_or_default();
    }
    if let Some(b) = m.buttons_message.as_option() {
        return b.content_text.clone().unwrap_or_default();
    }
    String::new()
}

fn location_summary(name: Option<&str>, lat: Option<f64>, lng: Option<f64>) -> String {
    let at = format!("{:.6}, {:.6}", lat.unwrap_or(0.0), lng.unwrap_or(0.0));
    match name.filter(|n| !n.is_empty()) {
        Some(name) => format!("📍 {name} ({at})"),
        None => format!("📍 {at}"),
    }
}

/// Webhook fields for everything except media, which depends on whether it was downloaded.
pub fn payload(msg: &wa::Message, id: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let base = msg.get_base_message();
    let body = text(msg);
    if !body.is_empty() {
        out.insert("body".into(), json!(body));
    }
    if let Some(ctx) = base.context_info() {
        if let Some(quoted) = ctx.stanza_id.as_ref().filter(|s| !s.is_empty()) {
            out.insert("replied_to_id".into(), json!(quoted));
            if let Some(q) = ctx.quoted_message.as_option() {
                out.insert("quoted_body".into(), json!(text(q)));
            }
            if let Some(author) = ctx.participant.as_ref().filter(|p| !p.is_empty()) {
                out.insert("replied_to_sender".into(), json!(author));
            }
        }
        if !ctx.mentioned_jid.is_empty() {
            out.insert("mentions".into(), json!(ctx.mentioned_jid));
        }
        if ctx.non_jid_mentions.unwrap_or(0) > 0 {
            out.insert("mentions_everyone".into(), json!(true));
        }
    }
    if msg.is_view_once() {
        out.insert("view_once".into(), json!(true));
    }
    if base.is_forwarded() {
        out.insert("forwarded".into(), json!(true));
    }
    if let Some(a) = base.album_message.as_option() {
        out.insert(
            "album".into(),
            json!({"expected_image_count": a.expected_image_count.unwrap_or(0), "expected_video_count": a.expected_video_count.unwrap_or(0)}),
        );
    }
    if let Some((kind, picked)) = selection(base) {
        out.insert("selection".into(), json!({"kind": kind, "text": body, "selected_id": picked}));
        out.entry("body").or_insert_with(|| json!(format!("Selected option {picked}")));
    }
    if let Some(p) = poll(msg) {
        out.insert("poll".into(), poll_json("creation", id, &p));
    }
    if let Some(c) = base.contact_message.as_option() {
        out.insert("contact".into(), contact_json(c));
    }
    if let Some(list) = base.contacts_array_message.as_option() {
        out.insert("contacts_array".into(), Value::Array(list.contacts.iter().map(contact_json).collect()));
    }
    if let Some(l) = base.location_message.as_option() {
        let mut loc = json!({"latitude": l.degrees_latitude, "longitude": l.degrees_longitude});
        for (key, value) in [("name", &l.name), ("address", &l.address), ("url", &l.url)] {
            if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
                loc[key] = json!(v);
            }
        }
        out.insert("location".into(), loc);
    }
    if let Some(l) = base.live_location_message.as_option() {
        out.insert(
            "live_location".into(),
            json!({"latitude": l.degrees_latitude, "longitude": l.degrees_longitude, "accuracy_in_meters": l.accuracy_in_meters, "caption": l.caption}),
        );
    }
    out
}

/// The row or button a person tapped.
fn selection(m: &wa::Message) -> Option<(&'static str, String)> {
    if let Some(r) = m.list_response_message.as_option() {
        return Some(("list", r.single_select_reply.as_option()?.selected_row_id.clone()?));
    }
    if let Some(r) = m.buttons_response_message.as_option() {
        return Some(("buttons", r.selected_button_id.clone()?));
    }
    if let Some(r) = m.template_button_reply_message.as_option() {
        return Some(("template", r.selected_id.clone()?));
    }
    use wa::message::interactive_response_message::InteractiveResponseMessage as Reply;
    let reply = m.interactive_response_message.as_option()?;
    let Some(Reply::NativeFlowResponseMessage(flow)) = &reply.interactive_response_message else { return None };
    let params: Value = serde_json::from_str(flow.params_json.as_deref()?).ok()?;
    Some(("interactive", params["id"].as_str()?.to_owned()))
}

/// The key that opens votes on a poll.
pub fn secret(msg: &wa::Message) -> Option<&[u8]> {
    let own = msg.message_context_info.as_option();
    own.or(msg.get_base_message().message_context_info.as_option()).and_then(|c| c.message_secret.as_deref())
}

/// A message as it is stored, whether it was received, sent here or imported.
pub fn record(msg: &wa::Message, id: &str, chat: &str, sender: &str, name: &str, ts: i64, from_me: bool) -> Message {
    let media = media(msg);
    let media = media.as_ref();
    Message {
        chat_jid: chat.into(),
        id: id.into(),
        sender: sender.into(),
        sender_name: name.into(),
        content: text(msg),
        timestamp: ts,
        from_me,
        media_type: media.map_or("", |m| m.kind).into(),
        filename: media.map_or("", |m| m.filename).into(),
        url: media.map_or("", |m| m.url).into(),
        file_length: media.map_or(0, |m| m.length),
        context: context(msg),
        raw: protobuf_codec::message_to_vec(msg),
        status: if from_me { "sent" } else { "" }.into(),
        ..Default::default()
    }
}

fn contact_json(c: &wa::message::ContactMessage) -> Value {
    let vcard = c.vcard.clone().unwrap_or_default();
    json!({"display_name": c.display_name, "phone_number": vcard_phone(&vcard), "vcard": vcard})
}

/// What a reply quotes and whom it mentions, kept with the stored message.
pub fn context(msg: &wa::Message) -> String {
    const KEPT: [&str; 6] = ["replied_to_id", "quoted_body", "replied_to_sender", "mentions", "forwarded", "view_once"];
    let kept: Map<String, Value> = payload(msg, "").into_iter().filter(|(k, _)| KEPT.contains(&k.as_str())).collect();
    if kept.is_empty() { String::new() } else { Value::Object(kept).to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plain_text_and_replies() {
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("Q1".into());
        ctx.participant = Some("1@s.whatsapp.net".into());
        ctx.quoted_message = MessageField::some(wa::Message::text("before"));
        let msg = wa::Message::text_with_context("after", ctx);
        assert_eq!(text(&msg), "after");
        let p = payload(&msg, "M1");
        assert_eq!((&p["replied_to_id"], &p["quoted_body"], &p["body"]), (&json!("Q1"), &json!("before"), &json!("after")));
    }

    #[test]
    fn describes_a_contact_card() {
        let mut contact = wa::message::ContactMessage::default();
        contact.display_name = Some("Ann".into());
        contact.vcard = Some("BEGIN:VCARD\nVERSION:3.0\nFN:Ann\nTEL;type=CELL;waid=62811:+62811\nEND:VCARD".into());
        let mut msg = wa::Message::default();
        msg.contact_message = MessageField::some(contact);
        assert_eq!(text(&msg), "👤 Ann (+62811)");
        assert_eq!(payload(&msg, "M")["contact"]["phone_number"], "+62811");
    }

    #[test]
    fn option_hash_matches_the_documented_value() {
        assert_eq!(option_hash("Pizza"), "f12958816a49adfa2c6c8de8dd2144c163e92c5e375de964d533187c7d236c36");
    }
}
