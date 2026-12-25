//! The MCP server at `/mcp`. Its tools are other names for the actions of the REST API.

use crate::{
    app::App,
    config::VERSION,
    error::{ApiError, Result},
    http,
    media::{self, File},
    ops::{self, Args, Reply},
};
use axum::http::request::Parts;
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams,
        ResourceContents, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager},
};
use serde_json::{Map, Value, json};
use std::sync::{Arc, LazyLock};

const MAX_INLINE: u64 = 5 << 20;

static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| serde_json::from_str(include_str!("mcp_tools.json")).expect("checked by a test"));

#[derive(Clone)]
pub struct Server(Arc<App>);

/// Stateless, because the server never starts a conversation by itself.
pub fn service(app: Arc<App>) -> StreamableHttpService<Server, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // The HTTP layer already checked the host, origin and password.
        .with_allowed_hosts(Vec::<String>::new());
    StreamableHttpService::new(move || Ok(Server(app.clone())), Default::default(), config)
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("ruwa", VERSION.trim_start_matches('v'));
        info.with_instructions(
            "Controls one or more WhatsApp accounts. With several accounts, call whatsapp_app list_devices first and pass device_id on every call.",
        )
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(TOOLS.clone()))
    }

    async fn call_tool(&self, request: CallToolRequestParams, ctx: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let headers = ctx.extensions.get::<Parts>().map(|p| p.headers.clone()).unwrap_or_default();
        let device = http::header_text(&headers, "x-device-id");
        let key = http::header_text(&headers, "idempotency-key");
        let app = self.0.clone();
        // Its own task, so an assistant that hangs up cannot stop a send half way.
        let done = tokio::spawn(async move { call(&app, &request.name, request.arguments.unwrap_or_default(), &device, key).await });
        let result = match done.await {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => CallToolResult::error(vec![ContentBlock::text(format!("{}: {}", err.code, err.message))]),
            Err(_) => CallToolResult::error(vec![ContentBlock::text("INTERNAL_SERVER_ERROR: the action failed unexpectedly")]),
        };
        Ok(result.into())
    }
}

async fn call(app: &Arc<App>, tool: &str, mut map: Map<String, Value>, header_device: &str, key: String) -> Result<CallToolResult> {
    let mut device = Args::from_json(json!({"id": map.remove("device_id")})).opt("id")?.trim().to_owned();
    if device.is_empty() {
        device = header_device.to_owned();
    }
    let inline = tool == "whatsapp_message" && map.get("return").is_some_and(|r| r == "content");
    let steps = translate(tool, map)?;
    let mut last = Reply::new("", Value::Null);
    for (op, mut args) in steps {
        args.idempotency_key = key.clone();
        last = if op.starts_with("device.") {
            if op == "device.list" {
                let reply = ops::device::run(app, &op, &args).await?;
                return Ok(answer(Reply::new(reply.message, json!({"data": reply.results}))));
            }
            let dev = app.resolve(&device)?;
            if op == "device.login" {
                return login_qr(app, &dev).await;
            }
            args.map.insert("device_id".into(), json!(dev.id));
            ops::device::run(app, &op, &args).await?
        } else {
            let dev = app.resolve(&device)?;
            ops::run(app, &dev, &op, args).await?
        };
    }
    if inline { with_media(app, last).await } else { Ok(answer(last)) }
}

fn answer(reply: Reply) -> CallToolResult {
    let mut content = vec![ContentBlock::text(reply.message)];
    if !reply.results.is_null() {
        // Some assistants only read text.
        content.push(ContentBlock::text(reply.results.to_string()));
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(reply.results).filter(Value::is_object);
    result
}

async fn login_qr(app: &Arc<App>, dev: &Arc<crate::device::Device>) -> Result<CallToolResult> {
    let qr = dev.login_qr(app).await?;
    let seconds = (qr.expires_at - crate::store::now()).clamp(1, qr.seconds as i64);
    let png = STANDARD.encode(crate::device::qr_png(&qr.code)?);
    let text = format!("Scan the QR image under Linked devices on the phone (expires in ~{seconds} seconds)");
    let mut result = CallToolResult::success(vec![ContentBlock::text(text), ContentBlock::image(png, "image/png")]);
    result.structured_content = Some(json!({"device_id": dev.id, "qr_code": qr.code, "expires_in": seconds}));
    Ok(result)
}

async fn with_media(app: &App, mut reply: Reply) -> Result<CallToolResult> {
    let path = app.cfg.data_dir.join(reply.results["file_path"].as_str().unwrap_or_default());
    let size = tokio::fs::metadata(&path).await?.len();
    if size > MAX_INLINE {
        return Err(ApiError::invalid(format!("the file has {size} bytes, more than the 5 MiB an answer can carry; use return=path")));
    }
    let data = tokio::fs::read(&path).await?;
    let text = |key: &str| reply.results[key].as_str().unwrap_or_default().to_owned();
    let (kind, name) = (text("media_type"), text("filename"));
    let mime = media::sniff(&data).map_or_else(|| text("mime_type"), str::to_owned);
    let body = STANDARD.encode(&data);
    let block = if kind == "image" && mime.starts_with("image/") {
        ContentBlock::image(body, mime)
    } else if mime.starts_with("audio/") {
        ContentBlock::audio(body, mime)
    } else {
        let uri = url::Url::parse("ruwa-media:/").and_then(|u| u.join(&name)).map(|u| u.to_string()).unwrap_or_default();
        ContentBlock::resource(ResourceContents::blob(body, uri).with_mime_type(mime))
    };
    if let Some(map) = reply.results.as_object_mut() {
        map.remove("file_path");
        map.remove("file_url");
    }
    let mut result = answer(reply);
    result.content.push(block);
    Ok(result)
}

/// Turns one tool call into the actions it stands for.
fn translate(tool: &str, mut map: Map<String, Value>) -> Result<Vec<(String, Args)>> {
    let selector = if tool == "whatsapp_send" { "type" } else { "action" };
    let action = match map.remove(selector) {
        Some(Value::String(action)) => action,
        _ => return Err(ApiError::invalid(format!("{selector}: is required."))),
    };
    let known = TOOLS.iter().find(|t| t.name == tool).ok_or_else(|| ApiError::not_found(format!("unknown tool {tool}")))?;
    let allowed = &known.input_schema["properties"][selector]["enum"];
    if !allowed.as_array().is_some_and(|list| list.contains(&json!(action))) {
        return Err(ApiError::invalid(format!("{selector}: must be one of {allowed}")));
    }
    if tool == "whatsapp_send" {
        return Ok(vec![send(&action, map)?]);
    }
    let area = tool.trim_start_matches("whatsapp_");
    let rename = |map: &mut Map<String, Value>, from: &str, to: &str| {
        if let Some(value) = map.remove(from) {
            map.insert(to.into(), value);
        }
    };
    let op = match (area, action.as_str()) {
        ("app", "list_devices") => "device.list".into(),
        ("app", "login_qr") => "device.login".into(),
        ("app", action) => format!("device.{action}"),
        ("message", "edit") => "message.update".into(),
        ("message", "mark_read") => "message.read".into(),
        ("message", "mark_played") => "message.played".into(),
        ("message", "download_media") => "message.download".into(),
        ("chat", "list_chats" | "get_messages") => {
            map.insert("include_labels".into(), json!(true));
            if action == "list_chats" { "chat.list".into() } else { "chat.messages".into() }
        }
        ("chat", "list_contacts") => "user.contacts".into(),
        ("chat", "set_disappearing") => "chat.disappearing".into(),
        ("chat", "request_history") => "chat.history".into(),
        ("chat", "list_labels") => "label.list".into(),
        ("chat", "create_label") => {
            map.entry("color").or_insert(json!(0));
            "label.create".into()
        }
        ("chat", "update_label") => "label.update".into(),
        ("chat", "delete_label") => "label.delete".into(),
        ("chat", "label_chat") => "chat.label".into(),
        ("group", "join_with_link") => {
            rename(&mut map, "invite_link", "link");
            "group.join".into()
        }
        ("group", "info_from_link") => {
            rename(&mut map, "invite_link", "link");
            "group.info_from_link".into()
        }
        ("group", "add_participants") => "group.add".into(),
        ("group", "remove_participants") => "group.remove".into(),
        ("group", "set_name") => "group.name".into(),
        ("group", "set_topic") => "group.topic".into(),
        ("group", "set_photo") => {
            // Without an address the picture would be removed instead.
            Args { map: map.clone(), ..Default::default() }.str("photo_url")?;
            "group.photo".into()
        }
        ("group", "remove_photo") => {
            map.remove("photo_url");
            "group.photo".into()
        }
        ("group", "join_requests") => "group.requests".into(),
        ("group", "manage_join_requests") => match map.remove("request_action") {
            Some(Value::String(a)) if a == "approve" || a == "reject" => format!("group.{a}"),
            _ => return Err(ApiError::invalid("request_action: must be approve or reject.")),
        },
        ("group", "set_settings") => {
            let steps: Vec<_> = ["announce", "locked", "member_add_mode", "join_approval"]
                .into_iter()
                .filter_map(|key| {
                    let value = map.get(key)?;
                    Some((format!("group.{key}"), Args::from_json(json!({"group_id": map.get("group_id"), key: value}))))
                })
                .collect();
            if steps.is_empty() {
                return Err(ApiError::invalid("set at least one of announce, locked, member_add_mode, join_approval"));
            }
            return Ok(steps);
        }
        ("newsletter", "live_updates_subscribe") => "newsletter.live_start".into(),
        ("newsletter", "live_updates_unsubscribe") => "newsletter.live_stop".into(),
        ("newsletter", "live_updates_list") => "newsletter.live_list".into(),
        ("user", "business_profile") => "user.business".into(),
        ("user", "subscribe_presence") => "user.presence_subscribe".into(),
        ("user", "set_about") => "user.about".into(),
        ("user", "set_push_name") => "user.pushname".into(),
        ("user", "remove_avatar") => "user.avatar_delete".into(),
        ("user", "my_privacy") => "user.privacy".into(),
        ("user", "set_privacy") => "user.privacy_update".into(),
        ("user", "my_groups") => "user.groups".into(),
        ("user", "my_newsletters") => "user.newsletters".into(),
        ("user", "my_contacts_detailed") => "user.contacts_detailed".into(),
        (area, action) => format!("{area}.{action}"),
    };
    Ok(vec![(op, Args { map, ..Default::default() })])
}

fn send(kind: &str, mut map: Map<String, Value>) -> Result<(String, Args)> {
    let kind = if kind == "document" { "file" } else { kind };
    let mut args = Args::default();
    let mut inline = |key: &str| map.remove(key).filter(|v| !v.is_null());
    let (content, name, mime) = (inline("content_base64"), inline("filename"), inline("mime_type"));
    match (kind, content) {
        ("image" | "video" | "audio" | "file" | "sticker", Some(Value::String(content))) => {
            let mut file: File = media::from_base64(&content, name.as_ref().and_then(Value::as_str).unwrap_or_default())?;
            if let Some(mime) = mime.as_ref().and_then(Value::as_str) {
                file.mime = mime.to_ascii_lowercase();
            }
            args.files.insert(kind.into(), file);
        }
        (_, Some(_)) => return Err(ApiError::invalid("content_base64: must be base64 text, for image, video, audio, document or sticker")),
        _ => {}
    }
    let op = match kind {
        "forward" => "message.forward".to_owned(),
        "presence" => {
            let state = map.remove("presence").unwrap_or_default();
            map.insert("type".into(), state);
            "send.presence".into()
        }
        "poll" => {
            map.entry("max_answer").or_insert(json!(1));
            "send.poll".into()
        }
        kind => format!("send.{kind}"),
    };
    args.map = map;
    Ok((op, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_action_reaches_a_known_operation() {
        let known: Vec<&str> = ops::ROUTES.iter().map(|r| r.op).collect();
        assert_eq!(TOOLS.len(), 8);
        for tool in TOOLS.iter() {
            let selector = if tool.name == "whatsapp_send" { "type" } else { "action" };
            for action in tool.input_schema["properties"][selector]["enum"].as_array().unwrap() {
                let map = json!({selector: action, "announce": true, "request_action": "approve", "photo_url": "https://x.test/a.png"});
                let steps = translate(&tool.name, map.as_object().unwrap().clone()).unwrap();
                for (op, _) in steps {
                    assert!(known.contains(&op.as_str()), "{} {action} -> {op}", tool.name);
                }
            }
        }
        assert!(translate("whatsapp_send", json!({"type": "fax"}).as_object().unwrap().clone()).is_err());
        assert!(translate("whatsapp_group", json!({"action": "set_photo"}).as_object().unwrap().clone()).is_err());
    }

    #[test]
    fn inline_files_and_split_settings() {
        let map = json!({"type": "document", "phone": "62811", "content_base64": "aGk=", "filename": "a.txt", "mime_type": "Text/Plain"});
        let (op, args) = translate("whatsapp_send", map.as_object().unwrap().clone()).unwrap().remove(0);
        let file = &args.files["file"];
        assert_eq!((op.as_str(), file.name.as_str(), file.mime.as_str(), &file.data[..]), ("send.file", "a.txt", "text/plain", &b"hi"[..]));
        assert_eq!(args.map.len(), 1);

        let map = json!({"action": "set_settings", "group_id": "1@g.us", "locked": true, "announce": false});
        let steps = translate("whatsapp_group", map.as_object().unwrap().clone()).unwrap();
        assert_eq!(steps.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["group.announce", "group.locked"]);
        assert_eq!(steps[1].1.map, *json!({"group_id": "1@g.us", "locked": true}).as_object().unwrap());
    }
}
