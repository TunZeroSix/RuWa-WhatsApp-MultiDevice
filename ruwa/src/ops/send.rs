//! Sending: checks the request, builds the WhatsApp message, waits for WhatsApp to accept it and
//! stores it.

use super::{Args, Reply, check_source, preview, source};
use crate::{
    app::App,
    config::{MAX_FILE, MAX_IMAGE, MAX_VIDEO, validate_http_url},
    content,
    device::Device,
    error::{ApiError, Result},
    jid::{self, canonical, is_status},
    media,
    store::{now, rfc3339},
    webhook,
};
use rand::Rng;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};
use whatsapp_rust::{
    MessageId, NodeBuilder, NodeFilter, SendOptions, SendRequest, StatusPrivacySetting, StatusSendOptions,
    media as wa_media,
    prelude::*,
    wacore::{download::MediaType, request::InfoQuery},
    wacore_binary::{JidExt, NodeContent},
    waproto::whatsapp::message::{
        extended_text_message::{FontType, PreviewType},
        interactive_message::{self as im, InteractiveMessage as Payload},
    },
};

#[derive(Default)]
pub struct Extra {
    /// Reused by retries, so WhatsApp recognises a repeat.
    pub message_id: Option<String>,
    pub expiration: Option<u32>,
}

pub struct Sent {
    pub id: String,
    pub timestamp: i64,
}

// ---- recipients ----

/// Finds the address WhatsApp delivers to. Unknown numbers are looked up first, because some
/// countries write a number in more than one way.
pub async fn recipient(client: &Client, raw: &str) -> Result<Jid> {
    let to = jid::parse(raw)?.to_non_ad();
    if !to.is_pn() {
        return Ok(to);
    }
    if client.get_lid_pn_entry(&to).await.ok().flatten().is_some() {
        return Ok(to);
    }
    let found = client.contacts().is_on_whatsapp(std::slice::from_ref(&to)).await?;
    match found.into_iter().find(|r| r.is_registered) {
        Some(r) => Ok(r.pn_jid.unwrap_or(r.jid).to_non_ad()),
        None => Err(ApiError::jid(format!("Phone {} is not on whatsapp", to.user))),
    }
}

/// People who may see a status, following the privacy choice made on the phone.
async fn status_audience(app: &App, dev: &Device, client: &Client) -> Result<(Vec<Jid>, StatusPrivacySetting)> {
    let query = InfoQuery::get(
        "status",
        Jid::new("", Server::Pn),
        Some(NodeContent::Nodes(vec![NodeBuilder::new("privacy").build()])),
    );
    let answer = client.send_iq(query).await?;
    let unknown = || ApiError::internal("WhatsApp did not say who may see your status, so it was not posted");
    let lists = answer.get().get_optional_child("privacy").and_then(|p| p.children()).ok_or_else(unknown)?;
    let chosen = lists.iter().find(|l| l.tag() == "list" && l.attrs().optional_bool("default")).ok_or_else(unknown)?;
    let named: HashSet<String> = chosen.get_children_by_tag("user").filter_map(|u| u.attrs().optional_jid("jid")).map(|j| j.to_non_ad_string()).collect();
    let kind = chosen.attrs().optional_string("type").map(|k| k.to_string()).unwrap_or_default();
    if kind == "whitelist" {
        return Ok((named.iter().filter_map(|j| j.parse().ok()).collect(), StatusPrivacySetting::AllowList));
    }
    let setting = match kind.as_str() {
        "contacts" => StatusPrivacySetting::Contacts,
        "blacklist" => StatusPrivacySetting::DenyList,
        _ => return Err(unknown()),
    };
    let (contacts, _) = app.store.contacts(&dev.id, i64::MAX, 0)?;
    let people = contacts
        .iter()
        // Someone who only wrote once is not a saved contact.
        .filter(|c| !c.full_name.is_empty() && !named.contains(&c.jid) && !named.contains(&c.lid))
        .filter_map(|c| c.jid.parse::<Jid>().ok())
        .filter(jid::is_person)
        .collect();
    Ok((people, setting))
}

// ---- delivery ----

/// Sends one message, waits until WhatsApp accepts or refuses it, and stores it.
pub async fn deliver(app: &Arc<App>, dev: &Arc<Device>, client: &Arc<Client>, to: &Jid, msg: wa::Message, extra: Extra) -> Result<Sent> {
    let id = extra.message_id.unwrap_or_else(|| {
        let random: [u8; 9] = rand::rng().random();
        format!("3EB0{}", content::hex(&random).to_uppercase())
    });
    let own = dev.info().jid;
    let accepted = client.wait_for_node(NodeFilter::tag("ack").attr("class", "message").attr("id", &id));
    let message_id = MessageId::new(&id)?;
    let sent = if is_status(to) {
        let (people, setting) = status_audience(app, dev, client).await?;
        if people.is_empty() {
            return Err(ApiError::invalid("none of your saved contacts may see your status yet"));
        }
        let options = StatusSendOptions::default().with_message_id(message_id).with_privacy(setting);
        client.status().send_raw(msg, &people, options).await?
    } else {
        let mut options = SendOptions::default().with_message_id(message_id);
        options.ephemeral_expiration = extra.expiration.filter(|e| *e > 0);
        client.send(SendRequest::new(to, msg).with_options(options)).await?
    };
    // Sending only hands the message over; the answer says whether WhatsApp took it.
    let answer = match tokio::time::timeout(Duration::from_secs(30), accepted).await {
        Ok(Ok(node)) => node,
        _ => {
            let mut err = ApiError::new(504, "GATEWAY_TIMEOUT", "WhatsApp did not confirm the message in time; it may still arrive");
            err.results = Some(json!({"message_id": id}));
            return Err(err);
        }
    };
    if let Some(code) = answer.get().attrs().optional_string("error") {
        return Err(if code == "463" {
            ApiError::new(429, "WA_REACHOUT_TIMELOCK", "WhatsApp currently restricts this account from writing to new people")
        } else {
            ApiError::internal(format!("WhatsApp refused the message (code {code})"))
        });
    }
    let ts = answer.get().attrs().optional_unix_time("t").unwrap_or_else(now);
    let chat = canonical(client, to).await.to_string();
    let record = content::record(&sent.message, &id, &chat, &own, "", ts, true);
    // It is already on its way: a storage problem must not make the caller send it again.
    let stored = app.store.touch_chat(&dev.id, &chat, "", ts, false).and_then(|()| app.store.save_message(&dev.id, &record));
    if let Err(err) = stored {
        log::error!("{}: message {id} was sent but could not be stored: {err}", dev.id);
    }
    app.notify(&dev.id, "CHAT_UPDATED", "Message sent", json!({"chat_id": chat}));
    if app.settings().webhook_include_outgoing {
        let mut out = content::payload(&sent.message, &id);
        let fields = json!({"id": id, "chat_id": chat, "from": own, "timestamp": rfc3339(ts), "is_from_me": true, "source": "api"});
        out.extend(fields.as_object().cloned().unwrap_or_default());
        webhook::publish(app, dev, "message", out);
    }
    Ok(Sent { id, timestamp: ts })
}

// ---- checks ----

pub fn check_duration(args: &Args) -> Result<Option<u32>> {
    match args.int("duration")? {
        None => Ok(None),
        Some(n @ (0 | 86_400 | 604_800 | 7_776_000)) => Ok(Some(n as u32)),
        Some(_) => Err(ApiError::invalid("duration must be one of: 0 (no expiry), 86400 (24h), 604800 (7d), 7776000 (90d)")),
    }
}

fn color(raw: &str) -> Result<Option<u32>> {
    if raw.is_empty() {
        return Ok(None);
    }
    raw.strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .map(|rgb| Some(0xff00_0000 | rgb))
        .ok_or_else(|| ApiError::invalid("status colors must use #RRGGBB"))
}

fn font(raw: &str) -> Result<Option<FontType>> {
    Ok(Some(match raw.to_ascii_uppercase().as_str() {
        "" => return Ok(None),
        "SYSTEM" => FontType::SYSTEM,
        "SYSTEM_TEXT" => FontType::SYSTEM_TEXT,
        "FB_SCRIPT" => FontType::FB_SCRIPT,
        "SYSTEM_BOLD" => FontType::SYSTEM_BOLD,
        "MORNINGBREEZE_REGULAR" => FontType::MORNINGBREEZE_REGULAR,
        "CALISTOGA_REGULAR" => FontType::CALISTOGA_REGULAR,
        "EXO2_EXTRABOLD" => FontType::EXO2_EXTRABOLD,
        "COURIERPRIME_BOLD" => FontType::COURIERPRIME_BOLD,
        _ => return Err(ApiError::invalid("unknown status font")),
    }))
}

fn coordinate(args: &Args, key: &str, max: f64) -> Result<f64> {
    let value: f64 = args.str(key)?.trim().parse().map_err(|_| ApiError::invalid(format!("{key}: must be a valid {key}.")))?;
    if !(-max..=max).contains(&value) {
        return Err(ApiError::invalid(format!("{key}: must be a valid {key}.")));
    }
    Ok(value)
}

/// Everything that can be checked without WhatsApp. Scheduled messages are refused here, not
/// hours later when they are due.
pub fn check(kind: &str, args: &Args) -> Result<()> {
    let to = jid::parse(&args.str("phone")?)?;
    if !matches!(to.server, Server::Pn | Server::Lid | Server::Group | Server::Newsletter) && !is_status(&to) {
        return Err(ApiError::jid(format!("cannot send to {to}")));
    }
    check_duration(args)?;
    if args.flag("allow_reshare")? && !is_status(&to) {
        return Err(ApiError::invalid("allow_reshare is only supported when phone is status@broadcast"));
    }
    for mention in args.list("mentions")? {
        if mention != "@everyone" {
            jid::parse(mention.trim_start_matches('@'))
                .map_err(|_| ApiError::invalid(format!("mention {mention}: phone number must be in international format")))?;
        }
    }
    if to.is_newsletter() && matches!(kind, "image" | "video" | "audio" | "file" | "sticker") {
        // The WhatsApp library only uploads encrypted media, which channels cannot show.
        return Err(ApiError::invalid("sending media to channels is not supported yet; send text, a link or a poll"));
    }
    match kind {
        "text" => {
            args.str("message")?;
            let (back, front, face) = (args.opt("background_color")?, args.opt("text_color")?, args.opt("font")?);
            if !(back.is_empty() && front.is_empty() && face.is_empty()) && !is_status(&to) {
                return Err(ApiError::invalid("text styling requires phone status@broadcast"));
            }
            color(&back)?;
            color(&front)?;
            font(&face)?;
        }
        "image" => check_source(args, "image", MAX_IMAGE)?,
        "sticker" => check_source(args, "sticker", MAX_IMAGE)?,
        "file" => check_source(args, "file", MAX_FILE)?,
        "audio" => check_source(args, "audio", MAX_FILE)?,
        "video" => {
            check_source(args, "video", MAX_VIDEO)?;
            if args.flag("as_note")? {
                if !args.opt("caption")?.is_empty() || args.flag("view_once")? || args.flag("gif_playback")? {
                    return Err(ApiError::invalid("as_note cannot be combined with caption, view_once or gif_playback"));
                }
                if is_status(&to) {
                    return Err(ApiError::invalid("as_note is not supported for channels or status"));
                }
            }
        }
        "contact" => {
            args.str("contact_name")?;
            let phone = jid::parse(&args.str("contact_phone")?).map_err(|e| ApiError::invalid(format!("contact {e}")))?;
            if !phone.is_pn() {
                return Err(ApiError::invalid("contact_phone: must be a phone number."));
            }
        }
        "link" => {
            args.str("caption")?;
            validate_http_url(&args.str("link")?).map_err(|_| ApiError::invalid("link: must be a valid URL"))?;
            if args.opt("preview_title")?.chars().count() > 512 {
                return Err(ApiError::invalid("preview_title: the length must be no more than 512."));
            }
            if args.opt("preview_description")?.chars().count() > 2048 {
                return Err(ApiError::invalid("preview_description: the length must be no more than 2048."));
            }
            let thumbnail = args.opt("preview_thumbnail_url")?;
            if !thumbnail.is_empty() {
                validate_http_url(&thumbnail).map_err(|_| ApiError::invalid("preview_thumbnail_url: must be a valid URL"))?;
            }
        }
        "location" => {
            coordinate(args, "latitude", 90.0)?;
            coordinate(args, "longitude", 180.0)?;
        }
        "poll" => {
            args.str("question")?;
            let options = args.strs("options")?;
            if options.len() < 2 || options.len() > 12 || options.iter().any(|o| o.trim().is_empty()) {
                return Err(ApiError::invalid("options: a poll needs 2 to 12 options that are not blank."));
            }
            if options.iter().collect::<HashSet<_>>().len() != options.len() {
                return Err(ApiError::invalid("options should be unique"));
            }
            args.int_in("max_answer", 0, 1, options.len() as i64)?;
        }
        "interactive" => {
            if to.is_newsletter() || is_status(&to) {
                return Err(ApiError::invalid("interactive messages require a user or group recipient"));
            }
            check_interactive(args)?;
        }
        _ => {}
    }
    Ok(())
}

// ---- replies, mentions and timers ----

/// `@628123` in a text is a mention. `@everyone` is one too when asked for.
fn mentioned(text: &str, listed: &[String]) -> Vec<String> {
    let digits = |part: &str| part.chars().take_while(char::is_ascii_digit).collect::<String>();
    let mut all: Vec<String> = text.split('@').skip(1).map(digits).filter(|d| !d.is_empty()).collect();
    all.extend(listed.iter().map(|m| if m == "@everyone" { m.clone() } else { m.trim_start_matches('@').to_owned() }));
    let mut seen = HashSet::new();
    all.retain(|m| seen.insert(m.clone()));
    all
}

async fn mention_jids(client: &Client, to: &Jid, wanted: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut unknown = Vec::new();
    for mention in wanted {
        if mention == "@everyone" {
            if to.server == Server::Group
                && let Ok(group) = client.groups().fetch_metadata(to).await
            {
                out.extend(group.participants.iter().map(|p| p.jid.to_non_ad_string()));
            }
        } else if let Ok(jid) = jid::parse(&mention) {
            if jid.is_pn() && client.get_lid_pn_entry(&jid).await.ok().flatten().is_none() {
                unknown.push(jid);
            } else {
                out.push(jid.to_non_ad_string());
            }
        }
    }
    if !unknown.is_empty() {
        let contacts = client.contacts();
        let lookup = contacts.is_on_whatsapp(&unknown);
        match tokio::time::timeout(Duration::from_secs(10), lookup).await {
            Ok(Ok(found)) => out.extend(found.into_iter().filter(|r| r.is_registered).map(|r| r.pn_jid.unwrap_or(r.jid).to_non_ad_string())),
            // A mention only tags someone, so a failed lookup keeps it as typed.
            _ => out.extend(unknown.iter().map(|j| j.to_string())),
        }
    }
    let mut seen = HashSet::new();
    out.retain(|m| seen.insert(m.clone()));
    out
}

/// What the message answers, whom it mentions, and how it was passed on.
async fn context(app: &App, dev: &Device, client: &Client, to: &Jid, args: &Args, text: &str) -> Result<wa::ContextInfo> {
    let mut ctx = wa::ContextInfo::default();
    ctx.mentioned_jid = mention_jids(client, to, mentioned(text, &args.list("mentions")?)).await;
    if args.flag("is_forwarded")? {
        ctx.is_forwarded = Some(true);
        ctx.forwarding_score = Some(100);
    }
    if args.flag("allow_reshare")? {
        ctx.feature_eligibilities.get_or_insert_default().can_be_reshared = Some(true);
    }
    let reply = args.opt("reply_message_id")?;
    if reply.is_empty() {
        return Ok(ctx);
    }
    let Some(quoted) = app.store.message(&dev.id, None, &reply)? else {
        log::warn!("{}: the message to answer is not stored, sending without a quote", dev.id);
        return Ok(ctx);
    };
    let chat = canonical(client, to).await.to_string();
    let elsewhere = quoted.chat_jid != chat;
    if elsewhere && !quoted.chat_jid.ends_with("@g.us") {
        // Quoting one private chat in another would show its content to someone else.
        log::warn!("{}: the message to answer is from another private chat, sending without a quote", dev.id);
        return Ok(ctx);
    }
    let original = protobuf_codec::message_decode(&quoted.raw).ok().filter(|m| content::text(m) == quoted.content);
    ctx.stanza_id = Some(reply);
    ctx.participant = Some(quoted.sender);
    ctx.quoted_message = match original {
        Some(m) if !quoted.raw.is_empty() => MessageField::from_box(m.prepare_for_quote()),
        // Edited since: quote what the chat shows now.
        _ => MessageField::some(wa::Message::text(quoted.content)),
    };
    if elsewhere {
        ctx.remote_jid = Some(quoted.chat_jid);
    }
    Ok(ctx)
}

/// The timer given in the request, else the one the chat uses.
pub async fn expiration(app: &App, dev: &Device, client: &Client, to: &Jid, args: &Args) -> Result<Option<u32>> {
    if let Some(given) = check_duration(args)? {
        return Ok(Some(given));
    }
    let chat = canonical(client, to).await.to_string();
    Ok(app.store.chat(&dev.id, &chat)?.map(|c| c.ephemeral))
}

// ---- building ----

pub async fn upload(client: &Client, data: Vec<u8>, kind: MediaType) -> Result<whatsapp_rust::upload::UploadResponse> {
    client
        .upload(data, kind, Default::default())
        .await
        .map_err(|e| ApiError::new(500, "UPLOAD_MEDIA_ERROR", format!("failed to upload media: {e}")))
}

/// Text with a preview card. A custom preview never reads the linked page.
pub async fn link_message(app: &App, client: &Client, text: String, link: &str, args: &Args) -> Result<wa::Message> {
    let mut page = preview::Page { title: args.opt("preview_title")?, description: args.opt("preview_description")?, image: None };
    let thumbnail = args.opt("preview_thumbnail_url")?;
    let custom = !thumbnail.is_empty();
    if !custom && page.title.is_empty() && page.description.is_empty() {
        page = preview::fetch(app, link).await.unwrap_or_else(|err| {
            log::warn!("sending a link without a preview: {err}");
            Default::default()
        });
    }
    if custom {
        page.image = Some(thumbnail);
    }
    let picture = match &page.image {
        Some(url) => media::fetch(app, url, MAX_IMAGE).await.and_then(|f| media::prepare_image(&f.data, true, false)),
        None => Err(ApiError::invalid("no picture")),
    };
    let mut out = wa::message::ExtendedTextMessage::default();
    out.text = Some(text);
    out.matched_text = Some(link.into());
    out.title = Some(page.title);
    out.description = Some(page.description);
    out.preview_type = Some(PreviewType::NONE);
    match picture {
        Ok(picture) => {
            out.jpeg_thumbnail = Some(picture.thumbnail);
            if let Ok(up) = upload(client, picture.data, MediaType::LinkThumbnail).await {
                out.thumbnail_direct_path = Some(up.direct_path);
                out.thumbnail_sha256 = Some(up.file_sha256.to_vec());
                out.thumbnail_enc_sha256 = Some(up.file_enc_sha256.to_vec());
                out.media_key = Some(up.media_key.to_vec());
                out.media_key_timestamp = Some(up.media_key_timestamp);
                out.thumbnail_width = Some(picture.width);
                out.thumbnail_height = Some(picture.height);
            }
        }
        Err(err) if custom => return Err(ApiError::invalid(format!("preview thumbnail: {err}"))),
        Err(_) => {}
    }
    let mut msg = wa::Message::default();
    msg.extended_text_message = MessageField::some(out);
    Ok(msg)
}

pub fn link_text(caption: &str, link: &str) -> String {
    format!("{}\n{}", caption.trim(), link.trim()).trim().to_owned()
}

fn text_message(args: &Args) -> Result<wa::Message> {
    let mut text = wa::message::ExtendedTextMessage::default();
    text.text = Some(args.str("message")?);
    text.background_argb = color(&args.opt("background_color")?)?;
    text.text_argb = color(&args.opt("text_color")?)?;
    text.font = font(&args.opt("font")?)?;
    let mut msg = wa::Message::default();
    msg.extended_text_message = MessageField::some(text);
    Ok(msg)
}

fn contact_message(args: &Args) -> Result<wa::Message> {
    let phone = jid::parse(&args.str("contact_phone")?)?.user.to_string();
    let name = args.str("contact_name")?.trim().to_owned();
    // A line break or semicolon in the name would start another field of the card.
    let safe = name.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,").replace(['\r', '\n'], " ");
    let mut card = wa::message::ContactMessage::default();
    card.vcard = Some(format!("BEGIN:VCARD\nVERSION:3.0\nN:;{safe};;;\nFN:{safe}\nTEL;type=CELL;waid={phone}:+{phone}\nEND:VCARD"));
    card.display_name = Some(name);
    let mut msg = wa::Message::default();
    msg.contact_message = MessageField::some(card);
    Ok(msg)
}

fn location_message(args: &Args) -> Result<wa::Message> {
    let mut place = wa::message::LocationMessage::default();
    place.degrees_latitude = Some(coordinate(args, "latitude", 90.0)?);
    place.degrees_longitude = Some(coordinate(args, "longitude", 180.0)?);
    place.name = Some(args.opt("name")?).filter(|n| !n.is_empty());
    place.address = Some(args.opt("address")?).filter(|a| !a.is_empty());
    let mut msg = wa::Message::default();
    msg.location_message = MessageField::some(place);
    Ok(msg)
}

fn poll_message(args: &Args) -> Result<wa::Message> {
    let options = args.strs("options")?;
    let count = args.int_in("max_answer", 0, 1, options.len() as i64)? as u32;
    let mut poll = wa::message::PollCreationMessage::default();
    poll.name = Some(args.str("question")?);
    poll.options = options
        .into_iter()
        .map(|name| {
            let mut option = wa::message::poll_creation_message::Option::default();
            option.option_name = Some(name);
            option
        })
        .collect();
    poll.selectable_options_count = Some(count);
    let mut msg = wa::Message::default();
    // Official apps use the third version for polls with a single answer.
    if count == 1 {
        msg.poll_creation_message_v3 = MessageField::some(poll);
    } else {
        msg.poll_creation_message = MessageField::some(poll);
    }
    let secret: [u8; 32] = rand::rng().random();
    msg.message_context_info.get_or_insert_default().message_secret = Some(secret.to_vec());
    Ok(msg)
}

async fn media_message(app: &App, client: &Client, kind: &str, args: &Args) -> Result<(wa::Message, &'static str)> {
    let caption = Some(args.opt("caption")?).filter(|c| !c.is_empty());
    let view_once = args.flag("view_once")?.then_some(true);
    let (compress, hd) = (args.flag("compress")?, args.flag("hd")?);
    match kind {
        "image" => {
            let file = source(app, args, "image", MAX_IMAGE).await?;
            let picture = media::prepare_image(&file.data, compress, hd)?;
            let up = upload(client, picture.data, MediaType::Image).await?;
            let mut options = wa_media::ImageOptions::default();
            options.caption = caption;
            options.mimetype = Some(picture.mime.into());
            options.jpeg_thumbnail = Some(picture.thumbnail);
            let mut msg = wa_media::image_message(up, options);
            let image = msg.image_message.get_or_insert_default();
            image.width = Some(picture.width);
            image.height = Some(picture.height);
            image.view_once = view_once;
            Ok((msg, "Image sent to"))
        }
        "video" => {
            let file = source(app, args, "video", MAX_VIDEO).await?;
            if !media::sniff(&file.data).is_some_and(|m| m.starts_with("video/")) {
                return Err(ApiError::invalid("your video type is not allowed. please use mp4/mkv/avi/x-msvideo"));
            }
            let video = media::prepare_video(&file.data, compress, hd).await?;
            let up = upload(client, video.data, MediaType::Video).await?;
            let mut options = wa_media::VideoOptions::default();
            options.caption = caption;
            options.mimetype = Some(video.mime);
            options.jpeg_thumbnail = Some(video.thumbnail);
            options.duration_seconds = Some(video.seconds);
            options.gif_playback = args.flag("gif_playback")?.then_some(true);
            let mut msg = wa_media::video_message(up, options);
            let clip = msg.video_message.get_or_insert_default();
            clip.width = Some(video.width);
            clip.height = Some(video.height);
            clip.view_once = view_once;
            Ok((msg, "Video sent to"))
        }
        "audio" => {
            let ptt = args.flag("ptt")?;
            let file = source(app, args, "audio", MAX_FILE).await?;
            let mime = media::sniff(&file.data).map_or_else(|| media::guess_mime(&file), str::to_owned);
            if !mime.starts_with("audio/") && !matches!(mime.as_str(), "video/mp4" | "video/webm" | "application/ogg") {
                return Err(ApiError::invalid("your audio type is not allowed. please use aac, amr, flac, m4a, mp3, ogg or wav"));
            }
            let audio = media::prepare_audio(&file, ptt).await?;
            let up = upload(client, audio.data, MediaType::Audio).await?;
            let mut options = wa_media::AudioOptions::default();
            options.mimetype = Some(audio.mime);
            options.duration_seconds = Some(audio.seconds);
            options.ptt = Some(ptt);
            options.waveform = audio.waveform;
            Ok((wa_media::audio_message(up, options), "Send audio success"))
        }
        "file" => {
            let file = source(app, args, "file", MAX_FILE).await?;
            let mime = media::guess_mime(&file);
            let name = if file.name.is_empty() { format!("file.{}", media::extension(&mime)) } else { file.name.clone() };
            let mut options = wa_media::DocumentOptions::default();
            options.caption = caption;
            options.jpeg_thumbnail = media::document_thumbnail(&mime, &file.data);
            options.mimetype = Some(mime);
            options.title = Some(name.clone());
            options.file_name = Some(name);
            let up = upload(client, file.data.to_vec(), MediaType::Document).await?;
            Ok((wa_media::document_message(up, options), "Document sent to"))
        }
        _ => {
            let file = source(app, args, "sticker", MAX_IMAGE).await?;
            let made = media::prepare_sticker(&file.data).await?;
            let up = upload(client, made.data, MediaType::Sticker).await?;
            let mut sticker = wa::message::StickerMessage::default();
            sticker.url = Some(up.url);
            sticker.direct_path = Some(up.direct_path);
            sticker.media_key = Some(up.media_key.to_vec());
            sticker.file_sha256 = Some(up.file_sha256.to_vec());
            sticker.file_enc_sha256 = Some(up.file_enc_sha256.to_vec());
            sticker.file_length = Some(up.file_length);
            sticker.media_key_timestamp = Some(up.media_key_timestamp);
            sticker.mimetype = Some("image/webp".into());
            sticker.width = Some(made.width);
            sticker.height = Some(made.height);
            sticker.is_animated = Some(made.animated);
            let mut msg = wa::Message::default();
            msg.sticker_message = MessageField::some(sticker);
            Ok((msg, if made.animated { "Animated sticker sent to" } else { "Sticker sent to" }))
        }
    }
}

// ---- interactive messages ----

fn objects(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn check_buttons(buttons: &[Value], card: bool) -> Result<()> {
    let bad = |text: &str| Err(ApiError::invalid(text));
    if buttons.is_empty() || buttons.len() > 10 {
        return bad("each message/card needs 1–10 buttons");
    }
    for button in buttons {
        let params = &button["params"];
        if !params.is_object() || params.to_string().len() > 16_384 {
            return bad("button params must be a JSON object (max 16384 bytes)");
        }
        let name = field(button, "name");
        let required: &[&str] = match name {
            "quick_reply" => &["display_text", "id"],
            "cta_url" => &["display_text", "url"],
            "cta_call" => &["display_text", "phone_number"],
            "cta_copy" => &["display_text", "copy_code"],
            "single_select" => {
                let sections = objects(params.get("sections"));
                if sections.is_empty() {
                    return bad("single_select requires sections");
                }
                for section in &sections {
                    let rows = objects(section.get("rows"));
                    if rows.is_empty() {
                        return bad("single_select sections require nonempty rows");
                    }
                    if rows.iter().any(|row| ["id", "title"].iter().any(|k| field(row, k).trim().is_empty())) {
                        return bad("single_select rows require nonempty string id and title");
                    }
                }
                &["title"]
            }
            "send_location" if buttons.len() == 1 && !card => &[],
            "send_location" => return bad("send_location must be the only button in a non-carousel message"),
            _ => return Err(ApiError::invalid(format!("unsupported button name {name:?}"))),
        };
        if let Some(key) = required.iter().find(|k| field(params, k).trim().is_empty()) {
            return Err(ApiError::invalid(format!("button params requires string {key}")));
        }
        if name == "cta_url" && validate_http_url(field(params, "url")).is_err() {
            return bad("cta_url requires an absolute HTTP(S) URL");
        }
    }
    Ok(())
}

fn card_image(card: &Value) -> Result<Option<media::File>> {
    let raw = field(card, "image_base64");
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > 2_800_000 {
        return Err(ApiError::invalid("card image exceeds 2 MB"));
    }
    let file = media::from_base64(raw, "card").map_err(|_| ApiError::invalid("card image must be base64 JPEG or PNG"))?;
    if !matches!(media::sniff(&file.data), Some("image/jpeg" | "image/png")) {
        return Err(ApiError::invalid("card image must be JPEG/PNG up to 4096 pixels per side"));
    }
    Ok(Some(file))
}

fn check_interactive(args: &Args) -> Result<()> {
    if args.str("body")?.len() > 4096 || args.opt("footer")?.len() > 256 {
        return Err(ApiError::invalid("body is required (max 4096 bytes); footer max 256 bytes"));
    }
    let (buttons, cards) = (objects(args.map.get("buttons")), objects(args.map.get("cards")));
    if buttons.is_empty() == cards.is_empty() {
        return Err(ApiError::invalid("provide either buttons or cards, not both"));
    }
    if cards.is_empty() {
        return check_buttons(&buttons, false);
    }
    if !(2..=10).contains(&cards.len()) {
        return Err(ApiError::invalid("carousel needs 2–10 cards"));
    }
    for card in &cards {
        let body = field(card, "body");
        if body.trim().is_empty() || body.len() > 4096 || field(card, "title").len() > 256 || field(card, "footer").len() > 256 {
            return Err(ApiError::invalid("invalid carousel card text lengths"));
        }
        card_image(card)?;
        check_buttons(&objects(card.get("buttons")), true)?;
    }
    Ok(())
}

fn native_flow(body: &str, footer: &str, buttons: &[Value], version: Option<i32>) -> wa::message::InteractiveMessage {
    let mut flow = im::NativeFlowMessage::default();
    flow.message_version = version;
    flow.buttons = buttons
        .iter()
        .map(|b| {
            let mut button = im::native_flow_message::NativeFlowButton::default();
            button.name = Some(field(b, "name").into());
            button.button_params_json = Some(b["params"].to_string());
            button
        })
        .collect();
    let mut out = wa::message::InteractiveMessage::default();
    out.body.get_or_insert_default().text = Some(body.into());
    out.footer.get_or_insert_default().text = Some(footer.into());
    out.interactive_message = Some(Payload::NativeFlowMessage(Box::new(flow)));
    out
}

async fn interactive_message(client: &Client, args: &Args) -> Result<wa::Message> {
    let (body, footer) = (args.str("body")?, args.opt("footer")?);
    let (buttons, cards) = (objects(args.map.get("buttons")), objects(args.map.get("cards")));
    let mut out = wa::Message::default();
    if buttons.first().is_some_and(|b| field(b, "name") == "send_location") {
        let mut message = native_flow(&body, &footer, &buttons, None);
        let header = message.header.get_or_insert_default();
        header.title = Some(String::new());
        header.subtitle = Some(String::new());
        header.has_media_attachment = Some(false);
        out.interactive_message = MessageField::some(message);
        let secret: [u8; 32] = rand::rng().random();
        let info = out.message_context_info.get_or_insert_default();
        info.device_list_metadata.get_or_insert_default();
        info.device_list_metadata_version = Some(2);
        info.message_secret = Some(secret.to_vec());
        return Ok(out);
    }
    let mut message = native_flow(&body, &footer, &buttons, Some(3));
    if !cards.is_empty() {
        let mut carousel = im::CarouselMessage::default();
        carousel.message_version = Some(1);
        for card in &cards {
            let mut item = native_flow(field(card, "body"), field(card, "footer"), &objects(card.get("buttons")), Some(3));
            let header = item.header.get_or_insert_default();
            header.title = Some(field(card, "title").into());
            header.has_media_attachment = Some(false);
            if let Some(file) = card_image(card)? {
                let picture = media::prepare_image(&file.data, true, false)?;
                let up = upload(client, picture.data, MediaType::Image).await?;
                let mut options = wa_media::ImageOptions::default();
                options.mimetype = Some(picture.mime.into());
                options.jpeg_thumbnail = Some(picture.thumbnail);
                let mut image = wa_media::image_message(up, options).image_message.take().unwrap_or_default();
                image.width = Some(picture.width);
                image.height = Some(picture.height);
                header.has_media_attachment = Some(true);
                header.media = Some(im::header::Media::ImageMessage(Box::new(image)));
            }
            carousel.cards.push(item);
        }
        message.interactive_message = Some(Payload::CarouselMessage(Box::new(carousel)));
    }
    let mut inner = wa::Message::default();
    inner.interactive_message = MessageField::some(message);
    out.view_once_message.get_or_insert_default().message = MessageField::some(inner);
    Ok(out)
}

// ---- running ----

pub fn result(id: &str, status: String) -> Reply {
    Reply { results: json!({"message_id": id, "status": status}), message: status }
}

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, kind: &str, args: &Args) -> Result<Reply> {
    match kind {
        "presence" | "chat_presence" => return presence(dev, kind, args).await,
        "text" | "image" | "file" | "video" | "audio" | "sticker" | "contact" | "link" | "location" | "poll" | "interactive" => {}
        _ => return Err(ApiError::not_found(format!("unknown message type {kind}"))),
    }
    check(kind, args)?;
    if !args.opt("scheduled_at")?.trim().is_empty() {
        if kind == "interactive" {
            return Err(ApiError::invalid("interactive messages cannot be scheduled"));
        }
        return crate::schedule::create(app, dev, kind, args);
    }
    let client = dev.ready()?;
    let phone = args.str("phone")?;
    let to = recipient(&client, &phone).await?;
    let mut text = String::new();
    let (mut msg, action) = match kind {
        "text" => {
            text = args.str("message")?;
            (text_message(args)?, "Message sent to")
        }
        "contact" => (contact_message(args)?, "Contact sent to"),
        "location" => (location_message(args)?, "Send location success"),
        "poll" => (poll_message(args)?, "Send poll success"),
        "link" => {
            let link = args.str("link")?.trim().to_owned();
            (link_message(app, &client, link_text(&args.str("caption")?, &link), &link, args).await?, "Link sent to")
        }
        "interactive" => (interactive_message(&client, args).await?, ""),
        _ => {
            text = args.opt("caption")?;
            media_message(app, &client, kind, args).await?
        }
    };
    if kind != "interactive" {
        msg.set_context_info(context(app, dev, &client, &to, args, &text).await?);
    }
    if kind == "video" && args.flag("as_note")? {
        msg.ptv_message = msg.video_message.take().map(MessageField::some).unwrap_or_default();
    }
    let extra = Extra { message_id: args.message_id.clone(), expiration: expiration(app, dev, &client, &to, args).await? };
    let sent = deliver(app, dev, &client, &to, msg, extra).await?;
    let at = rfc3339(sent.timestamp);
    Ok(result(
        &sent.id,
        if kind == "interactive" {
            format!("Experimental interactive message accepted for {phone} at {at}; recipient rendering is unverified")
        } else {
            format!("{action} {phone} (server timestamp: {at})")
        },
    ))
}

async fn presence(dev: &Device, kind: &str, args: &Args) -> Result<Reply> {
    if kind == "presence" {
        let state = args.opt("type")?;
        if !matches!(state.as_str(), "available" | "unavailable") {
            return Err(ApiError::invalid("type: must be available or unavailable."));
        }
        let client = dev.ready()?;
        if state == "available" { client.presence().set_available().await? } else { client.presence().set_unavailable().await? }
        return Ok(result("presence", format!("Send presence success {state}")));
    }
    let (phone, action) = (args.str("phone")?, args.str("action")?);
    let label = match action.as_str() {
        "start" => "start typing",
        "recording" => "start recording",
        "stop" => "stop typing",
        _ => return Err(ApiError::invalid("action: must be start, recording or stop.")),
    };
    let mut to = jid::parse(&phone)?;
    let client = dev.ready()?;
    // Unlike messages, typing notices are not redirected to the private address.
    if let Ok(Some(entry)) = client.get_lid_pn_entry(&to).await {
        to = Jid::lid(&*entry.lid);
    }
    match action.as_str() {
        "start" => client.chatstate().send_composing(&to).await?,
        "recording" => client.chatstate().send_recording(&to).await?,
        _ => client.chatstate().send_paused(&to).await?,
    }
    Ok(result(&format!("chat-presence-{action}"), format!("Send chat presence {label} success {phone}")))
}

/// Short description of a queued message for lists.
pub fn summary(kind: &str, args: &Args) -> Result<String> {
    match kind {
        "text" => args.opt("message"),
        "contact" => args.opt("contact_name"),
        "poll" => args.opt("question"),
        "audio" => Ok("Audio".into()),
        "sticker" => Ok("Sticker".into()),
        "location" => Ok("Location".into()),
        "forward" => Ok("Forwarded message".into()),
        _ => args.opt("caption"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(value: Value) -> Args {
        Args::from_json(value)
    }

    #[test]
    fn refuses_bad_requests_before_anything_is_sent() {
        for (kind, body, want) in [
            ("text", json!({"message": "hi"}), "phone: cannot be blank."),
            ("text", json!({"phone": "62811"}), "message: cannot be blank."),
            ("text", json!({"phone": "62811", "message": "x", "duration": 5}), "duration must be"),
            ("text", json!({"phone": "62811", "message": "x", "font": "SYSTEM"}), "text styling requires"),
            ("text", json!({"phone": "status@broadcast", "message": "x", "text_color": "red"}), "#RRGGBB"),
            ("text", json!({"phone": "62811", "message": "x", "allow_reshare": true}), "allow_reshare is only"),
            ("text", json!({"phone": "62811", "message": "x", "mentions": ["0811"]}), "mention 0811"),
            ("image", json!({"phone": "1@newsletter", "image_url": "https://x.test/a"}), "channels"),
            ("video", json!({"phone": "62811", "video_url": "https://x.test/a", "as_note": "true", "caption": "x"}), "as_note cannot"),
            ("location", json!({"phone": "62811", "latitude": "91", "longitude": "0"}), "latitude"),
            ("poll", json!({"phone": "62811", "question": "q", "options": ["a", "a"], "max_answer": 1}), "unique"),
            ("poll", json!({"phone": "62811", "question": "q", "options": ["a", "b"], "max_answer": 3}), "max_answer"),
            ("link", json!({"phone": "62811", "caption": "c", "link": "javascript:1"}), "link: must be"),
        ] {
            let err = check(kind, &args(body.clone())).unwrap_err();
            assert!(err.status == 400 && err.message.contains(want), "{kind} {body}: {err}");
        }
        assert!(check("text", &args(json!({"phone": "status@broadcast", "message": "x", "font": "system", "text_color": "#ffffff"}))).is_ok());
    }

    #[test]
    fn mentions_come_from_text_and_list_once() {
        assert_eq!(mentioned("hi @62811, and @62811 a@b", &["62812".into(), "@everyone".into()]), ["62811", "62812", "@everyone"]);
    }

    #[test]
    fn contact_names_cannot_add_fields_to_the_card() {
        let msg = contact_message(&args(json!({"contact_name": "A\nTEL:666;x", "contact_phone": "+62 811"}))).unwrap();
        let card = msg.contact_message.as_option().unwrap().vcard.clone().unwrap();
        assert_eq!(card.lines().count(), 6);
        assert!(card.contains("FN:A TEL:666\\;x") && card.contains("waid=62811:+62811"));
    }

    #[test]
    fn checks_buttons() {
        let ok = json!([{"name": "cta_url", "params": {"display_text": "Go", "url": "https://x.test"}}]);
        let body = |buttons: Value| args(json!({"body": "b", "buttons": buttons}));
        assert!(check_interactive(&body(ok.clone())).is_ok());
        assert!(check_interactive(&body(json!(ok.to_string()))).is_ok());
        for bad in [json!([]), json!([{"name": "x", "params": {}}]), json!([{"name": "cta_url", "params": {"display_text": "Go", "url": "tel:1"}}])] {
            assert!(check_interactive(&body(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn polls_carry_their_secret_and_options() {
        let msg = poll_message(&args(json!({"question": "Lunch?", "options": ["Pizza", "Soup"], "max_answer": 1}))).unwrap();
        assert_eq!(content::secret(&msg).unwrap().len(), 32);
        assert_eq!(content::poll(&msg).unwrap().options, ["Pizza", "Soup"]);
    }
}
