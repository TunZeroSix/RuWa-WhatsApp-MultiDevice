//! Actions on a message that already exists.

use super::{Args, Reply, newsletter, send};
use crate::{
    app::App,
    config::MAX_DOWNLOAD,
    content,
    device::Device,
    error::{ApiError, Result},
    jid::{self, canonical},
    media,
    store::{Message, now, rfc3339},
};
use serde_json::json;
use std::sync::Arc;
use whatsapp_rust::{
    EditOptions, MediaRetryResult, MediaReuploadRequest, MessageId, MessageRef, PinDuration, RevokeType,
    download::{ClientDownloadError, DownloadLimits},
    prelude::*,
    wacore::{
        download::{Downloadable, MediaType},
        types::message::AddressingMode,
    },
    wacore_binary::JidExt,
};

struct Target {
    client: Arc<Client>,
    /// Where WhatsApp delivers, and the same chat as storage knows it.
    to: Jid,
    chat: String,
    id: String,
    stored: Option<Message>,
}

impl Target {
    async fn find(app: &App, dev: &Device, args: &Args) -> Result<Self> {
        let (id, phone) = (args.str("message_id")?, args.str("phone")?);
        jid::parse(&phone)?;
        let client = dev.ready()?;
        let to = send::recipient(&client, &phone).await?;
        let chat = canonical(&client, &to).await.to_string();
        let stored = app.store.message(&dev.id, Some(&chat), &id)?;
        Ok(Self { client, to, chat, id, stored })
    }

    fn message(&self) -> Result<&Message> {
        self.stored.as_ref().ok_or_else(|| ApiError::invalid("message not found for current device and chat"))
    }

    fn sender(&self) -> Result<Option<Jid>> {
        match &self.stored {
            Some(m) if !m.from_me => Ok(Some(m.sender.parse().map_err(|_| ApiError::internal("the sender of this message is unknown"))?)),
            _ => Ok(None),
        }
    }

    fn done(&self, id: &str, text: String) -> Reply {
        send::result(id, format!("{text} (server timestamp: {})", rfc3339(now())))
    }
}

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, action: &str, args: &Args) -> Result<Reply> {
    match action {
        "react" | "revoke" | "delete" | "update" | "read" | "played" | "star" | "unstar" | "pin" | "unpin" | "poll_vote" | "download" => {}
        "forward" => return forward(app, dev, args).await,
        _ => return Err(ApiError::not_found(format!("unknown message action {action}"))),
    }
    // Wrong values are refused before anything reaches WhatsApp.
    let pin = match args.int("duration")? {
        Some(86_400) => PinDuration::Hours24,
        None | Some(604_800) => PinDuration::Days7,
        Some(2_592_000) => PinDuration::Days30,
        Some(_) if action == "pin" => return Err(ApiError::invalid("duration must be 86400 (24h), 604800 (7d) or 2592000 (30d)")),
        Some(_) => PinDuration::Days7,
    };
    if action == "update" {
        check_update(args)?;
    }
    let t = Target::find(app, dev, args).await?;
    let (client, to, id, phone) = (&t.client, &t.to, t.id.as_str(), args.str("phone")?);
    if to.is_newsletter() {
        return on_channel(app, dev, action, args, &t, &phone).await;
    }
    let sender = t.sender()?;
    let target = || MessageRef::new(to, MessageId::new(id)?, sender.as_ref(), sender.is_none()).map_err(ApiError::from);
    match action {
        "react" => {
            // A message that is not stored is taken to be one of our own.
            let sent = client.send_reaction_raw(to, target()?.to_raw_key(), &args.opt("emoji")?).await?;
            Ok(t.done(sent.message_id.as_str(), format!("Reaction sent to {phone}")))
        }
        "revoke" => {
            // Deleting someone else's message works for group admins.
            let kind = match &sender {
                Some(original) => RevokeType::Admin { original_sender: original.clone() },
                None => RevokeType::Sender,
            };
            let sent = client.revoke_message_raw(to, id, kind).await?;
            forget(app, dev, &t)?;
            Ok(t.done(sent.message_id.as_str(), format!("Revoke success {phone}")))
        }
        "delete" => {
            let ts = t.message()?.timestamp;
            client.chat_actions().delete_message_for_me(&target()?, true, Some(ts)).await?;
            forget(app, dev, &t)?;
            Ok(Reply::new("Message deleted successfully", json!({"message_id": id, "status": "Message deleted successfully"})))
        }
        "star" | "unstar" => {
            t.message()?;
            let actions = client.chat_actions();
            let label = if action == "star" {
                actions.star_message(&target()?).await?;
                "Starred message successfully"
            } else {
                actions.unstar_message(&target()?).await?;
                "Unstarred message successfully"
            };
            Ok(Reply::new(label, json!({"message_id": id, "status": label})))
        }
        "pin" | "unpin" => {
            t.message()?;
            let key = target()?.to_raw_key();
            let label = if action == "pin" {
                client.pin_message_raw(to, key, pin).await?;
                "Pin"
            } else {
                client.unpin_message_raw(to, key).await?;
                "Unpin"
            };
            Ok(t.done(id, format!("{label} request sent for message {id}")))
        }
        "read" => {
            if to.server == Server::Group {
                t.message()?;
            }
            client.mark_as_read(to, sender.as_ref().filter(|_| to.server == Server::Group), &[id]).await?;
            Ok(send::result(id, format!("Mark as read success {id}")))
        }
        "played" => {
            let message = t.message()?;
            if !matches!(message.media_type.as_str(), "audio" | "ptt") {
                return Err(ApiError::invalid(format!("message {id} is not an audio message")));
            }
            if message.from_me {
                return Err(ApiError::invalid(format!("message {id} is not an incoming message")));
            }
            client.mark_as_played(to, sender.as_ref().filter(|_| to.server == Server::Group), &[id]).await?;
            Ok(send::result(id, format!("Mark as played success {id}")))
        }
        "update" => update(app, dev, args, &t, &phone).await,
        "poll_vote" => vote(args, &t, sender).await,
        _ => {
            let message = t.message()?;
            let original = message_of(message)?;
            let found = content::media(&original).ok_or_else(|| ApiError::invalid(format!("message {id} does not contain downloadable media")))?;
            let data = fetch(client, to, message, found.source).await?;
            downloaded(app, id, &found, &data).await
        }
    }
}

fn forget(app: &App, dev: &Device, t: &Target) -> Result<()> {
    app.store.delete_message(&dev.id, &t.chat, &t.id)?;
    app.notify(&dev.id, "CHAT_UPDATED", "Message deleted", json!({"chat_id": t.chat}));
    Ok(())
}

fn message_of(message: &Message) -> Result<wa::Message> {
    protobuf_codec::message_decode(&message.raw).map_err(|_| ApiError::internal("the stored message is damaged"))
}

/// Channels keep their own message numbers and have no private actions.
async fn on_channel(app: &Arc<App>, dev: &Arc<Device>, action: &str, args: &Args, t: &Target, phone: &str) -> Result<Reply> {
    let channel = t.client.newsletter();
    match action {
        "react" => {
            let found = newsletter::latest(&t.client, &t.to, &t.id).await?;
            let sent = channel.send_reaction_raw(&t.to, found.server_id, &args.opt("emoji")?).await?;
            Ok(t.done(&sent.to_string(), format!("Reaction sent to {phone}")))
        }
        "revoke" => {
            channel.revoke_message_raw(&t.to, t.id.as_str()).await?;
            forget(app, dev, t)?;
            Ok(t.done(&t.id, format!("Revoke success {phone}")))
        }
        "update" => update(app, dev, args, t, phone).await,
        _ => Err(ApiError::invalid("this action is not available in channels")),
    }
}

// ---- editing ----

fn check_update(args: &Args) -> Result<()> {
    args.str("message")?;
    let (link, kind) = (args.opt("link")?, args.opt("media_type")?);
    if !matches!(kind.as_str(), "" | "image" | "document") {
        return Err(ApiError::invalid("media_type: must be image or document."));
    }
    if !link.trim().is_empty() {
        if !kind.is_empty() {
            return Err(ApiError::invalid("link: cannot be combined with media_type."));
        }
        crate::config::validate_http_url(link.trim()).map_err(|_| ApiError::invalid("link: must be a valid URL"))?;
    }
    Ok(())
}

async fn update(app: &Arc<App>, dev: &Arc<Device>, args: &Args, t: &Target, phone: &str) -> Result<Reply> {
    let (mut text, link, kind) = (args.str("message")?, args.opt("link")?.trim().to_owned(), args.opt("media_type")?);
    // WhatsApp ignores a caption edit of another kind of message, so say so instead.
    if let (false, Some(stored)) = (kind.is_empty(), &t.stored)
        && stored.media_type != kind
    {
        let is = if stored.media_type.is_empty() { "text" } else { &stored.media_type };
        return Err(ApiError::invalid(format!("media_type: message {} is {is}, not {kind}.", t.id)));
    }
    let channel = t.to.is_newsletter();
    let mut edit = wa::Message::default();
    if !link.is_empty() {
        if !contains_link(&text, &link) {
            text = send::link_text(&text, &link);
        }
        edit = send::link_message(app, &t.client, text.clone(), &link, args).await?;
    } else if channel {
        // A channel edit replaces the whole post, so it starts from what is there.
        let original = newsletter::latest(&t.client, &t.to, &t.id).await?;
        edit = original.message.ok_or_else(|| ApiError::invalid("this message was deleted"))?;
        set_text(&mut edit, &text)?;
    } else if kind == "image" {
        edit.image_message.get_or_insert_default().caption = Some(text.clone());
    } else if kind == "document" {
        edit.document_message.get_or_insert_default().caption = Some(text.clone());
    } else {
        edit.conversation = Some(text.clone());
    }
    let id = if channel {
        t.client.newsletter().edit_message_raw(&t.to, t.id.as_str(), edit).await?;
        t.id.clone()
    } else {
        t.client.edit_message_raw(&t.to, t.id.as_str(), edit, EditOptions::default()).await?.message_id.to_string()
    };
    app.store.edit_message(&dev.id, &t.chat, &t.id, &text)?;
    app.notify(&dev.id, "CHAT_UPDATED", "Message edited", json!({"chat_id": t.chat}));
    Ok(t.done(&id, format!("Update message success {phone}")))
}

/// Replaces only the words of a message; pictures and previews stay.
fn set_text(msg: &mut wa::Message, text: &str) -> Result<()> {
    let new = Some(text.to_owned());
    if msg.conversation.is_some() {
        msg.conversation = new;
    } else if let Some(m) = msg.extended_text_message.as_option_mut() {
        if m.matched_text.as_deref().is_some_and(|link| !link.is_empty() && !contains_link(text, link)) {
            // The preview would show a link that is gone.
            *msg = wa::Message::default();
            msg.conversation = new;
        } else {
            m.text = new;
        }
    } else if let Some(m) = msg.image_message.as_option_mut() {
        m.caption = new;
    } else if let Some(m) = msg.video_message.as_option_mut() {
        m.caption = new;
    } else if let Some(m) = msg.document_message.as_option_mut() {
        m.caption = new;
    } else {
        return Err(ApiError::invalid("this message has no text or caption to edit"));
    }
    Ok(())
}

/// Whether the text already shows this exact link, not just a longer one starting with it.
fn contains_link(text: &str, link: &str) -> bool {
    text.match_indices(link).any(|(at, _)| {
        let word = text[..at].rsplit(char::is_whitespace).next().unwrap_or_default();
        let opened = word.is_empty() || word.ends_with(['(', '[', '{', '<', '"', '\'']) && !word.contains("://");
        let rest = text[at + link.len()..].trim_start_matches(|c| ".,;:!?)]}>\"'".contains(c));
        opened && rest.chars().next().is_none_or(char::is_whitespace)
    })
}

// ---- polls ----

fn check_vote(poll: &content::PollInfo, options: &[String]) -> Result<()> {
    if poll.selectable > 0 && options.len() > poll.selectable as usize {
        return Err(ApiError::invalid("too many options selected for this poll"));
    }
    let known = |(i, o): (usize, &String)| poll.options.contains(o) && !options[..i].contains(o);
    if !options.iter().enumerate().all(known) {
        return Err(ApiError::invalid("poll options must be distinct and match the original names"));
    }
    Ok(())
}

async fn vote(args: &Args, t: &Target, sender: Option<Jid>) -> Result<Reply> {
    if !args.map.contains_key("options") {
        return Err(ApiError::invalid("options: is required; send an empty list to withdraw a vote."));
    }
    let options = args.strs("options")?;
    let unknown = || ApiError::invalid("poll not found for current device and chat");
    let original = message_of(t.stored.as_ref().ok_or_else(unknown)?)?;
    check_vote(&content::poll(&original).ok_or_else(unknown)?, &options)?;
    let secret = content::secret(&original).ok_or_else(|| ApiError::invalid("poll secret unavailable for this device"))?;
    let client = &t.client;
    // The vote is locked with the author's address in the form the chat itself uses.
    let by_lid = t.to.server != Server::Group || matches!(client.groups().fetch_metadata(&t.to).await?.addressing_mode, AddressingMode::Lid);
    let me = |lid: bool| if lid { client.lid() } else { client.pn() };
    let creator = match sender {
        None => me(by_lid).or_else(|| me(false)).ok_or_else(|| ApiError::not_ready("you are not logged in"))?.to_non_ad(),
        Some(author) if by_lid => match client.get_lid_pn_entry(&author).await {
            Ok(Some(entry)) => Jid::lid(&*entry.lid),
            _ => author,
        },
        Some(author) => author,
    };
    let sent = client.polls().vote_raw(&t.to, &t.id, &creator, secret, &options).await?;
    Ok(send::result(sent.message_id.as_str(), "Poll vote sent".into()))
}

// ---- media ----

/// The same file at the new address the phone uploaded it to.
struct Moved<'a>(&'a dyn Downloadable, String);

impl Downloadable for Moved<'_> {
    fn direct_path(&self) -> Option<&str> {
        Some(&self.1)
    }
    fn media_key(&self) -> Option<&[u8]> {
        self.0.media_key()
    }
    fn file_enc_sha256(&self) -> Option<&[u8]> {
        None
    }
    fn file_sha256(&self) -> Option<&[u8]> {
        self.0.file_sha256()
    }
    fn file_length(&self) -> Option<u64> {
        self.0.file_length()
    }
    fn app_info(&self) -> MediaType {
        self.0.app_info()
    }
    fn requires_encrypted_hash(&self) -> bool {
        false
    }
}

/// Downloads a file. WhatsApp deletes old files, so the phone is asked for those again.
async fn fetch(client: &Client, chat: &Jid, message: &Message, source: &dyn Downloadable) -> Result<Vec<u8>> {
    let limits = || DownloadLimits::new(MAX_DOWNLOAD, MAX_DOWNLOAD);
    let expired = match client.download(source, limits()).await {
        Err(err @ ClientDownloadError::ReferenceRejected(_)) => err,
        other => return Ok(other?),
    };
    let Some(key) = source.media_key().and_then(|k| <&[u8; 32]>::try_from(k).ok()) else { return Err(expired.into()) };
    let sender: Option<Jid> = if message.from_me { None } else { message.sender.parse().ok() };
    let target = MessageRef::new(chat, MessageId::new(&message.id)?, sender.as_ref(), message.from_me)?;
    match client.media_reupload().request(&MediaReuploadRequest { target, media_key: key }).await {
        Ok(MediaRetryResult::Success { direct_path, .. }) => Ok(client.download(&Moved(source, direct_path), limits()).await?),
        _ => Err(ApiError::new(410, "MEDIA_EXPIRED", "this file is no longer on WhatsApp and the phone did not send it again")),
    }
}

/// Stores a downloaded file and tells where it is.
pub async fn downloaded(app: &App, id: &str, found: &content::MediaRef<'_>, data: &[u8]) -> Result<Reply> {
    let path = media::save(app, found.filename, found.mimetype, data).await?;
    let status = format!("Media downloaded successfully to {path}");
    let results = json!({
        "message_id": id, "status": status, "media_type": found.kind, "mime_type": found.mimetype,
        "filename": path.rsplit('/').next(), "file_path": path, "file_url": format!("{}/{path}", app.cfg.base_path), "file_size": data.len(),
    });
    Ok(Reply::new(status, results))
}

// ---- forwarding ----

/// What a forwarded copy holds: text, or one file.
fn forwardable(message: &Message) -> Result<wa::Message> {
    let refuse = || ApiError::invalid("only text and media messages can be forwarded");
    let original = message_of(message)?;
    if original.is_view_once() {
        return Err(ApiError::invalid("view once messages cannot be forwarded"));
    }
    let base = original.get_base_message();
    let mut copy = if content::media(&original).is_some() || base.conversation.is_some() || base.extended_text_message.is_set() {
        base.prepare_for_forward()
    } else {
        return Err(refuse());
    };
    // Edited since: forward what the chat shows now.
    if !message.content.is_empty() && content::text(&original) != message.content {
        set_text(&mut copy, &message.content).map_err(|_| refuse())?;
    }
    Ok(copy)
}

async fn forward(app: &Arc<App>, dev: &Arc<Device>, args: &Args) -> Result<Reply> {
    let (id, phone) = (args.str("message_id")?, args.str("phone")?);
    let to = jid::parse(&phone)?;
    send::check_duration(args)?;
    let reupload = args.flag("force_reupload")?;
    let stored = app.store.message(&dev.id, None, &id)?.ok_or_else(|| ApiError::not_found(format!("message with ID {id} not found")))?;
    let mut copy = forwardable(&stored)?;
    let has_media = content::media(&copy).is_some();
    if to.is_newsletter() && has_media {
        return Err(ApiError::invalid("sending media to channels is not supported yet; send text, a link or a poll"));
    }
    if !args.opt("scheduled_at")?.trim().is_empty() {
        return crate::schedule::create(app, dev, "forward", args);
    }
    let client = dev.ready()?;
    let to = send::recipient(&client, &phone).await?;
    if reupload && has_media {
        let original = message_of(&stored)?;
        let found = content::media(&original).ok_or_else(|| ApiError::internal("the stored message is damaged"))?;
        let data = fetch(&client, &jid::parse(&stored.chat_jid)?, &stored, found.source).await?;
        let up = send::upload(&client, data, found.source.app_info()).await?;
        macro_rules! moved {
            ($($field:ident)+) => {$(
                if let Some(m) = copy.$field.as_option_mut() {
                    m.url = Some(up.url.clone());
                    m.direct_path = Some(up.direct_path.clone());
                    m.media_key = Some(up.media_key.to_vec());
                    m.file_sha256 = Some(up.file_sha256.to_vec());
                    m.file_enc_sha256 = Some(up.file_enc_sha256.to_vec());
                    m.file_length = Some(up.file_length);
                    m.media_key_timestamp = Some(up.media_key_timestamp);
                }
            )+};
        }
        moved!(image_message video_message ptv_message audio_message document_message sticker_message);
    }
    let extra = send::Extra { message_id: args.message_id.clone(), expiration: send::expiration(app, dev, &client, &to, args).await? };
    let sent = send::deliver(app, dev, &client, &to, copy, extra).await?;
    Ok(send::result(&sent.id, format!("Message forwarded to {phone} (server timestamp: {})", rfc3339(sent.timestamp))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_whole_links_only() {
        let link = "https://example.com";
        for text in [link, "Visit (https://example.com).", "[label](https://example.com)", "a https://example.com, b"] {
            assert!(contains_link(text, link), "{text}");
        }
        for text in ["", "https://example.com.evil", "https://evil.test/(https://example.com)", "xhttps://example.com"] {
            assert!(!contains_link(text, link), "{text}");
        }
    }

    #[test]
    fn checks_votes_against_the_poll() {
        let poll = content::PollInfo { question: "q".into(), options: vec!["a".into(), "b".into(), "c".into()], selectable: 2 };
        let vote = |options: &[&str]| check_vote(&poll, &options.iter().map(|o| (*o).to_owned()).collect::<Vec<_>>());
        assert!(vote(&[]).is_ok() && vote(&["a", "c"]).is_ok());
        assert!(vote(&["a", "a"]).is_err() && vote(&["x"]).is_err() && vote(&["a", "b", "c"]).is_err());
    }

    #[test]
    fn forwards_the_text_the_chat_shows() {
        let stored = |msg: &wa::Message, content: &str| Message { raw: protobuf_codec::message_to_vec(msg), content: content.into(), ..Default::default() };
        let plain = wa::Message::text("old");
        assert_eq!(content::text(&forwardable(&stored(&plain, "new")).unwrap()), "new");
        let mut place = wa::Message::default();
        place.location_message = MessageField::some(Default::default());
        assert!(forwardable(&stored(&place, "x")).is_err());
        let mut once = wa::Message::default();
        once.image_message.get_or_insert_default().view_once = Some(true);
        assert!(forwardable(&stored(&once, "")).unwrap_err().message.contains("view once"));
    }
}
