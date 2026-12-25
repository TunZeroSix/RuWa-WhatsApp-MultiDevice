//! Groups and communities.

use super::{Args, Reply, send, slice};
use crate::{
    app::App,
    config::MAX_IMAGE,
    device::Device,
    error::{ApiError, Result},
    events::display_name,
    jid::{self, canonical},
    media,
    store::{now, rfc3339},
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use whatsapp_rust::{
    GroupCreateOptions, GroupDescription, GroupMetadata, GroupParticipant, GroupParticipantOptions, GroupSubject, JoinGroupResult, MemberAddMode,
    MembershipApprovalMode, ParticipantChangeResponse, PreviousDescription,
    prelude::*,
    wacore::types::message::AddressingMode,
};

const INVITE_CAPTION: &str = "You have been invited to join this WhatsApp group.";

pub async fn run(app: &Arc<App>, dev: &Arc<Device>, action: &str, args: &Args) -> Result<Reply> {
    let done = |text: &str| Ok(Reply::new(text, Value::Null));
    match action {
        "create" => return create(dev, args).await,
        "join" | "info_from_link" => {
            let code = invite_code(&args.str("link")?)?;
            let client = dev.ready()?;
            if action == "join" {
                let (jid, pending) = match client.groups().join_with_invite_code(&code).await? {
                    JoinGroupResult::Joined(jid) => (jid, false),
                    JoinGroupResult::PendingApproval(jid) => (jid, true),
                };
                return Ok(Reply::new("Success joined group", json!({"group_id": jid.to_string(), "pending_approval": pending})));
            }
            let group = client.groups().get_invite_info(&code).await?;
            let topic = group.description.clone().unwrap_or_default();
            let results = json!({
                "group_id": group.id.to_string(), "name": group.subject, "topic": topic, "description": topic,
                "created_at": time(group.creation_time), "participant_count": size(&group),
                "is_locked": group.is_locked, "is_announce": group.is_announcement, "is_ephemeral": timer(&group) > 0,
            });
            return Ok(Reply::new("Success get group info from link", results));
        }
        _ => {}
    }

    let id = jid::group(&args.str("group_id")?)?;
    match action {
        "leave" => {
            dev.ready()?.groups().leave(&id).await?;
            done("Success leave group")
        }
        "info" => Ok(Reply::new("Success get group info", info(&dev.ready()?.groups().fetch_metadata(&id).await?))),
        "participants" | "export" => {
            let page = args.page_or_all()?;
            let (name, rows) = participants(app, dev, &id).await?;
            if action == "export" {
                return Ok(Reply::new("Success exported group participants", json!({"group_id": id.to_string(), "filename": "participants.csv", "csv": csv(&rows)})));
            }
            let mut results = slice(rows, page.0, page.1, |row| row);
            results["group_id"] = json!(id.to_string());
            results["name"] = json!(name);
            Ok(Reply::new("Success getting group participants", results))
        }
        "add" | "remove" | "promote" | "demote" | "approve" | "reject" => change_members(app, dev, action, &id, args).await,
        "requests" => {
            let (limit, offset) = args.page_or_all()?;
            let client = dev.ready()?;
            let mut requests = client.groups().get_membership_requests(&id).await?;
            requests.sort_by_cached_key(|r| r.jid.to_string());
            let mut rows = Vec::new();
            for r in requests {
                let known = canonical(&client, &r.jid).await;
                rows.push(json!({
                    "jid": r.jid.to_string(), "phone_number": if known.is_pn() { known.user.as_str() } else { "" },
                    "display_name": display_name(app, dev, &known.to_string(), ""), "requested_at": time(r.request_time),
                }));
            }
            Ok(Reply::new("Success getting list requested participants", slice(rows, limit, offset, |row| row)))
        }
        "photo" => photo(app, dev, &id, args).await,
        "name" => {
            let name = args.str("name")?;
            if name.chars().count() > 100 {
                return Err(ApiError::invalid("name: the length must be no more than 100."));
            }
            dev.ready()?.groups().set_subject(&id, GroupSubject::new(&name)?).await?;
            done(&format!("Success update group name to '{name}'"))
        }
        "topic" => {
            let topic = args.opt("topic")?;
            let text = if topic.is_empty() { None } else { Some(GroupDescription::new(&topic)?) };
            dev.ready()?.groups().set_description(&id, text, PreviousDescription::Resolve).await?;
            done(if topic.is_empty() { "Success removed group topic" } else { "Success updated group topic" })
        }
        "locked" => {
            let on = args.required_flag("locked")?;
            dev.ready()?.groups().set_locked(&id, on).await?;
            done(if on { "Success locked group" } else { "Success unlocked group" })
        }
        "announce" => {
            let on = args.required_flag("announce")?;
            dev.ready()?.groups().set_announce(&id, on).await?;
            done(if on { "Success enabled announce mode" } else { "Success disabled announce mode" })
        }
        "member_add_mode" => {
            let mode = match args.str("member_add_mode")?.as_str() {
                "admin_add" => MemberAddMode::AdminAdd,
                "all_member_add" => MemberAddMode::AllMemberAdd,
                _ => return Err(ApiError::invalid("member_add_mode: must be admin_add or all_member_add.")),
            };
            dev.ready()?.groups().set_member_add_mode(&id, mode).await?;
            done("Group member add mode updated")
        }
        "join_approval" => {
            let mode = if args.required_flag("join_approval")? { MembershipApprovalMode::On } else { MembershipApprovalMode::Off };
            dev.ready()?.groups().set_membership_approval(&id, mode).await?;
            done("Group join approval updated")
        }
        "invite_link" => {
            let reset = args.flag("reset")?;
            let link = dev.ready()?.groups().get_invite_link(&id, reset).await?;
            Ok(Reply::new("Success get group invite link", json!({"invite_link": link, "group_id": id.to_string()})))
        }
        _ => Err(ApiError::not_found(format!("unknown group action {action}"))),
    }
}

/// The code at the end of an invite link. Only WhatsApp's own links are accepted.
fn invite_code(link: &str) -> Result<String> {
    let rest = link.trim().trim_start_matches("https://").strip_prefix("chat.whatsapp.com/").unwrap_or_default();
    let code = rest.trim_start_matches("invite/").split(['?', '#', '/']).next().unwrap_or_default();
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
        return Err(ApiError::invalid("link: must be a WhatsApp group invite link."));
    }
    Ok(code.into())
}

fn time(ts: impl Into<Option<u64>>) -> Option<String> {
    ts.into().filter(|t| *t > 0).map(|t| rfc3339(t as i64))
}

fn timer(g: &GroupMetadata) -> u32 {
    g.ephemeral.as_ref().and_then(|e| e.expiration).unwrap_or(0)
}

fn size(g: &GroupMetadata) -> usize {
    g.participant_count.map(|n| n as usize).filter(|n| *n > 0).unwrap_or(g.participants.len())
}

fn info(g: &GroupMetadata) -> Value {
    json!({
        "jid": g.id.to_string(), "name": g.subject, "name_set_at": time(g.subject_time),
        "topic": g.description, "topic_set_at": time(g.description_time), "topic_deleted": g.description.is_none(),
        "owner_jid": g.creator.as_ref().map(|j| j.to_non_ad_string()), "owner_pn": g.creator_pn.as_ref().map(|j| j.to_non_ad_string()),
        "created_at": time(g.creation_time), "creator_country_code": g.creator_country_code,
        "participant_count": size(g), "admin_count": g.participants.iter().filter(|p| p.is_admin()).count(),
        "is_locked": g.is_locked, "is_announce": g.is_announcement, "is_ephemeral": timer(g) > 0, "disappearing_timer": timer(g),
        "is_incognito": g.is_incognito, "is_join_approval_required": g.membership_approval,
        "member_add_mode": g.member_add_mode.as_ref().map(|m| if matches!(m, MemberAddMode::AdminAdd) { "admin_add" } else { "all_member_add" }),
        "addressing_mode": if matches!(g.addressing_mode, AddressingMode::Lid) { "lid" } else { "pn" },
        "is_parent": g.is_parent_group, "linked_parent_jid": g.parent_group_jid.as_ref().map(ToString::to_string),
        "is_default_sub_group": g.is_default_sub_group, "is_suspended": g.is_suspended,
    })
}

pub fn participant(app: &App, dev: &Device, p: &GroupParticipant) -> Value {
    let phone = p.phone_number.as_ref().or(Some(&p.jid).filter(|j| j.is_pn()));
    let lid = p.lid.as_ref().or(Some(&p.jid).filter(|j| j.is_lid()));
    let known = phone.unwrap_or(&p.jid).to_non_ad_string();
    json!({
        "jid": p.jid.to_non_ad_string(), "phone_number": phone.map_or("", |j| j.user.as_str()), "lid": lid.map(|j| j.to_non_ad_string()).unwrap_or_default(),
        "display_name": display_name(app, dev, &known, ""), "is_admin": p.is_admin(), "is_super_admin": p.is_super_admin(),
    })
}

async fn participants(app: &App, dev: &Device, id: &Jid) -> Result<(Option<String>, Vec<Value>)> {
    let client = dev.ready()?;
    let mut group = client.groups().fetch_metadata(id).await?;
    client.groups().resolve_participant_addresses(&mut group).await;
    group.participants.sort_by_cached_key(|p| p.jid.to_string());
    Ok((group.subject.as_ref().map(ToString::to_string), group.participants.iter().map(|p| participant(app, dev, p)).collect()))
}

fn csv(rows: &[Value]) -> String {
    let mut out = "JID,Phone Number,LID,Display Name,Role\n".to_owned();
    for row in rows {
        let role = if row["is_super_admin"] == true {
            "Super Admin"
        } else if row["is_admin"] == true {
            "Admin"
        } else {
            "Member"
        };
        let cells = ["jid", "phone_number", "lid", "display_name"].map(|key| row[key].as_str().unwrap_or_default());
        let line: Vec<String> = cells.into_iter().chain([role]).map(csv_cell).collect();
        out += &(line.join(",") + "\n");
    }
    out
}

/// Names are chosen by strangers: one starting with "=" would run as a formula in a spreadsheet.
fn csv_cell(text: &str) -> String {
    let risky = text.starts_with(['=', '+', '-', '@', '\t', '\r']);
    format!("\"{}{}\"", if risky { "'" } else { "" }, text.replace('"', "\"\""))
}

// ---- members ----

/// Every person must be on WhatsApp, else the whole request is refused.
async fn people(client: &Client, args: &Args) -> Result<Vec<Jid>> {
    let wanted = listed(args)?;
    let mut out: Vec<Jid> = Vec::new();
    for jid in wanted {
        let found = send::recipient(client, &jid.to_string()).await?;
        if !out.contains(&found) {
            out.push(found);
        }
    }
    Ok(out)
}

fn listed(args: &Args) -> Result<Vec<Jid>> {
    let raw = args.list("participants")?;
    if raw.is_empty() {
        return Err(ApiError::invalid("participants: cannot be blank."));
    }
    raw.iter()
        .map(|p| jid::parse(p).and_then(|j| if jid::is_person(&j) { Ok(j) } else { Err(ApiError::invalid(format!("participants: {p} is not a person."))) }))
        .collect()
}

async fn create(dev: &Device, args: &Args) -> Result<Reply> {
    let title = args.str("title")?;
    if title.chars().count() > 100 {
        return Err(ApiError::invalid("title: the length must be no more than 100."));
    }
    listed(args)?;
    let client = dev.ready()?;
    let mut options = GroupCreateOptions::new(title);
    options.participants = people(&client, args).await?.into_iter().map(GroupParticipantOptions::new).collect();
    let id = client.groups().create_group(options).await?.metadata.id.to_string();
    Ok(Reply::new(format!("Success created group with id {id}"), json!({"group_id": id})))
}

async fn change_members(app: &Arc<App>, dev: &Arc<Device>, action: &str, id: &Jid, args: &Args) -> Result<Reply> {
    let (invite, caption) = (args.flag("send_invite")?, args.opt("invite_caption")?);
    if invite && action != "add" {
        return Err(ApiError::invalid("send_invite is only supported when adding participants"));
    }
    if !caption.is_empty() && !invite {
        return Err(ApiError::invalid("invite_caption requires send_invite"));
    }
    listed(args)?;
    let client = dev.ready()?;
    let who = people(&client, args).await?;
    let groups = client.groups();
    let changed = match action {
        "add" => groups.add_participants(id, &who).await?,
        "remove" => groups.remove_participants(id, &who).await?,
        "promote" => groups.promote_participants(id, &who).await?,
        "demote" => groups.demote_participants(id, &who).await?,
        "approve" => groups.approve_membership_requests(id, &who).await?,
        _ => groups.reject_membership_requests(id, &who).await?,
    };
    let mut results: Vec<Value> = changed.iter().map(|p| outcome(action, p)).collect();
    if invite {
        send_invites(app, dev, &client, id, &changed, &mut results, if caption.is_empty() { INVITE_CAPTION } else { &caption }).await;
    }
    let message = match action {
        "add" => "Success add participants",
        "remove" => "Success remove participants",
        "promote" => "Success promote participants",
        "demote" => "Success demote participants",
        "approve" => "Success approve requested participants",
        _ => "Success reject requested participants",
    };
    Ok(Reply::new(message, json!(results)))
}

fn outcome(action: &str, p: &ParticipantChangeResponse) -> Value {
    let refused = p.error.as_deref().or(p.status.as_deref()).filter(|code| !matches!(*code, "" | "200" | "0"));
    let (status, message) = match refused {
        Some(code) => ("error", format!("Action {action} failed (code {code})")),
        None => ("success", format!("Action {action} success")),
    };
    json!({"participant": p.jid.to_string(), "status": status, "message": message})
}

/// Someone's privacy settings can refuse being added. They get an invite to accept instead.
async fn send_invites(app: &Arc<App>, dev: &Arc<Device>, client: &Arc<Client>, id: &Jid, changed: &[ParticipantChangeResponse], results: &mut [Value], caption: &str) {
    let mut asked = HashSet::new();
    let group = client.groups().fetch_metadata(id).await.ok();
    for (p, result) in changed.iter().zip(results) {
        let Some(request) = p.add_request.as_ref().filter(|r| !r.code.is_empty() && r.expiration as i64 > now()) else { continue };
        if !asked.insert(p.jid.clone()) {
            continue;
        }
        let mut invite = wa::message::GroupInviteMessage::default();
        invite.group_jid = Some(id.to_string());
        invite.invite_code = Some(request.code.clone());
        invite.invite_expiration = Some(request.expiration as i64);
        invite.group_name = group.as_ref().and_then(|g| g.subject.as_ref().map(ToString::to_string));
        invite.caption = Some(caption.into());
        if group.as_ref().is_some_and(|g| g.is_parent_group) {
            invite.group_type = Some(wa::message::group_invite_message::GroupType::PARENT);
        }
        let mut msg = wa::Message::default();
        msg.group_invite_message = MessageField::some(invite);
        result["add_request"] = match send::deliver(app, dev, client, &p.jid, msg, Default::default()).await {
            Ok(sent) => json!({"invite_sent": true, "invite_message_id": sent.id}),
            Err(err) => json!({"invite_sent": false, "invite_error": err.message}),
        };
    }
}

async fn photo(app: &App, dev: &Device, id: &Jid, args: &Args) -> Result<Reply> {
    let remove = args.file("photo").is_none() && args.opt("photo_url")?.trim().is_empty();
    if !remove {
        super::check_source(args, "photo", MAX_IMAGE)?;
    }
    let client = dev.ready()?;
    if remove {
        client.groups().remove_profile_picture(id).await?;
        return Ok(Reply::new("Success removed group photo", json!({"picture_id": "remove", "message": "Success removed group photo"})));
    }
    let file = super::source(app, args, "photo", MAX_IMAGE).await?;
    let picture = client.groups().set_profile_picture(id, media::avatar(&file.data)?).await?;
    Ok(Reply::new("Success updated group photo", json!({"picture_id": picture.id, "message": "Success updated group photo"})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_invite_links() {
        assert_eq!(invite_code("https://chat.whatsapp.com/AbC-123?mode=x").unwrap(), "AbC-123");
        assert_eq!(invite_code("chat.whatsapp.com/invite/AbC").unwrap(), "AbC");
        for bad in ["", "https://evil.test/AbC", "https://chat.whatsapp.com/", "https://chat.whatsapp.com/a b"] {
            assert!(invite_code(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn exported_names_cannot_run_as_formulas() {
        let row = json!({"jid": "1@lid", "phone_number": "62811", "lid": "1@lid", "display_name": "=HYPERLINK(\"x\")", "is_admin": true});
        assert_eq!(csv(&[row]).lines().nth(1).unwrap(), "\"1@lid\",\"62811\",\"1@lid\",\"'=HYPERLINK(\"\"x\"\")\",\"Admin\"");
    }
}
