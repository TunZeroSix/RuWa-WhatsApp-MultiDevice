//! Channels ("newsletters" in the API).

use super::{Args, Reply, message, slice};
use crate::{
    app::App,
    config::MAX_DOWNLOAD,
    content,
    device::Device,
    error::{ApiError, Result},
    jid,
    store::{now, rfc3339},
};
use serde_json::{Map, Value, json};
use std::{sync::Arc, time::Duration};
use whatsapp_rust::{
    MexDoc, MexRequest, NewsletterMessage, NewsletterMetadata, NewsletterRole, NewsletterState, NewsletterVerification,
    download::DownloadLimits,
    prelude::*,
};

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, action: &str, args: &Args) -> Result<Reply> {
    match action {
        "create" => {
            let (name, about) = (args.str("name")?.trim().to_owned(), args.opt("description")?.trim().to_owned());
            if name.chars().count() > 100 {
                return Err(ApiError::invalid("name: the length must be no more than 100."));
            }
            if about.chars().count() > 2048 {
                return Err(ApiError::invalid("description: the length must be no more than 2048."));
            }
            let made = dev.ready()?.newsletter().create(&name, Some(about.as_str()).filter(|a| !a.is_empty())).await?;
            return Ok(Reply::new("Success create newsletter", metadata(&made)));
        }
        "info" => return info(dev, args).await,
        "directory" => return directory(dev, args).await,
        "live_list" => {
            let (limit, offset) = args.page_or_all()?;
            let live = app.store.live_updates(&dev.id)?;
            return Ok(Reply::new("Success list newsletter live updates", slice(live, limit, offset, live_json)));
        }
        _ => {}
    }
    let id = jid::newsletter(&args.str("newsletter_id")?)?;
    let done = |text: &str| Ok(Reply::new(text, Value::Null));
    match action {
        "follow" => {
            dev.ready()?.newsletter().join(&id).await?;
            done("Success follow newsletter")
        }
        "unfollow" => {
            dev.ready()?.newsletter().leave(&id).await?;
            done("Success unfollow newsletter")
        }
        "mute" | "unmute" => {
            dev.ready()?.newsletter().set_follower_mute(&id, action == "mute").await?;
            done(if action == "mute" { "Success mute newsletter" } else { "Success unmute newsletter" })
        }
        "messages" => {
            let (count, before) = (args.int_in("count", 25, 1, 100)?, args.int_in("before", 0, 0, i64::MAX)? as u64);
            let found = dev.ready()?.newsletter().get_messages(&id, count as u32, Some(before).filter(|b| *b > 0)).await?;
            let next = found.iter().map(|m| m.server_id).min().unwrap_or(0);
            let data: Vec<Value> = found.iter().map(message_json).collect();
            Ok(Reply::new("Success get newsletter messages", json!({"data": data, "next_before": next})))
        }
        "message_updates" => updates(dev, &id, args).await,
        "download" => {
            let server_id = args.int_in("server_id", 0, 1, i64::MAX - 1)? as u64;
            let client = dev.ready()?;
            let found = client.newsletter().get_messages(&id, 1, Some(server_id + 1)).await?;
            let post = found.into_iter().find(|m| m.server_id == server_id);
            let post = post.and_then(|m| m.message).ok_or_else(|| ApiError::not_found(format!("newsletter message {server_id} not found")))?;
            let file = content::media(&post)
                .ok_or_else(|| ApiError::invalid(format!("newsletter message {server_id} does not contain downloadable media")))?;
            let data = client.download(file.source, DownloadLimits::new(MAX_DOWNLOAD, MAX_DOWNLOAD)).await?;
            message::downloaded(app, &server_id.to_string(), &file, &data).await
        }
        "live_start" => {
            let row = subscribe(app, dev, &id).await?;
            Ok(Reply::new("Success subscribe newsletter live updates", live_json(row)))
        }
        "live_stop" => {
            let name = id.to_string();
            if !app.store.live_updates(&dev.id)?.iter().any(|l| l.0 == name) {
                return Err(ApiError::invalid(format!("newsletter_id: no live updates subscription for {name}.")));
            }
            app.store.remove_live_update(&dev.id, &name)?;
            done("Success unsubscribe newsletter live updates")
        }
        _ => Err(ApiError::not_found(format!("unknown newsletter action {action}"))),
    }
}

// ---- describing ----

fn thread(m: &NewsletterMetadata) -> Value {
    let verification = match &m.verification {
        NewsletterVerification::Verified => "VERIFIED",
        NewsletterVerification::Unverified => "UNVERIFIED",
        NewsletterVerification::Other(other) => other,
        _ => "",
    };
    json!({
        "creation_time": m.creation_time.unwrap_or(0), "invite": m.invite_code, "name": {"text": m.name},
        "description": {"text": m.description.clone().unwrap_or_default()}, "subscribers_count": m.subscriber_count, "verification": verification,
        "picture": m.picture_url.as_ref().map(|url| json!({"url": url})), "preview": {"url": m.preview_url.clone().unwrap_or_default()},
    })
}

pub fn metadata(m: &NewsletterMetadata) -> Value {
    let state = match &m.state {
        NewsletterState::Active => "active".to_owned(),
        NewsletterState::Suspended => "suspended".into(),
        NewsletterState::Geosuspended => "geosuspended".into(),
        NewsletterState::Other(other) => other.to_lowercase(),
        _ => String::new(),
    };
    let mut out = json!({"id": m.jid.to_string(), "state": {"type": state}, "thread_metadata": thread(m)});
    if let Some(role) = &m.role {
        let role = match role {
            NewsletterRole::Owner => "owner",
            NewsletterRole::Admin => "admin",
            NewsletterRole::Subscriber => "subscriber",
            _ => "guest",
        };
        out["viewer_metadata"] = json!({"role": role, "mute": if m.muted == Some(true) { "on" } else { "off" }});
    }
    out
}

fn message_json(m: &NewsletterMessage) -> Value {
    let reactions: Map<String, Value> = m.reactions.iter().map(|r| (r.code.to_string(), json!(r.count))).collect();
    json!({
        "server_id": m.server_id, "message_id": m.message_id.as_ref().map(|id| id.as_str()).unwrap_or_default(),
        "type": m.message_type_raw.clone().unwrap_or_default(), "timestamp": if m.timestamp > 0 { rfc3339(m.timestamp as i64) } else { String::new() },
        "views_count": m.views_count.unwrap_or(0), "forwards_count": m.forwards_count.unwrap_or(0), "reaction_counts": reactions,
        "text": m.message.as_ref().map(content::text).unwrap_or_default(),
    })
}

/// Finds one of the latest posts by its message ID.
pub async fn latest(client: &Client, channel: &Jid, id: &str) -> Result<NewsletterMessage> {
    client
        .newsletter()
        .get_messages(channel, 100, None)
        .await?
        .into_iter()
        .find(|m| m.message_id.as_ref().is_some_and(|found| found.as_str() == id))
        .ok_or_else(|| ApiError::invalid(format!("message_id: {id} is not among the channel's latest 100 messages.")))
}

async fn info(dev: &Device, args: &Args) -> Result<Reply> {
    let (id, invite) = (args.opt("newsletter_id")?, args.opt("invite")?.trim().to_owned());
    if id.trim().is_empty() == invite.is_empty() {
        return Err(ApiError::invalid("exactly one of newsletter_id or invite must be provided."));
    }
    let found = if invite.is_empty() {
        let id = jid::newsletter(&id)?;
        dev.ready()?.newsletter().get_metadata(&id).await?
    } else {
        let code = invite.rsplit("/channel/").next().unwrap_or_default().split(['?', '#', '/']).next().unwrap_or_default().to_owned();
        dev.ready()?.newsletter().get_metadata_by_invite(&code).await?
    };
    Ok(Reply::new("Success get newsletter info", metadata(&found)))
}

/// Views and reactions of posts newer than `after`, oldest first.
async fn updates(dev: &Device, id: &Jid, args: &Args) -> Result<Reply> {
    if args.int("after")?.is_none() {
        return Err(ApiError::invalid("after: is required."));
    }
    let after = args.int_in("after", 0, 0, i64::MAX)? as u64;
    let count = args.int_in("count", 25, 1, 100)? as usize;
    let since = args.int_in("since", 0, 0, i64::MAX)? as u64;
    // shortcut: looks at the latest 100 posts, ask WhatsApp for the changes once the library can.
    let mut found = dev.ready()?.newsletter().get_messages(id, 100, None).await?;
    found.retain(|m| m.server_id > after && m.timestamp >= since);
    found.sort_by_key(|m| m.server_id);
    found.truncate(count);
    let next = found.last().map_or(0, |m| m.server_id);
    let data: Vec<Value> = found.iter().map(message_json).collect();
    Ok(Reply::new("Success get newsletter message updates", json!({"data": data, "next_after": next})))
}

// ---- directory ----

const VIEWS: [&str; 5] = ["RECOMMENDED", "TRENDING", "POPULAR", "NEW", "FEATURED"];
const CATEGORIES: [&str; 7] = ["BUSINESS", "ENTERTAINMENT", "LIFESTYLE", "NEWS", "ORGANIZATIONS", "PEOPLE", "SPORTS"];

/// WhatsApp offers no public way to search channels; these are the queries its web app uses.
fn directory_query(args: &Args) -> Result<(MexDoc, Value)> {
    let upper = |key: &str| args.list(key).map(|l| l.iter().map(|s| s.to_uppercase()).collect::<Vec<_>>());
    let view = match args.opt("view")?.trim().to_uppercase() {
        v if v.is_empty() => VIEWS[0].to_owned(),
        v => v,
    };
    let (text, countries, categories) = (args.opt("search_text")?.trim().to_owned(), upper("country_codes")?, upper("categories")?);
    if !VIEWS.contains(&view.as_str()) {
        return Err(ApiError::invalid("view: must be a valid value."));
    }
    if text.is_empty() && countries.is_empty() {
        return Err(ApiError::invalid("at least one country code is required to browse the directory"));
    }
    if countries.iter().any(|c| c.len() != 2) {
        return Err(ApiError::invalid("country_codes: the length must be exactly 2."));
    }
    if categories.iter().any(|c| !CATEGORIES.contains(&c.as_str())) {
        return Err(ApiError::invalid("categories: must be a valid value."));
    }
    let mut input = json!({"limit": args.int_in("limit", 25, 1, 50)?});
    let cursor = args.opt("cursor")?;
    if !cursor.is_empty() {
        input["start_cursor"] = json!(cursor);
    }
    let doc = if text.is_empty() {
        input["view"] = json!(view);
        input["filters"] = json!({"country_codes": countries, "categories": categories});
        MexDoc { name: "NewsletterDirectoryList", id: "26125047313831973" }
    } else {
        input["search_text"] = json!(text);
        input["categories"] = json!(categories);
        MexDoc { name: "NewsletterDirectorySearch", id: "26301059626252132" }
    };
    Ok((doc, json!({"input": input, "fetch_status_metadata": false})))
}

/// Rows keep WhatsApp's shape, limited to the fields the API promises.
fn directory_page(data: &Value) -> Result<Value> {
    let page = data.as_object().filter(|o| o.len() == 1).and_then(|o| o.values().next());
    let rows = page.and_then(|p| p["result"].as_array());
    let (Some(page), Some(rows)) = (page, rows) else { return Err(ApiError::internal("WhatsApp gave an unknown channel directory")) };
    let number = |v: &Value| v.as_i64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0);
    let rows: Vec<Value> = rows
        .iter()
        .map(|row| {
            let t = &row["thread_metadata"];
            json!({
                "id": row["id"], "state": {"type": row["state"]["type"].as_str().unwrap_or_default().to_lowercase()},
                "thread_metadata": {
                    "creation_time": number(&t["creation_time"]), "invite": t["invite"], "name": {"text": t["name"]["text"]},
                    "description": {"text": t["description"]["text"]}, "subscribers_count": number(&t["subscribers_count"]),
                    "verification": t["verification"], "picture": t["picture"], "preview": t["preview"],
                },
            })
        })
        .collect();
    let more = page["page_info"]["hasNextPage"].as_bool().unwrap_or(false);
    let cursor = if more { page["page_info"]["endCursor"].as_str().unwrap_or_default() } else { "" };
    Ok(json!({"data": rows, "next_cursor": cursor, "has_more": more && !cursor.is_empty()}))
}

async fn directory(dev: &Device, args: &Args) -> Result<Reply> {
    let (doc, variables) = directory_query(args)?;
    let answer = dev.ready()?.mex().execute(MexRequest::new_raw(doc, &["input", "fetch_status_metadata"], variables)).await?;
    let data = answer.data.ok_or_else(|| ApiError::internal("WhatsApp gave an empty channel directory"))?;
    Ok(Reply::new("Success search newsletter directory", directory_page(&serde_json::to_value(data)?)?))
}

// ---- live updates ----

type Live = (String, i64, i64, String);

fn live_json((id, duration, renewed, error): Live) -> Value {
    json!({"newsletter_id": id, "duration_seconds": duration, "expires_at": rfc3339(renewed + duration), "renewed_at": rfc3339(renewed), "last_error": error})
}

async fn subscribe(app: &App, dev: &Device, id: &Jid) -> Result<Live> {
    let seconds = dev.ready()?.newsletter().subscribe_live_updates(id).await? as i64;
    app.store.save_live_update(&dev.id, &id.to_string(), seconds, "")?;
    Ok((id.to_string(), seconds, now(), String::new()))
}

/// WhatsApp ends live updates after a few minutes, so they are renewed until someone stops them.
pub async fn keep_live(app: Arc<App>) {
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    loop {
        tick.tick().await;
        for dev in app.devices().into_iter().filter(|d| d.ready().is_ok()) {
            for (id, duration, renewed, _) in app.store.live_updates(&dev.id).unwrap_or_default() {
                // After a failure the old times stay, so the next round tries again.
                if renewed + duration - 30 >= now() {
                    continue;
                }
                let Ok(jid) = jid::newsletter(&id) else { continue };
                if let Err(err) = subscribe(&app, &dev, &jid).await {
                    log::warn!("{}: live updates of a channel could not be renewed: {err}", dev.id);
                    let _ = app.store.save_live_update(&dev.id, &id, 0, &err.message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_directory_queries() {
        let query = |v: Value| directory_query(&Args::from_json(v));
        let (doc, list) = query(json!({"country_codes": "id, us", "categories": ["news"]})).unwrap();
        assert_eq!(doc.id, "26125047313831973");
        assert_eq!(list["input"], json!({"limit": 25, "view": "RECOMMENDED", "filters": {"country_codes": ["ID", "US"], "categories": ["NEWS"]}}));
        let (doc, search) = query(json!({"search_text": " cats ", "cursor": "c", "limit": "5"})).unwrap();
        assert_eq!(doc.id, "26301059626252132");
        assert_eq!(search["input"], json!({"limit": 5, "start_cursor": "c", "search_text": "cats", "categories": []}));
        for bad in [json!({}), json!({"country_codes": "IDN"}), json!({"search_text": "x", "categories": "PETS"}), json!({"country_codes": "ID", "limit": 51})] {
            assert!(query(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_directory_pages() {
        let page = directory_page(&json!({"any_name": {
            "result": [{"id": "1@newsletter", "state": {"type": "ACTIVE"}, "thread_metadata": {"name": {"text": "Cats"}, "subscribers_count": "12"}}],
            "page_info": {"hasNextPage": true, "endCursor": "next"},
        }}))
        .unwrap();
        assert_eq!((&page["has_more"], &page["next_cursor"]), (&json!(true), &json!("next")));
        assert_eq!(page["data"][0]["thread_metadata"]["subscribers_count"], 12);
        assert!(directory_page(&json!({})).is_err());
    }
}
