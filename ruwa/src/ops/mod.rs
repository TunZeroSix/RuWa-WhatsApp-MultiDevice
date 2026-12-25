//! Everything an API caller can do. REST, MCP and the scheduler all come through [`run`], so
//! rules and results are the same whichever way a request arrives.

pub mod chat;
pub mod device;
pub mod group;
pub mod message;
pub mod newsletter;
pub mod preview;
pub mod send;
pub mod user;

use crate::{
    app::App,
    content::hex,
    device::Device,
    error::{ApiError, Result},
    media::{self, File},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// The fields of one request: JSON body, form, query string and path combined.
#[derive(Clone, Debug, Default)]
pub struct Args {
    pub map: Map<String, Value>,
    pub files: HashMap<String, File>,
    /// Sends with the same key reach WhatsApp only once.
    pub idempotency_key: String,
    /// Set by the scheduler, so a repeated attempt is still the same message.
    pub message_id: Option<String>,
}

#[derive(Debug)]
pub struct Reply {
    pub message: String,
    pub results: Value,
}

impl Reply {
    pub fn new(message: impl Into<String>, results: Value) -> Self {
        Self { message: message.into(), results }
    }
}

/// Forms and query strings carry only text, so numbers and booleans may arrive as strings.
impl Args {
    pub fn from_json(value: Value) -> Self {
        Self { map: if let Value::Object(map) = value { map } else { Map::new() }, ..Default::default() }
    }

    pub fn opt(&self, key: &str) -> Result<String> {
        match self.map.get(key) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Number(n)) => Ok(n.to_string()),
            Some(Value::Bool(b)) => Ok(b.to_string()),
            Some(_) => Err(ApiError::invalid(format!("{key}: must be text."))),
        }
    }

    pub fn str(&self, key: &str) -> Result<String> {
        let value = self.opt(key)?;
        if value.trim().is_empty() {
            return Err(ApiError::invalid(format!("{key}: cannot be blank.")));
        }
        Ok(value)
    }

    pub fn opt_flag(&self, key: &str) -> Result<Option<bool>> {
        match self.opt(key)?.trim() {
            "" => Ok(None),
            "true" | "1" | "on" | "yes" => Ok(Some(true)),
            "false" | "0" | "off" | "no" => Ok(Some(false)),
            _ => Err(ApiError::invalid(format!("{key}: must be true or false."))),
        }
    }

    pub fn flag(&self, key: &str) -> Result<bool> {
        Ok(self.opt_flag(key)?.unwrap_or(false))
    }

    pub fn required_flag(&self, key: &str) -> Result<bool> {
        self.opt_flag(key)?.ok_or_else(|| ApiError::invalid(format!("{key}: is required.")))
    }

    pub fn int(&self, key: &str) -> Result<Option<i64>> {
        match self.opt(key)?.trim() {
            "" => Ok(None),
            text => text.parse().map(Some).map_err(|_| ApiError::invalid(format!("{key}: must be a whole number."))),
        }
    }

    pub fn int_in(&self, key: &str, default: i64, min: i64, max: i64) -> Result<i64> {
        let value = self.int(key)?.unwrap_or(default);
        if !(min..=max).contains(&value) {
            return Err(ApiError::invalid(format!("{key}: must be between {min} and {max}.")));
        }
        Ok(value)
    }

    /// (limit, offset) of a list request.
    pub fn page(&self) -> Result<(i64, i64)> {
        Ok((self.int_in("limit", 25, 1, 100)?, self.int_in("offset", 0, 0, i64::MAX)?))
    }

    /// Like [`Args::page`] for lists that come whole unless a limit is given. A limit of 0 means all.
    pub fn page_or_all(&self) -> Result<(i64, i64)> {
        Ok((self.int_in("limit", 0, 0, 100)?, self.int_in("offset", 0, 0, i64::MAX)?))
    }

    /// A list of texts, kept exactly as given. Forms send it as JSON or as a repeated field.
    pub fn strs(&self, key: &str) -> Result<Vec<String>> {
        let parsed;
        let items = match self.map.get(key) {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(items)) => items,
            Some(Value::String(s)) if s.trim().is_empty() => return Ok(Vec::new()),
            Some(Value::String(s)) => match serde_json::from_str(s) {
                Ok(Value::Array(items)) => {
                    parsed = items;
                    &parsed
                }
                _ => return Ok(vec![s.clone()]),
            },
            Some(_) => return Err(ApiError::invalid(format!("{key}: must be a list."))),
        };
        items
            .iter()
            .map(|item| match item {
                Value::String(s) => Ok(s.clone()),
                Value::Number(n) => Ok(n.to_string()),
                _ => Err(ApiError::invalid(format!("{key}: must be a list of texts."))),
            })
            .collect()
    }

    /// Like [`Args::strs`], but one text may hold several values separated by commas.
    pub fn list(&self, key: &str) -> Result<Vec<String>> {
        Ok(self.strs(key)?.iter().flat_map(|s| crate::config::csv(s)).collect())
    }

    /// A date with its time zone, as seconds since 1970.
    pub fn time(&self, key: &str) -> Result<Option<i64>> {
        let raw = self.opt(key)?;
        if raw.trim().is_empty() {
            return Ok(None);
        }
        chrono::DateTime::parse_from_rfc3339(raw.trim())
            .map(|t| Some(t.timestamp()))
            .map_err(|_| ApiError::invalid(format!("{key}: must be a date like 2026-01-31T09:00:00Z.")))
    }

    pub fn file(&self, key: &str) -> Option<&File> {
        self.files.get(key)
    }
}

/// `{data, pagination}` as every list answers.
pub fn page(data: Vec<Value>, limit: i64, offset: i64, total: i64) -> Value {
    json!({"data": data, "pagination": {"limit": limit, "offset": offset, "total": total}})
}

/// One page of a list WhatsApp only gives as a whole; all of it when `limit` is 0.
pub fn slice<T>(items: Vec<T>, limit: i64, offset: i64, view: impl FnMut(T) -> Value) -> Value {
    let total = items.len() as i64;
    let take = if limit == 0 { usize::MAX } else { limit as usize };
    page(items.into_iter().skip(offset as usize).take(take).map(view).collect(), limit, offset, total)
}

/// Runs one action for one account.
pub async fn run(app: &Arc<App>, dev: &Arc<Device>, op: &str, mut args: Args) -> Result<Reply> {
    let (area, action) = op.split_once('.').unwrap_or((op, ""));
    let key = std::mem::take(&mut args.idempotency_key);
    let sends = area == "send" && !action.ends_with("presence") || op == "message.forward";
    let fingerprint = if key.is_empty() || !sends { String::new() } else { fingerprint(op, &args) };
    if !fingerprint.is_empty() {
        if key.len() > 255 {
            return Err(ApiError::invalid("Idempotency-Key must be at most 255 characters"));
        }
        if let Some((message, results)) = app.store.idempotent(&dev.id, &key, &fingerprint)? {
            return Ok(Reply { message, results });
        }
        // The same key always makes the same message, so WhatsApp drops a repeat that got through.
        let own = dev.info().jid;
        let id = hex(&Sha256::digest(format!("{own}\0{key}")))[..18].to_uppercase();
        args.message_id = Some(format!("3EB0{id}"));
    }
    let reply = match area {
        "send" => Box::pin(send::run(app, dev, action, &args)).await,
        "message" => Box::pin(message::run(app, dev, action, &args)).await,
        "chat" | "label" => Box::pin(chat::run(app, dev, op, &args)).await,
        "group" => Box::pin(group::run(app, dev, action, &args)).await,
        "newsletter" => Box::pin(newsletter::run(app, dev, action, &args)).await,
        "user" | "call" => Box::pin(user::run(app, dev, op, &args)).await,
        "schedule" => crate::schedule::run(app, dev, action, &args),
        _ => Err(ApiError::not_found(format!("unknown action {op}"))),
    }?;
    if !fingerprint.is_empty() {
        app.store.remember(&dev.id, &key, &fingerprint, &reply.message, &reply.results)?;
    }
    Ok(reply)
}

fn fingerprint(op: &str, args: &Args) -> String {
    let mut hash = Sha256::new();
    let fields: BTreeMap<_, _> = args.map.iter().collect();
    hash.update(op);
    hash.update(json!(fields).to_string());
    for (name, file) in args.files.iter().collect::<BTreeMap<_, _>>() {
        hash.update(name);
        hash.update(Sha256::digest(&file.data));
    }
    hex(&hash.finalize())
}

/// The upload or address a media request carries: exactly one of `kind` and `kind_url`.
pub fn check_source(args: &Args, kind: &str, max: u64) -> Result<()> {
    let label = format!("{}{}", kind[..1].to_uppercase(), &kind[1..]);
    let url = args.opt(&format!("{kind}_url"))?;
    match (args.file(kind), url.trim()) {
        (Some(_), url) if !url.is_empty() => Err(ApiError::invalid(format!("cannot provide both {label} file and {label}URL"))),
        (Some(file), _) if file.data.is_empty() => Err(ApiError::invalid(format!("{kind}: file is empty."))),
        (Some(file), _) if file.data.len() as u64 > max => {
            Err(ApiError::invalid(format!("{label} exceeds the configured size limit of {} MB", max / 1_000_000)))
        }
        (Some(_), _) => Ok(()),
        (None, "") => Err(ApiError::invalid(format!("either {label} or {label}URL must be provided"))),
        (None, url) => crate::config::validate_http_url(url)
            .map(|_| ())
            .map_err(|_| ApiError::invalid(format!("{label}URL must be a valid URL"))),
    }
}

pub async fn source(app: &App, args: &Args, kind: &str, max: u64) -> Result<File> {
    match args.file(kind) {
        Some(file) => Ok(file.clone()),
        None => media::fetch(app, &args.str(&format!("{kind}_url"))?, max).await,
    }
}

pub struct Route {
    pub method: &'static str,
    pub path: &'static str,
    pub op: &'static str,
    pub summary: &'static str,
    /// Accepted fields; `*` marks required ones and `@` file uploads.
    pub fields: &'static str,
}

const fn r(method: &'static str, path: &'static str, op: &'static str, summary: &'static str, fields: &'static str) -> Route {
    Route { method, path, op, summary, fields }
}

/// The REST API. The server registers these, and the dashboard builds its reference from them.
#[rustfmt::skip]
pub const ROUTES: &[Route] = &[
    r("GET", "/app/info", "app.info", "Version and limits", ""),
    r("GET", "/app/metrics", "app.metrics", "Health of the server", ""),
    r("GET", "/app/routes", "app.routes", "This list", ""),
    r("GET", "/app/settings", "app.settings", "Settings in use", ""),
    r("PATCH", "/app/settings", "app.settings_update", "Change settings", "auto_reply auto_mark_read auto_reject_call auto_download_media ignore_status_media webhook_urls webhook_secret webhook_events webhook_ignore_jids webhook_headers webhook_insecure_skip_verify webhook_device_merge_global webhook_include_outgoing webhook_all_device_receipts webhook_max_attempts webhook_timeout_seconds presence_on_connect proxy timezone mcp_enabled"),
    r("POST", "/app/settings/reset", "app.settings_reset", "Go back to the startup settings", ""),

    r("GET", "/devices", "device.list", "List accounts", ""),
    r("POST", "/devices", "device.add", "Add an account", "device_id display_name proxy_url webhook_url webhook_secret webhook_events webhook_headers webhook_insecure_skip_verify"),
    r("GET", "/devices/{device_id}", "device.info", "One account", ""),
    r("PATCH", "/devices/{device_id}", "device.rename", "Rename an account", "display_name"),
    r("DELETE", "/devices/{device_id}", "device.remove", "Unlink and delete an account", ""),
    r("GET", "/devices/{device_id}/login", "device.login", "Sign in with a QR code", ""),
    r("POST", "/devices/{device_id}/login/code", "device.login_code", "Sign in with a pairing code", "phone*"),
    r("POST", "/devices/{device_id}/logout", "device.logout", "Unlink the number, keep the account", ""),
    r("POST", "/devices/{device_id}/reconnect", "device.reconnect", "Reconnect", ""),
    r("GET", "/devices/{device_id}/status", "device.status", "Connection state", ""),
    r("GET", "/devices/{device_id}/passkey", "device.passkey", "Passkey step of a sign-in", ""),
    r("POST", "/devices/{device_id}/passkey/response", "device.passkey_response", "Answer the passkey challenge", "id* rawId* type* response*"),
    r("POST", "/devices/{device_id}/passkey/confirm", "device.passkey_confirm", "Confirm the passkey code", ""),
    r("GET", "/devices/{device_id}/webhook", "device.webhook", "Webhook of an account", ""),
    r("PATCH", "/devices/{device_id}/webhook", "device.webhook_update", "Change the webhook of an account", "webhook_url webhook_secret webhook_events webhook_headers webhook_insecure_skip_verify"),
    r("GET", "/devices/{device_id}/proxy", "device.proxy", "Proxy of an account", ""),
    r("PUT", "/devices/{device_id}/proxy", "device.proxy_update", "Change the proxy of an account", "proxy_url"),
    r("POST", "/devices/{device_id}/proxy/check", "device.proxy_check", "Test a proxy", "proxy_url"),

    r("POST", "/send/message", "send.text", "Send text", "phone* message* reply_message_id mentions duration is_forwarded background_color text_color font allow_reshare scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/image", "send.image", "Send a picture", "phone* image@ image_url caption view_once compress hd reply_message_id mentions duration is_forwarded allow_reshare scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/file", "send.file", "Send a document", "phone* file@ file_url caption reply_message_id mentions duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/video", "send.video", "Send a video", "phone* video@ video_url caption view_once compress hd gif_playback as_note reply_message_id mentions duration is_forwarded allow_reshare scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/audio", "send.audio", "Send audio or a voice note", "phone* audio@ audio_url ptt reply_message_id duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/sticker", "send.sticker", "Send a sticker", "phone* sticker@ sticker_url reply_message_id duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/contact", "send.contact", "Send a contact card", "phone* contact_name* contact_phone* duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/link", "send.link", "Send a link with a preview", "phone* link* caption* preview_title preview_description preview_thumbnail_url duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/location", "send.location", "Send a location", "phone* latitude* longitude* name address duration is_forwarded scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/poll", "send.poll", "Send a poll", "phone* question* options* max_answer* duration scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/send/interactive", "send.interactive", "Send buttons or a carousel (experimental)", "phone* body* footer buttons cards"),
    r("POST", "/send/presence", "send.presence", "Appear online or offline", "type*"),
    r("POST", "/send/chat-presence", "send.chat_presence", "Show typing or recording", "phone* action*"),
    r("GET", "/send/schedules", "schedule.list", "List scheduled messages", "status search message_type limit offset"),
    r("GET", "/send/schedules/{schedule_id}", "schedule.get", "One scheduled message", ""),
    r("POST", "/send/schedules/{schedule_id}/pause", "schedule.pause", "Pause", ""),
    r("POST", "/send/schedules/{schedule_id}/resume", "schedule.resume", "Resume", ""),
    r("POST", "/send/schedules/{schedule_id}/cancel", "schedule.cancel", "Cancel", ""),

    r("POST", "/message/{message_id}/reaction", "message.react", "React with an emoji", "phone* emoji"),
    r("POST", "/message/{message_id}/revoke", "message.revoke", "Delete for everyone", "phone*"),
    r("POST", "/message/{message_id}/delete", "message.delete", "Delete for me", "phone*"),
    r("POST", "/message/{message_id}/update", "message.update", "Edit", "phone* message* link media_type"),
    r("POST", "/message/{message_id}/read", "message.read", "Mark as read", "phone*"),
    r("POST", "/message/{message_id}/played", "message.played", "Mark a voice note as played", "phone*"),
    r("POST", "/message/{message_id}/star", "message.star", "Star", "phone*"),
    r("POST", "/message/{message_id}/unstar", "message.unstar", "Remove the star", "phone*"),
    r("POST", "/message/{message_id}/pin", "message.pin", "Pin in the chat", "phone* duration"),
    r("POST", "/message/{message_id}/unpin", "message.unpin", "Unpin", "phone*"),
    r("POST", "/message/{message_id}/forward", "message.forward", "Forward", "phone* duration force_reupload scheduled_at timezone recurrence weekdays day_of_month end_at occurrence_limit"),
    r("POST", "/message/{message_id}/poll-vote", "message.poll_vote", "Vote in a poll", "phone* options*"),
    r("GET", "/message/{message_id}/download", "message.download", "Download media", "phone*"),

    r("GET", "/chats", "chat.list", "List chats", "search has_media archived label_id include_labels limit offset"),
    r("GET", "/chat/{chat_jid}/messages", "chat.messages", "Messages of a chat", "search start_time end_time media_only is_from_me include_labels limit offset"),
    r("POST", "/chat/{chat_jid}/pin", "chat.pin", "Pin or unpin", "pinned*"),
    r("POST", "/chat/{chat_jid}/archive", "chat.archive", "Archive or unarchive", "archived*"),
    r("POST", "/chat/{chat_jid}/read", "chat.read", "Mark as read or unread", "read*"),
    r("POST", "/chat/{chat_jid}/mute", "chat.mute", "Mute or unmute", "muted* duration_seconds"),
    r("POST", "/chat/{chat_jid}/disappearing", "chat.disappearing", "Disappearing messages", "timer_seconds*"),
    r("POST", "/chat/{chat_jid}/history", "chat.history", "Ask the phone for older messages", "count"),
    r("POST", "/chat/{chat_jid}/label", "chat.label", "Add or remove a label", "label_id* labeled*"),
    r("POST", "/chat/{chat_jid}/delete", "chat.delete", "Delete the chat", ""),
    r("GET", "/labels", "label.list", "List labels", "limit offset"),
    r("POST", "/labels", "label.create", "Create a label", "name* color*"),
    r("PATCH", "/labels/{label_id}", "label.update", "Change a label", "name color"),
    r("DELETE", "/labels/{label_id}", "label.delete", "Delete a label", ""),

    r("GET", "/user/info", "user.info", "About a person", "phone*"),
    r("GET", "/user/avatar", "user.avatar", "Profile picture", "phone* is_preview is_community"),
    r("POST", "/user/avatar", "user.avatar_update", "Change your picture", "avatar@"),
    r("DELETE", "/user/avatar", "user.avatar_delete", "Remove your picture", ""),
    r("POST", "/user/about", "user.about", "Change your about text", "about*"),
    r("POST", "/user/pushname", "user.pushname", "Change your name", "push_name*"),
    r("GET", "/user/my/privacy", "user.privacy", "Privacy settings", ""),
    r("POST", "/user/my/privacy", "user.privacy_update", "Change a privacy setting", "setting* value*"),
    r("GET", "/user/my/groups", "user.groups", "Your groups", "search participants limit offset"),
    r("GET", "/user/my/newsletters", "user.newsletters", "Your channels", "limit offset"),
    r("GET", "/user/my/contacts", "user.contacts", "Your contacts", "limit offset"),
    r("GET", "/user/my/contacts/detailed", "user.contacts_detailed", "Your contacts with every name", "limit offset"),
    r("GET", "/user/my/blocklist", "user.blocklist", "Blocked people", "limit offset"),
    r("GET", "/user/check", "user.check", "Is a number on WhatsApp", "phone*"),
    r("GET", "/user/lid", "user.lid", "Private ID of a number", "phone*"),
    r("GET", "/user/business-profile", "user.business", "Business profile", "phone*"),
    r("POST", "/user/presence/subscribe", "user.presence_subscribe", "Get online updates of a person", "phone*"),
    r("POST", "/user/block", "user.block", "Block", "phone*"),
    r("POST", "/user/unblock", "user.unblock", "Unblock", "phone*"),
    r("POST", "/call/reject", "call.reject", "Reject a call", "caller_jid* call_id*"),

    r("POST", "/group", "group.create", "Create a group", "title* participants*"),
    r("GET", "/group/info", "group.info", "About a group", "group_id*"),
    r("GET", "/group/info-from-link", "group.info_from_link", "About a group behind a link", "link*"),
    r("POST", "/group/join-with-link", "group.join", "Join with a link", "link*"),
    r("POST", "/group/leave", "group.leave", "Leave", "group_id*"),
    r("GET", "/group/participants", "group.participants", "Members", "group_id* limit offset"),
    r("GET", "/group/participants/export", "group.export", "Members as a CSV file", "group_id*"),
    r("POST", "/group/participants", "group.add", "Add members", "group_id* participants* send_invite invite_caption"),
    r("POST", "/group/participants/remove", "group.remove", "Remove members", "group_id* participants*"),
    r("POST", "/group/participants/promote", "group.promote", "Make admins", "group_id* participants*"),
    r("POST", "/group/participants/demote", "group.demote", "Remove admins", "group_id* participants*"),
    r("GET", "/group/participant-requests", "group.requests", "People asking to join", "group_id* limit offset"),
    r("POST", "/group/participant-requests/approve", "group.approve", "Let people in", "group_id* participants*"),
    r("POST", "/group/participant-requests/reject", "group.reject", "Turn people down", "group_id* participants*"),
    r("POST", "/group/photo", "group.photo", "Change or remove the picture", "group_id* photo@ photo_url"),
    r("POST", "/group/name", "group.name", "Rename", "group_id* name*"),
    r("POST", "/group/topic", "group.topic", "Change the description", "group_id* topic"),
    r("POST", "/group/locked", "group.locked", "Only admins edit the group", "group_id* locked*"),
    r("POST", "/group/announce", "group.announce", "Only admins write", "group_id* announce*"),
    r("POST", "/group/member-add-mode", "group.member_add_mode", "Who may add members", "group_id* member_add_mode*"),
    r("POST", "/group/join-approval", "group.join_approval", "Admins approve new members", "group_id* join_approval*"),
    r("GET", "/group/invite-link", "group.invite_link", "Invite link", "group_id* reset"),

    r("POST", "/newsletter/create", "newsletter.create", "Create a channel", "name* description"),
    r("POST", "/newsletter/follow", "newsletter.follow", "Follow", "newsletter_id*"),
    r("POST", "/newsletter/unfollow", "newsletter.unfollow", "Unfollow", "newsletter_id*"),
    r("POST", "/newsletter/mute", "newsletter.mute", "Mute", "newsletter_id*"),
    r("POST", "/newsletter/unmute", "newsletter.unmute", "Unmute", "newsletter_id*"),
    r("GET", "/newsletter/info", "newsletter.info", "About a channel", "newsletter_id invite"),
    r("GET", "/newsletter/directory", "newsletter.directory", "Find channels", "view search_text country_codes categories limit cursor"),
    r("GET", "/newsletter/messages", "newsletter.messages", "Messages of a channel", "newsletter_id* count before"),
    r("GET", "/newsletter/message-updates", "newsletter.message_updates", "New reactions and views", "newsletter_id* after* count since"),
    r("GET", "/newsletter/messages/{server_id}/download", "newsletter.download", "Download channel media", "newsletter_id*"),
    r("GET", "/newsletter/live-updates", "newsletter.live_list", "Channels with live updates", "limit offset"),
    r("POST", "/newsletter/live-updates", "newsletter.live_start", "Start live updates", "newsletter_id*"),
    r("DELETE", "/newsletter/live-updates", "newsletter.live_stop", "Stop live updates", "newsletter_id*"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_from_json_and_forms() {
        let a = Args::from_json(json!({
            "n": "7", "yes": "true", "one": "a,b", "json": "[\"x, y\", 2]", "list": ["1, 2", "3"], "at": "2026-01-01T07:00:00+07:00", "o": {}
        }));
        assert_eq!((a.int("n").unwrap(), a.flag("yes").unwrap()), (Some(7), true));
        assert_eq!(a.strs("one").unwrap(), ["a,b"]);
        assert_eq!(a.strs("json").unwrap(), ["x, y", "2"]);
        assert_eq!(a.list("list").unwrap(), ["1", "2", "3"]);
        assert_eq!(a.time("at").unwrap(), Some(1_767_225_600));
        assert!(a.str("missing").is_err() && a.str("o").is_err() && a.int("one").is_err() && a.int_in("n", 1, 1, 5).is_err());
    }

    #[test]
    fn routes_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for r in ROUTES {
            assert!(seen.insert((r.method, r.path)), "{} {}", r.method, r.path);
        }
    }

    #[test]
    fn media_needs_exactly_one_source() {
        let check = |a: &Args| check_source(a, "image", 3).map_err(|e| e.message);
        let mut args = Args::default();
        assert_eq!(check(&args).unwrap_err(), "either Image or ImageURL must be provided");
        args.files.insert("image".into(), File { data: "abc".into(), ..Default::default() });
        assert!(check(&args).is_ok());
        args.map.insert("image_url".into(), json!("https://x.test/a.png"));
        assert_eq!(check(&args).unwrap_err(), "cannot provide both Image file and ImageURL");
        args.files.clear();
        assert!(check(&args).is_ok());
        args.map.insert("image_url".into(), json!("file:///etc/passwd"));
        assert_eq!(check(&args).unwrap_err(), "ImageURL must be a valid URL");
    }
}
