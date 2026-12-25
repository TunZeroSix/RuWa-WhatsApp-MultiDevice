//! People, your own profile, and calls.

use super::{Args, Reply, check_source, group, newsletter, send, slice, source};
use crate::{
    app::App,
    config::MAX_IMAGE,
    device::Device,
    error::{ApiError, Result},
    jid::{self, canonical},
    media,
    store::rfc3339,
};
use futures::{StreamExt, stream};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use whatsapp_rust::{
    ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType, PushNameOutcome,
    prelude::*,
    wacore::iq::{
        business::BusinessProfile,
        contacts::ProfilePictureLookup,
        privacy::{PrivacyCategory, PrivacySettingsResponse, PrivacyValue},
    },
};

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, op: &str, args: &Args) -> Result<Reply> {
    let done = |text: &str| Ok(Reply::new(text, Value::Null));
    match op {
        "user.info" => info(app, dev, args).await,
        "user.avatar" => avatar(dev, args).await,
        "user.avatar_update" => {
            check_source(args, "avatar", MAX_IMAGE)?;
            let client = dev.ready()?;
            let file = source(app, args, "avatar", MAX_IMAGE).await?;
            let picture = media::avatar(&file.data).map_err(|_| ApiError::invalid("avatar: invalid or oversized image."))?;
            client.profile().set_profile_picture(picture).await?;
            done("Success change avatar")
        }
        "user.avatar_delete" => {
            dev.ready()?.profile().remove_profile_picture().await?;
            done("Success remove avatar")
        }
        "user.about" => {
            let about = args.str("about")?.trim().to_owned();
            if about.chars().count() > 139 {
                return Err(ApiError::invalid("about: the length must be between 1 and 139."));
            }
            dev.ready()?.profile().set_status_text(&about).await?;
            done("Profile About updated")
        }
        "user.pushname" => {
            let name = args.str("push_name")?.trim().to_owned();
            if let PushNameOutcome::SyncPending { source } = dev.ready()?.profile().set_push_name(&name).await? {
                log::warn!("{}: the new name still has to reach your other devices: {source}", dev.id);
            }
            dev.set_push_name(&name);
            done("Success change push name")
        }
        "user.privacy" => Ok(Reply::new("Success get privacy", privacy(&dev.ready()?.fetch_privacy_settings().await?))),
        "user.privacy_update" => {
            let (category, value) = privacy_change(&args.str("setting")?, &args.str("value")?)?;
            let client = dev.ready()?;
            client.set_privacy_setting(category, value).await?;
            // WhatsApp decides what it keeps, so answer with what it says now.
            Ok(Reply::new("Success change privacy", privacy(&client.fetch_privacy_settings().await?)))
        }
        "user.groups" => groups(app, dev, args).await,
        "user.newsletters" => newsletters(dev, args).await,
        "user.contacts" | "user.contacts_detailed" => {
            let (limit, offset) = args.page_or_all()?;
            let (found, total) = app.store.contacts(&dev.id, if limit == 0 { -1 } else { limit }, offset)?;
            let detailed = op == "user.contacts_detailed";
            let rows = found
                .iter()
                .map(|c| {
                    if detailed {
                        json!({
                            "jid": c.jid, "lid": c.lid, "full_name": c.full_name, "first_name": c.first_name,
                            "push_name": c.push_name, "business_name": c.business_name,
                        })
                    } else {
                        json!({"jid": c.jid, "name": c.best_name().unwrap_or_default()})
                    }
                })
                .collect();
            let message = if detailed { "Success get detailed contacts" } else { "Success get list contacts" };
            Ok(Reply::new(message, super::page(rows, limit, offset, total)))
        }
        "user.blocklist" => {
            let (limit, offset) = args.page_or_all()?;
            let rows = blocked(&*dev.ready()?).await?;
            Ok(Reply::new("Success get blocklist", slice(rows, limit, offset, |row| row)))
        }
        "user.block" | "user.unblock" => {
            let who = jid::parse(&args.str("phone")?)?.to_non_ad();
            if !jid::is_person(&who) {
                return Err(ApiError::jid("phone must be a phone number or a LID"));
            }
            let client = dev.ready()?;
            let label = if op == "user.block" {
                client.blocking().block(&who).await?;
                "Success block user"
            } else {
                client.blocking().unblock(&who).await?;
                "Success unblock user"
            };
            Ok(Reply::new(label, json!({"data": blocked(&client).await?})))
        }
        "user.check" => {
            let phone = jid::parse(&args.str("phone")?)?;
            if !phone.is_pn() {
                return Err(ApiError::jid("phone must be a phone number"));
            }
            let found = dev.ready()?.contacts().is_on_whatsapp(&[phone]).await?;
            Ok(Reply::new("Success check user", json!({"is_on_whatsapp": found.iter().any(|r| r.is_registered)})))
        }
        "user.lid" => lid(dev, args).await,
        "user.business" => {
            let phone = args.str("phone")?;
            jid::parse(&phone)?;
            let client = dev.ready()?;
            let to = send::recipient(&client, &phone).await?;
            let profile = client.get_business_profile(&to).await?.ok_or_else(|| ApiError::not_found("this account has no business profile"))?;
            Ok(Reply::new("Success get business profile", business(&to, &profile)))
        }
        "user.presence_subscribe" => {
            let phone = args.str("phone")?;
            if !jid::is_person(&jid::parse(&phone)?) {
                return Err(ApiError::jid("presence subscription requires a user phone number"));
            }
            let client = dev.ready()?;
            let to = send::recipient(&client, &phone).await?;
            client.presence().subscribe(&to).await?;
            Ok(Reply::new("Success subscribe to user presence", json!({"subscribed": true, "jid": to.to_string()})))
        }
        "call.reject" => {
            let (caller, id) = (jid::parse(&args.str("caller_jid")?)?, args.str("call_id")?);
            let client = dev.ready()?;
            client.voip().reject_call(&id, &caller, &caller).await?;
            done("Call rejected successfully")
        }
        _ => Err(ApiError::not_found(format!("unknown action {op}"))),
    }
}

// ---- people ----

async fn info(app: &App, dev: &Device, args: &Args) -> Result<Reply> {
    let phone = args.str("phone")?;
    let asked = jid::parse(&phone)?;
    let client = dev.ready()?;
    let to = send::recipient(&client, &phone).await?;
    let known = canonical(&client, &to).await;
    let mut out = Map::new();
    if asked.is_lid() && known.is_pn() {
        out.insert("resolved_phone".into(), json!(known.user.as_str()));
    }
    let mut data = Vec::new();
    for (jid, person) in client.contacts().get_user_info(std::slice::from_ref(&to)).await? {
        let pair = client.get_lid_pn_entry(&known).await.ok().flatten().map(|e| Jid::lid(&*e.lid).to_string());
        if let Some(lid) = person.lid.as_ref().map(|l| l.to_non_ad_string()).or(pair) {
            out.insert("resolved_lid".into(), json!(lid));
        }
        let name = app.store.contact(&dev.id, &known.to_string())?.and_then(|c| c.best_name().map(str::to_owned)).unwrap_or_default();
        let server = if jid.is_lid() { "lid" } else { "s.whatsapp.net" };
        let devices: Vec<Value> = person
            .devices
            .iter()
            .map(|id| {
                // The number tells the main phone from linked devices, not which app they run.
                let kind = if *id == 0 { "PHONE" } else { "LINKED" };
                let ad = if *id == 0 { format!("{}@{server}", jid.user) } else { format!("{}:{id}@{server}", jid.user) };
                json!({"user": jid.user.as_str(), "agent": 0, "device": kind, "server": server, "ad": ad})
            })
            .collect();
        data.push(json!({
            "name": name, "verified_name": person.verified_name.as_ref().and_then(|v| v.name.clone()).unwrap_or_default(),
            "status": person.status.unwrap_or_default(), "picture_id": person.picture_id.unwrap_or_default(), "devices": devices,
        }));
    }
    out.insert("data".into(), json!(data));
    Ok(Reply::new("Success get user info", Value::Object(out)))
}

async fn avatar(dev: &Device, args: &Args) -> Result<Reply> {
    let (phone, preview, community) = (args.str("phone")?, args.flag("is_preview")?, args.flag("is_community")?);
    jid::parse(&phone)?;
    let client = dev.ready()?;
    let to = send::recipient(&client, &phone).await?;
    let target = match to.server {
        Server::Group if community => ProfilePictureTarget::Community(&to),
        Server::Group => ProfilePictureTarget::Group(&to),
        _ => ProfilePictureTarget::Contact(&to),
    };
    let kind = if preview { ProfilePictureType::Preview } else { ProfilePictureType::Full };
    let request = ProfilePictureRequest::new(target, kind).timeout(Some(Duration::from_secs(10)));
    match client.pictures().lookup(request).await? {
        ProfilePictureLookup::Found(p) => {
            Ok(Reply::new("Success get avatar", json!({"url": p.url, "id": p.id, "type": if preview { "preview" } else { "image" }})))
        }
        ProfilePictureLookup::NotFound => Err(ApiError::new(404, "AVATAR_NOT_SET", "that user or group does not have a profile picture")),
        ProfilePictureLookup::NotAuthorized => {
            Err(ApiError::new(403, "AVATAR_HIDDEN", "the user has hidden their profile picture from you"))
        }
        _ => Err(ApiError::internal("no avatar found")),
    }
}

async fn lid(dev: &Device, args: &Args) -> Result<Reply> {
    let phone = args.str("phone")?;
    let asked = jid::parse(phone.trim())?.to_non_ad();
    if !jid::is_person(&asked) {
        return Err(ApiError::jid("phone must be a phone number or a LID"));
    }
    let client = dev.ready()?;
    let unknown = || ApiError::not_found("no LID is known for this number");
    let known = || async { client.get_lid_pn_entry(&asked).await.ok().flatten().map(|e| (e.lid.to_string(), e.phone_number.to_string())) };
    let (lid, pn) = match known().await {
        Some(pair) => pair,
        None if asked.is_lid() => return Err(unknown()),
        None => {
            let person = client.contacts().get_user_info(std::slice::from_ref(&asked)).await?.into_values().next();
            let lid = person.and_then(|p| p.lid).ok_or_else(unknown)?;
            (lid.user.to_string(), asked.user.to_string())
        }
    };
    Ok(Reply::new("Success get LID", json!({"lid": Jid::lid(&lid).to_string(), "pn": Jid::pn(&pn).to_string()})))
}

fn clock(minutes: Option<u32>) -> String {
    minutes.map(|m| format!("{:02}:{:02}", m / 60, m % 60)).unwrap_or_default()
}

fn business(jid: &Jid, p: &BusinessProfile) -> Value {
    let hours: Vec<Value> = p
        .business_hours
        .business_config
        .iter()
        .flatten()
        .map(|h| json!({"day_of_week": h.day_of_week, "mode": h.mode, "open_time": clock(h.open_time), "close_time": clock(h.close_time)}))
        .collect();
    json!({
        "jid": jid.to_string(), "email": p.email.clone().unwrap_or_default(), "address": p.address.clone().unwrap_or_default(),
        "description": p.description, "website": p.website,
        "categories": p.categories.iter().map(|c| json!({"id": c.id, "name": c.name})).collect::<Vec<_>>(),
        "business_hours_timezone": p.business_hours.timezone.clone().unwrap_or_default(), "business_hours": hours,
    })
}

/// Blocked people with both of their addresses, where known.
async fn blocked(client: &Client) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for entry in client.blocking().get_blocklist().await? {
        let jid = entry.jid.to_non_ad();
        let pair = client.get_lid_pn_entry(&jid).await.ok().flatten();
        let (lid, pn) = match pair {
            Some(e) => (Jid::lid(&*e.lid).to_string(), Jid::pn(&*e.phone_number).to_string()),
            None if jid.is_lid() => (jid.to_string(), String::new()),
            None => (String::new(), jid.to_string()),
        };
        rows.push(json!({"lid": lid, "pn": pn, "active": true}));
    }
    rows.sort_by_cached_key(|r| format!("{}{}", r["pn"], r["lid"]));
    Ok(rows)
}

// ---- lists of the account ----

async fn groups(app: &App, dev: &Device, args: &Args) -> Result<Reply> {
    let ((limit, offset), search, members) = (args.page_or_all()?, args.opt("search")?.trim().to_lowercase(), args.flag("participants")?);
    let client = dev.ready()?;
    let mut found: Vec<(String, String, u64)> = client
        .groups()
        .list_participating()
        .await?
        .into_iter()
        .map(|g| (g.id.to_string(), g.subject.map(|s| s.to_string()).unwrap_or_default(), g.participant_count.unwrap_or(0).into()))
        .filter(|(jid, name, _)| name.to_lowercase().contains(&search) || jid.contains(&search))
        .collect();
    found.sort_by_cached_key(|(jid, name, _)| (name.to_lowercase(), jid.clone()));
    let mut results = slice(found, limit, offset, |(jid, name, count)| json!({"jid": jid, "name": name, "participant_count": count}));
    let rows = results["data"].as_array().cloned().unwrap_or_default();
    // The list has no details, so only the shown groups are looked up.
    let detailed: Vec<Value> = stream::iter(rows)
        .map(|mut row| {
            let client = client.clone();
            async move {
                let Ok(id) = jid::group(row["jid"].as_str().unwrap_or_default()) else { return row };
                match tokio::time::timeout(Duration::from_secs(10), client.groups().fetch_metadata(&id)).await {
                    Ok(Ok(mut g)) => {
                        row["created_at"] = json!(g.creation_time.map(|t| rfc3339(t as i64)));
                        if row["participant_count"] == 0 {
                            row["participant_count"] = json!(g.participants.len());
                        }
                        if members {
                            client.groups().resolve_participant_addresses(&mut g).await;
                            row["participants"] = g.participants.iter().map(|p| group::participant(app, dev, p)).collect();
                        }
                    }
                    _ => log::debug!("group details could not be read"),
                }
                row
            }
        })
        .buffered(5)
        .collect()
        .await;
    results["data"] = json!(detailed);
    Ok(Reply::new("Success get list groups", results))
}

async fn newsletters(dev: &Device, args: &Args) -> Result<Reply> {
    let (limit, offset) = args.page_or_all()?;
    let client = dev.ready()?;
    let mut found = client.newsletter().list_subscribed().await?;
    found.sort_by_cached_key(|m| m.jid.to_string());
    let mut results = slice(found.iter().collect(), limit, offset, newsletter::metadata);
    // WhatsApp may leave out follower counts in the list. Fill in only the shown channels.
    let missing: Vec<Jid> = found.iter().skip(offset as usize).take(limit as usize).filter(|m| m.subscriber_count == 0).map(|m| m.jid.clone()).collect();
    let counts: HashMap<String, u64> = stream::iter(missing)
        .map(|id| {
            let client = client.clone();
            async move {
                let detail = tokio::time::timeout(Duration::from_secs(5), client.newsletter().get_metadata(&id)).await.ok()?.ok()?;
                Some((id.to_string(), detail.subscriber_count))
            }
        })
        .buffer_unordered(5)
        .filter_map(|found| async move { found })
        .collect()
        .await;
    for row in results["data"].as_array_mut().into_iter().flatten() {
        if let Some(count) = row["id"].as_str().and_then(|id| counts.get(id)) {
            row["thread_metadata"]["subscribers_count"] = json!(count);
        }
    }
    Ok(Reply::new("Success get list newsletter", results))
}

// ---- privacy ----

/// Name in the API, name WhatsApp uses.
const PRIVACY: [(&str, &str); 10] = [
    ("group_add", "groupadd"),
    ("last_seen", "last"),
    ("status", "status"),
    ("profile", "profile"),
    ("read_receipts", "readreceipts"),
    ("online", "online"),
    ("call_add", "calladd"),
    ("messages", "messages"),
    ("defense", "defense"),
    ("stickers", "stickers"),
];

fn privacy(settings: &PrivacySettingsResponse) -> Value {
    let value = |wire: &str| settings.get_value(&PrivacyCategory::from(wire)).map(|v| v.to_string()).unwrap_or_default();
    Value::Object(PRIVACY.iter().map(|(name, wire)| ((*name).to_owned(), json!(value(wire)))).collect())
}

fn privacy_change(setting: &str, value: &str) -> Result<(PrivacyCategory, PrivacyValue)> {
    let (_, wire) = PRIVACY.iter().find(|(name, _)| *name == setting).ok_or_else(|| {
        ApiError::invalid(format!("setting: must be one of {}.", PRIVACY.map(|(name, _)| name).join(", ")))
    })?;
    let (category, wanted) = (PrivacyCategory::from(*wire), PrivacyValue::from(value));
    let valid = match &category {
        PrivacyCategory::Other(_) => matches!(value, "contacts" | "contact_allowlist" | "none"),
        PrivacyCategory::CallAdd => matches!(value, "all" | "known"),
        known => known.is_valid_value(&wanted),
    };
    if !valid {
        return Err(ApiError::invalid(format!("value: {value} is not available for {setting}.")));
    }
    Ok((category, wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_changes_accept_only_known_values() {
        for (setting, value) in [("last_seen", "contact_blacklist"), ("read_receipts", "none"), ("stickers", "contact_allowlist"), ("defense", "on_standard")] {
            let (category, _) = privacy_change(setting, value).unwrap();
            assert_eq!(category.to_string(), PRIVACY.iter().find(|p| p.0 == setting).unwrap().1);
        }
        for (setting, value) in [("last_seen", "known"), ("read_receipts", "contacts"), ("stickers", "all"), ("nope", "all"), ("online", "")] {
            assert!(privacy_change(setting, value).is_err(), "{setting} {value}");
        }
    }

    #[test]
    fn opening_hours_read_like_a_clock() {
        assert_eq!((clock(Some(545)).as_str(), clock(None).as_str()), ("09:05", ""));
    }
}
