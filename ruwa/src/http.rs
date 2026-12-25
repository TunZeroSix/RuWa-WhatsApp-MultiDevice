//! The web server: REST API, websocket, media files, dashboard and the door to MCP.

use crate::{
    app::App,
    config::{MAX_VIDEO, csv},
    error::{ApiError, Result},
    mcp,
    media::File,
    ops::{self, Args, Route},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{MethodFilter, any, get, on},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, time::Duration};
use subtle::{Choice, ConstantTimeEq};
use tokio::sync::broadcast::error::RecvError;
use tower::ServiceExt;
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};

/// The dashboard is part of the program, so there is nothing else to install.
const PAGE: &str = include_str!("../ui/index.html");
const STYLE: &str = include_str!("../ui/app.css");
const SCRIPT: &str = include_str!("../ui/app.js");

pub fn router(app: Arc<App>) -> Router {
    let base = app.cfg.base_path.clone();
    let at = |path: &str| format!("{base}{path}");
    let mut api = Router::new();
    for route in ops::ROUTES {
        let method = MethodFilter::try_from(Method::from_bytes(route.method.as_bytes()).expect("routes use real methods")).expect("routes use standard methods");
        let handler = move |State(app): State<Arc<App>>, Path(path): Path<HashMap<String, String>>, req: Request| endpoint(app, route, path, req);
        api = api.route(&at(route.path), on(method, handler));
    }
    let mcp = mcp::service(app.clone());
    let mcp = any(move |State(app): State<Arc<App>>, req: Request| async move {
        if !app.settings().mcp_enabled {
            return ApiError::not_found("MCP is switched off in the settings").into_response();
        }
        if let Err(err) = check_origin(&app, req.method(), req.headers(), true) {
            return err.into_response();
        }
        mcp.oneshot(req).await.into_response()
    });
    api = api.route(&at("/mcp"), mcp).route(&at("/ws"), get(websocket));
    if app.cfg.ui_enabled {
        let asset = |kind: &'static str, text: &'static str| get(move || async move { ([(header::CONTENT_TYPE, kind)], text) });
        api = api
            .route(&at("/"), asset("text/html; charset=utf-8", PAGE))
            .route(&at("/app.css"), asset("text/css; charset=utf-8", STYLE))
            .route(&at("/app.js"), asset("text/javascript; charset=utf-8", SCRIPT));
        if !base.is_empty() {
            let home = at("/");
            api = api.route(&base, get(move || async move { Redirect::permanent(&home) }));
        }
    }
    api = api.fallback(|| async { ApiError::not_found("no such address") });
    api = api.layer(DefaultBodyLimit::max(MAX_VIDEO as usize + (1 << 20)));

    let statics = Router::new().route(&at("/statics/{*path}"), get(static_file));
    let lock = middleware::from_fn_with_state(app.clone(), authenticate);
    let mut all = if app.cfg.statics_require_auth {
        api.merge(statics).layer(lock)
    } else {
        api.layer(lock).merge(statics)
    };
    all = all.route("/health", get(health)).layer(middleware::from_fn_with_state(app.clone(), shield));
    if let Some(cors) = cors(&app.cfg.cors_allowed_origins) {
        all = all.layer(cors);
    }
    all.with_state(app)
}

fn cors(raw: &str) -> Option<CorsLayer> {
    let origins = csv(raw);
    if origins.is_empty() {
        return None;
    }
    let allow = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o.trim_end_matches('/')).ok()))
    };
    let name = HeaderName::from_static;
    Some(
        CorsLayer::new()
            .allow_origin(allow)
            .allow_methods([Method::GET, Method::POST, Method::HEAD, Method::PUT, Method::PATCH, Method::DELETE])
            .allow_headers([
                header::ORIGIN, header::CONTENT_TYPE, header::ACCEPT, header::AUTHORIZATION, name("x-device-id"), name("idempotency-key"),
                name("mcp-session-id"), name("mcp-protocol-version"),
            ])
            .expose_headers([name("mcp-session-id")]),
    )
}

async fn health() -> &'static str {
    "OK"
}

// ---- who may come in ----

/// Without a password, a web page could point its own domain at this server and use it through
/// the visitor's browser. Such requests carry that domain as host, so only known hosts pass.
fn host_allowed(app: &App, headers: &HeaderMap, uri_host: Option<&str>) -> bool {
    if app.cfg.allow_unauthenticated || !app.cfg.basic_auth.is_empty() {
        return true;
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).or(uri_host).unwrap_or_default();
    let Ok(url) = url::Url::parse(&format!("http://{host}")) else { return false };
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost" || csv(&app.cfg.allowed_hosts).iter().any(|h| h.eq_ignore_ascii_case(name)),
        Some(_) => true,
        None => false,
    }
}

async fn shield(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let mut response = if req.uri().path() == "/health" || host_allowed(&app, req.headers(), req.uri().authority().map(|a| a.as_str())) {
        next.run(req).await
    } else {
        ApiError::new(403, "HOST_NOT_ALLOWED", "this host name is not allowed; set APP_ALLOWED_HOSTS or APP_BASIC_AUTH").into_response()
    };
    let headers = response.headers_mut();
    let mut add = |name: HeaderName, value: &'static str| {
        headers.entry(name).or_insert(HeaderValue::from_static(value));
    };
    add(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    add(header::X_FRAME_OPTIONS, "DENY");
    add(header::REFERRER_POLICY, "same-origin");
    add(header::CACHE_CONTROL, "no-store");
    add(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data: blob: https://*.whatsapp.net; media-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
    );
    response
}

async fn authenticate(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let accounts = app.cfg.accounts().unwrap_or_default();
    // A setting that cannot be read must lock the door, not open it.
    let open = app.cfg.basic_auth.trim().is_empty();
    if open || credentials(&req).is_some_and(|given| known(&accounts, &given)) {
        return next.run(req).await;
    }
    let mut response = ApiError::new(401, "UNAUTHORIZED", "user name or password is wrong").into_response();
    response.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"RuWa\", charset=\"UTF-8\""));
    response
}

/// Browsers cannot set headers on a websocket, so there the login may come in the address.
fn credentials(req: &Request) -> Option<(String, String)> {
    let from_header = req.headers().get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()).map(str::to_owned);
    let raw = from_header.or_else(|| {
        let upgrade = req.headers().get(header::UPGRADE).and_then(|h| h.to_str().ok()).is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
        upgrade.then(|| query(req).remove("authorization")).flatten()
    })?;
    // A plus sign in an address is read as a space.
    let raw = raw.trim();
    let token = match raw.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("basic") => token.replace(' ', "+"),
        _ => raw.replace(' ', "+"),
    };
    let text = String::from_utf8(STANDARD.decode(token.trim()).ok()?).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.into(), pass.into()))
}

/// Compares hashes of every account, so the time taken tells nothing about the right answer.
fn known(accounts: &[(String, String)], given: &(String, String)) -> bool {
    let hash = |text: &str| Sha256::digest(text);
    let (user, pass) = (hash(&given.0), hash(&given.1));
    let mut found = Choice::from(0);
    for (u, p) in accounts {
        found |= hash(u).ct_eq(&user) & hash(p).ct_eq(&pass);
    }
    found.into()
}

fn origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    match url.origin() {
        url::Origin::Opaque(_) => Some(raw.trim().trim_end_matches('/').to_ascii_lowercase()),
        origin => Some(origin.ascii_serialization()),
    }
}

/// Refuses changes asked for by other websites open in the same browser. Programs that are not
/// browsers send none of these headers and pass.
fn check_origin(app: &App, method: &Method, headers: &HeaderMap, changes: bool) -> Result<()> {
    if !changes {
        return Ok(());
    }
    let text = |name: HeaderName| headers.get(name).map(|h| h.to_str().unwrap_or("null").trim().to_owned()).filter(|h| !h.is_empty());
    let site = text(HeaderName::from_static("sec-fetch-site")).unwrap_or_default().to_ascii_lowercase();
    let sources: Vec<String> = [header::ORIGIN, header::REFERER].into_iter().filter_map(text).collect();
    let fine = if sources.is_empty() {
        // A page can hide where it comes from, but not that it runs in a browser.
        let hidden = matches!(*method, Method::GET | Method::HEAD) && site.is_empty() && text(header::USER_AGENT).is_some_and(|a| a.contains("Mozilla/"));
        !hidden && matches!(site.as_str(), "" | "same-origin" | "none")
    } else {
        let host = text(header::HOST).unwrap_or_default();
        let mut trusted: Vec<String> = csv(&app.cfg.trusted_origins);
        trusted.extend(csv(&app.cfg.cors_allowed_origins));
        trusted.extend([format!("http://{host}"), format!("https://{host}")]);
        let trusted: Vec<String> = trusted.iter().filter_map(|o| origin(o)).collect();
        sources.iter().all(|s| origin(s).is_some_and(|s| trusted.contains(&s)))
    };
    if fine { Ok(()) } else { Err(ApiError::new(403, "CROSS_SITE_REQUEST_BLOCKED", "browser request origin is not allowed")) }
}

// ---- REST ----

/// Header values are percent-encoded when they hold more than plain letters.
pub fn header_text(headers: &HeaderMap, name: &str) -> String {
    let raw = headers.get(name).map(|h| String::from_utf8_lossy(h.as_bytes()).trim().to_owned()).unwrap_or_default();
    let pair = format!("v={}", raw.replace('&', "%26"));
    url::form_urlencoded::parse(pair.as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn query(req: &Request) -> HashMap<String, String> {
    url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()).into_owned().collect()
}

/// A repeated form field becomes a list.
fn add(map: &mut Map<String, Value>, key: String, value: String) {
    let key = key.trim_end_matches("[]").to_owned();
    let value = Value::String(value);
    match map.get_mut(&key) {
        None => {
            map.insert(key, value);
        }
        Some(Value::Array(items)) => items.push(value),
        Some(first) => *first = json!([first.take(), value]),
    }
}

async fn read(req: Request, path: HashMap<String, String>) -> Result<(Args, String)> {
    let mut args = Args { idempotency_key: header_text(req.headers(), "idempotency-key"), ..Default::default() };
    let mut device = header_text(req.headers(), "x-device-id");
    for (key, value) in url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()) {
        if key == "device_id" {
            if device.is_empty() {
                device = value.trim().to_owned();
            }
        } else {
            add(&mut args.map, key.into_owned(), value.into_owned());
        }
    }
    let kind = req.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let mut body = Map::new();
    if kind.starts_with("multipart/form-data") {
        let bad = |err: axum::extract::multipart::MultipartError| {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                return ApiError::new(413, "PAYLOAD_TOO_LARGE", "the upload is too large");
            }
            ApiError::invalid(format!("the form could not be read: {err}"))
        };
        let mut form = Multipart::from_request(req, &()).await.map_err(|err| ApiError::invalid(err.to_string()))?;
        while let Some(field) = form.next_field().await.map_err(bad)? {
            let key = field.name().unwrap_or_default().to_owned();
            if let Some(name) = field.file_name().map(crate::media::safe_name) {
                let mime = field.content_type().unwrap_or_default().to_ascii_lowercase();
                let data = field.bytes().await.map_err(bad)?;
                // Browsers send an empty, nameless file when nothing was chosen.
                if !data.is_empty() || !name.is_empty() {
                    args.files.insert(key, File { name, mime, data });
                }
            } else {
                add(&mut body, key, field.text().await.map_err(bad)?);
            }
        }
    } else {
        let raw = bytes::Bytes::from_request(req, &()).await.map_err(|err| {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                return ApiError::new(413, "PAYLOAD_TOO_LARGE", "the request is too large");
            }
            ApiError::invalid(err.to_string())
        })?;
        if kind.starts_with("application/x-www-form-urlencoded") {
            for (key, value) in url::form_urlencoded::parse(&raw) {
                add(&mut body, key.into_owned(), value.into_owned());
            }
        } else if !raw.iter().all(u8::is_ascii_whitespace) {
            body = serde_json::from_slice::<Option<_>>(&raw).map(Option::unwrap_or_default).map_err(|err| ApiError::invalid(format!("the body must be a JSON object: {err}")))?;
        }
    }
    args.map.extend(body);
    args.map.extend(path.into_iter().map(|(key, value)| (key, json!(value))));
    Ok((args, device))
}

async fn endpoint(app: Arc<App>, route: &'static Route, path: HashMap<String, String>, req: Request) -> Response {
    match respond(app, route, path, req).await {
        Ok(response) => response,
        Err(err) => err.into_response(),
    }
}

async fn respond(app: Arc<App>, route: &'static Route, path: HashMap<String, String>, req: Request) -> Result<Response> {
    let changes = route.method != "GET" || matches!(route.op, "device.login" | "group.invite_link");
    check_origin(&app, req.method(), req.headers(), changes)?;
    let (args, device) = read(req, path).await?;
    let op = route.op;
    // Its own task, so a client that hangs up cannot stop a send half way.
    let done = tokio::spawn(async move {
        if op.starts_with("app.") || op.starts_with("device.") {
            ops::device::run(&app, op, &args).await
        } else {
            ops::run(&app, &app.resolve(&device)?, op, args).await
        }
    });
    let reply = done.await.map_err(|_| ApiError::internal("the action failed unexpectedly"))??;
    if op == "group.export" {
        let text = reply.results["csv"].as_str().unwrap_or_default().to_owned();
        let headers = [(header::CONTENT_TYPE, "text/csv; charset=utf-8"), (header::CONTENT_DISPOSITION, "attachment; filename=\"participants.csv\"")];
        return Ok((headers, text).into_response());
    }
    let mut body = json!({"code": "SUCCESS", "message": reply.message});
    if !reply.results.is_null() {
        body["results"] = reply.results;
    }
    Ok(Json(body).into_response())
}

// ---- media files ----

/// Pictures, sound and video show in the browser. Everything else is only downloaded, so a file
/// somebody sent can never run as part of the dashboard.
async fn static_file(State(app): State<Arc<App>>, req: Request) -> Response {
    let (mut parts, _) = req.into_parts();
    let prefix = app.cfg.base_path.len() + "/statics".len();
    let Ok(uri) = parts.uri.path()[prefix..].parse() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    parts.uri = uri;
    let files = ServeDir::new(app.cfg.data_dir.join("statics")).append_index_html_on_directories(false);
    let mut response = files.oneshot(Request::from_parts(parts, Body::empty())).await.into_response();
    if !response.status().is_success() && response.status() != StatusCode::NOT_MODIFIED {
        return response;
    }
    let headers = response.headers_mut();
    let kind = headers.get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or_default();
    let shown = (kind.starts_with("image/") && kind != "image/svg+xml") || kind.starts_with("audio/") || kind.starts_with("video/");
    if !shown {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
        headers.insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment"));
    }
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    response
}

// ---- live updates ----

/// `device_id` picks one account, `*` all of them. Webhook events come only when `events` lists them.
async fn websocket(State(app): State<Arc<App>>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if let Err(err) = check_origin(&app, &Method::POST, &headers, true) {
        return err.into_response();
    }
    let device = q.get("device_id").cloned().unwrap_or_default();
    let events: Vec<String> = csv(q.get("events").map(String::as_str).unwrap_or_default()).iter().map(|e| e.to_ascii_lowercase()).collect();
    ws.max_message_size(64 << 10).on_upgrade(move |socket| live(app, socket, device, events))
}

async fn live(app: Arc<App>, mut socket: WebSocket, device: String, events: Vec<String>) {
    let mut frames = app.frames.subscribe();
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    loop {
        let out = tokio::select! {
            frame = frames.recv() => match frame {
                Ok(f) => {
                    let mine = device == "*" || !device.is_empty() && device == f.device_id;
                    let wanted = f.event.is_none_or(|e| events.iter().any(|x| x == "*" || *x == e.to_ascii_lowercase()));
                    if !(mine && wanted) { continue }
                    Message::Text(f.text.into())
                }
                // Too slow to keep up. Closing makes the client reconnect and load the current state.
                Err(RecvError::Lagged(_) | RecvError::Closed) => return,
            },
            _ = ping.tick() => Message::Ping(Default::default()),
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let request: Value = serde_json::from_str(&text).unwrap_or_default();
                    if request["code"] != "FETCH_DEVICES" { continue }
                    let list: Vec<Value> = app.devices().iter().filter(|d| device == "*" || d.id == device).map(|d| d.json()).collect();
                    Message::Text(json!({"code": "LIST_DEVICES", "message": "Device found", "result": list}).to_string().into())
                }
                Some(Ok(_)) => continue,
                _ => return,
            },
        };
        let sent = tokio::time::timeout(Duration::from_secs(10), socket.send(out)).await;
        if !matches!(sent, Ok(Ok(()))) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use clap::Parser;

    struct Server {
        app: Arc<App>,
        router: Router,
        dir: std::path::PathBuf,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn server(flags: &[&str]) -> Server {
        let dir = std::env::temp_dir().join(format!("ruwa-test-{}", uuid::Uuid::new_v4()));
        let mut args = vec!["ruwa", "--data-dir", dir.to_str().unwrap()];
        args.extend(flags);
        let app = App::open(Config::parse_from(args).checked().unwrap()).await.unwrap();
        Server { router: router(app.clone()), app, dir }
    }

    impl Server {
        async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: impl Into<Body>) -> (u16, HeaderMap, String) {
            let mut req = Request::builder().method(method).uri(path).header("host", "localhost:3000");
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let response = self.router.clone().oneshot(req.body(body.into()).unwrap()).await.unwrap();
            let (status, headers) = (response.status().as_u16(), response.headers().clone());
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, headers, String::from_utf8_lossy(&body).into_owned())
        }

        async fn json(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
            let (status, _, text) = self.send(method, path, &[("content-type", "application/json")], body.to_string()).await;
            (status, serde_json::from_str(&text).unwrap_or(Value::Null))
        }

        async fn mcp(&self, headers: &[(&str, &str)], method: &str, params: Value) -> Value {
            let mut all = vec![("content-type", "application/json"), ("accept", "application/json, text/event-stream")];
            all.extend(headers);
            let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            let (status, _, text) = self.send("POST", "/mcp", &all, body.to_string()).await;
            assert_eq!(status, 200, "{text}");
            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| panic!("{text}"))["result"].take()
        }
    }

    #[tokio::test]
    async fn manages_several_accounts_and_settings() {
        let s = server(&[]).await;
        for id in ["shop", "home"] {
            let (status, body) = s.json("POST", "/devices", json!({"device_id": id})).await;
            assert_eq!((status, body["code"].as_str(), body["results"]["id"].as_str()), (200, Some("SUCCESS"), Some(id)), "{body}");
        }
        assert_eq!(s.json("POST", "/devices", json!({"device_id": "shop"})).await.0, 409);
        assert_eq!(s.json("GET", "/devices", Value::Null).await.1["results"].as_array().unwrap().len(), 2);
        assert_eq!(s.json("PATCH", "/devices/shop", json!({"display_name": "My shop"})).await.1["results"]["display_name"], "My shop");

        // With two accounts a request must say which one it is for.
        let (status, body) = s.json("GET", "/chats", Value::Null).await;
        assert_eq!((status, body["code"].as_str()), (400, Some("DEVICE_ID_REQUIRED")));
        assert_eq!(s.json("GET", "/chats?device_id=nope", Value::Null).await.0, 404);
        let (status, _, body) = s.send("GET", "/chats", &[("x-device-id", "sho%70")], "").await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = s.json("POST", "/send/message?device_id=shop", json!({"phone": "628123", "message": "hi"})).await;
        assert_eq!((status, body["code"].as_str()), (409, Some("DEVICE_NOT_READY")));

        let (status, body) = s.json("PATCH", "/app/settings", json!({"auto_reply": "Back soon", "webhook_secret": "very-private"})).await;
        assert_eq!((status, body["results"]["auto_reply"].as_str()), (200, Some("Back soon")));
        assert!(!body.to_string().contains("very-private"));
        assert_eq!(s.json("PATCH", "/app/settings", json!({"nonsense": 1})).await.0, 400);

        assert_eq!(s.json("DELETE", "/devices/home", Value::Null).await.0, 200);
        assert_eq!(s.app.devices().len(), 1);
        assert_eq!(s.json("GET", "/nowhere", Value::Null).await.0, 404);
    }

    #[tokio::test]
    async fn a_password_protects_everything_but_health_and_media() {
        let s = server(&["--basic-auth", "ann:p+ss,bob:x", "--host", "0.0.0.0"]).await;
        let login = |text: &str| format!("Basic {}", STANDARD.encode(text));
        for path in ["/", "/devices", "/app.js", "/mcp", "/ws", "/nowhere"] {
            assert_eq!(s.send("GET", path, &[], "").await.0, 401, "{path}");
        }
        for (given, status) in [("ann:p+ss", 200), ("bob:x", 200), ("ann:x", 401), ("bob:", 401), ("nobody", 401)] {
            assert_eq!(s.send("GET", "/devices", &[("authorization", &login(given))], "").await.0, status, "{given}");
        }
        assert_eq!(s.send("GET", "/health", &[], "").await.0, 200);
        // The address may carry the login only for a websocket.
        let token = STANDARD.encode("ann:p+ss");
        assert_eq!(s.send("GET", &format!("/devices?authorization={token}"), &[], "").await.0, 401);
        assert_ne!(s.send("GET", &format!("/ws?authorization={token}"), &[("upgrade", "websocket")], "").await.0, 401);
    }

    #[test]
    fn refuses_unsafe_startup() {
        let checked = |flags: &[&str]| Config::parse_from([&["ruwa"], flags].concat()).checked();
        assert!(checked(&["--host", "0.0.0.0"]).unwrap_err().contains("password"));
        assert!(checked(&["--basic-auth", "nocolon"]).is_err());
        assert!(checked(&["--host", "0.0.0.0", "--allow-unauthenticated", "true"]).is_ok());
        assert_eq!(checked(&["--base-path", "wa/"]).unwrap().base_path, "/wa");
    }

    #[tokio::test]
    async fn other_websites_cannot_give_orders() {
        let s = server(&["--trusted-origins", "https://panel.test"]).await;
        s.json("POST", "/devices", json!({"device_id": "a"})).await;
        for (method, path, headers, status) in [
            ("POST", "/app/settings/reset", vec![("origin", "https://evil.test")], 403),
            ("POST", "/app/settings/reset", vec![("origin", "null")], 403),
            ("POST", "/app/settings/reset", vec![("sec-fetch-site", "cross-site")], 403),
            ("GET", "/devices/a/login", vec![("referer", "https://evil.test/x")], 403),
            ("GET", "/devices/a/login", vec![("user-agent", "Mozilla/5.0")], 403),
            ("POST", "/mcp", vec![("origin", "https://evil.test")], 403),
            ("GET", "/devices", vec![("host", "evil.test")], 403),
            ("POST", "/app/settings/reset", vec![("origin", "https://panel.test")], 200),
            ("POST", "/app/settings/reset", vec![("origin", "http://localhost:3000")], 200),
            ("POST", "/app/settings/reset", vec![], 200),
        ] {
            let mut req = Request::builder().method(method).uri(path);
            if !headers.iter().any(|h| h.0 == "host") {
                req = req.header("host", "localhost:3000");
            }
            for (name, value) in &headers {
                req = req.header(*name, *value);
            }
            let got = s.router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status().as_u16();
            assert_eq!(got, status, "{method} {path} {headers:?}");
        }
    }

    #[tokio::test]
    async fn forms_files_and_lists_arrive_as_arguments() {
        let body = "--B\r\nContent-Disposition: form-data; name=\"phone\"\r\n\r\n628\r\n\
            --B\r\nContent-Disposition: form-data; name=\"mentions\"\r\n\r\na\r\n\
            --B\r\nContent-Disposition: form-data; name=\"mentions\"\r\n\r\nb\r\n\
            --B\r\nContent-Disposition: form-data; name=\"image\"; filename=\"../p.png\"\r\nContent-Type: image/png\r\n\r\nPNG\r\n\
            --B\r\nContent-Disposition: form-data; name=\"video\"; filename=\"\"\r\nContent-Type: application/octet-stream\r\n\r\n\r\n--B--\r\n";
        let req = |kind: &str, body: &str| Request::post("/x/7?limit=5&device_id=q").header("content-type", kind).body(Body::from(body.to_owned())).unwrap();
        let path = || HashMap::from([("id".to_owned(), "7".to_owned())]);
        let (args, device) = read(req("multipart/form-data; boundary=B", body), path()).await.unwrap();
        assert_eq!(Value::Object(args.map), json!({"phone": "628", "mentions": ["a", "b"], "limit": "5", "id": "7"}));
        assert_eq!((device.as_str(), args.files.len(), &args.files["image"].data[..]), ("q", 1, &b"PNG"[..]));
        assert!(!args.files["image"].name.contains('/'));

        let (args, _) = read(req("application/x-www-form-urlencoded", "a=1+2&id=9"), path()).await.unwrap();
        assert_eq!(Value::Object(args.map), json!({"a": "1 2", "limit": "5", "id": "7"}));
        assert!(read(req("application/json", "[1]"), path()).await.is_err());
    }

    #[tokio::test]
    async fn stored_files_cannot_run_in_the_browser() {
        let s = server(&["--base-path", "/wa"]).await;
        std::fs::write(s.app.cfg.media_dir().join("a.html"), "<script>").unwrap();
        std::fs::write(s.app.cfg.media_dir().join("b c.png"), "x").unwrap();
        let (status, headers, _) = s.send("GET", "/wa/statics/media/a.html", &[], "").await;
        assert_eq!((status, headers["content-type"].to_str().unwrap(), headers["content-disposition"].to_str().unwrap()), (200, "application/octet-stream", "attachment"));
        let (status, headers, body) = s.send("GET", "/wa/statics/media/b%20c.png", &[], "").await;
        assert_eq!((status, headers["content-type"].to_str().unwrap(), body.as_str()), (200, "image/png", "x"));
        assert!(headers["content-security-policy"].to_str().unwrap().starts_with("sandbox"));
        for path in ["/wa/statics/../storages/ruwa.db", "/wa/statics/%2e%2e/storages/ruwa.db", "/wa/statics/..%2fstorages/ruwa.db", "/wa/statics/media/"] {
            assert_ne!(s.send("GET", path, &[], "").await.0, 200, "{path}");
        }
        assert_eq!(s.send("GET", "/wa/", &[], "").await.0, 200);
        assert_eq!(s.send("GET", "/wa", &[], "").await.0, 308);
    }

    #[tokio::test]
    async fn assistants_can_list_and_use_tools() {
        let s = server(&[]).await;
        for id in ["shop", "home"] {
            s.json("POST", "/devices", json!({"device_id": id})).await;
        }
        let start = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}});
        assert_eq!(s.mcp(&[], "initialize", start).await["serverInfo"]["name"], "ruwa");
        assert_eq!(s.mcp(&[], "tools/list", json!({})).await["tools"].as_array().unwrap().len(), 8);

        let call = |name: &str, arguments: Value| json!({"name": name, "arguments": arguments});
        let found = s.mcp(&[], "tools/call", call("whatsapp_app", json!({"action": "list_devices"}))).await;
        assert_eq!(found["structuredContent"]["data"].as_array().unwrap().len(), 2, "{found}");
        let status = s.mcp(&[("x-device-id", "home")], "tools/call", call("whatsapp_app", json!({"action": "status"}))).await;
        assert_eq!(status["structuredContent"]["device_id"], "home", "{status}");
        // The argument wins over the header.
        let chats = s.mcp(&[("x-device-id", "nope")], "tools/call", call("whatsapp_chat", json!({"action": "list_chats", "device_id": "shop"}))).await;
        assert_eq!(chats["isError"], false, "{chats}");
        let lost = s.mcp(&[], "tools/call", call("whatsapp_send", json!({"type": "text", "phone": "628123", "message": "x"}))).await;
        assert!(lost["isError"] == true && lost["content"][0]["text"].as_str().unwrap().contains("DEVICE_ID_REQUIRED"), "{lost}");

        s.json("PATCH", "/app/settings", json!({"mcp_enabled": false})).await;
        assert_eq!(s.send("POST", "/mcp", &[], "{}").await.0, 404);
    }

    #[tokio::test]
    async fn schedules_use_the_default_time_zone() {
        let s = server(&["--timezone", "Asia/Jakarta"]).await;
        s.json("POST", "/devices", json!({"device_id": "shop"})).await;
        let (status, body) = s.json("POST", "/send/message", json!({"phone": "628123456789", "message": "hi", "scheduled_at": "2999-01-01T00:00:00Z"})).await;
        assert_eq!(status, 200, "{body}");
        let list = s.json("GET", "/send/schedules", Value::Null).await.1;
        assert_eq!(list["results"]["data"][0]["timezone"], "Asia/Jakarta", "{list}");
    }
}
