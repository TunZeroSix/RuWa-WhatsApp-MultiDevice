//! One linked WhatsApp account: signing in, connecting, and cleaning up.

use crate::{
    app::App,
    config::{VERSION, redact_proxy, validate_headers, validate_http_url, validate_proxy, validate_secret},
    error::{ApiError, Result},
    events, proxy,
    store::{DeviceField, DeviceRow, DeviceWebhook, now, rfc3339},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use whatsapp_rust::{
    features::PresencePolicy, http::UreqHttpClient, pair_code::PairCodeOptions, prelude::*,
    transport::TokioWebSocketTransportFactory, wacore::store::DevicePropsOverride,
};

#[derive(Clone, Debug)]
pub struct Info {
    pub display_name: String,
    pub push_name: String,
    pub jid: String,
    pub lid: String,
    pub proxy_url: String,
    pub webhook: DeviceWebhook,
}

#[derive(Clone, Debug)]
pub struct Qr {
    pub code: String,
    pub seconds: u64,
    pub expires_at: i64,
    pub image: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub enum Passkey {
    #[default]
    None,
    AwaitingResponse(Value),
    AwaitingConfirmation {
        code: String,
        skip_handoff_ux: bool,
    },
}

struct Running {
    client: Arc<Client>,
    handle: BotHandle,
}

pub struct Device {
    pub id: String,
    pub store_id: i32,
    pub created_at: i64,
    info: Mutex<Info>,
    running: Mutex<Option<Running>>,
    pub qr: watch::Sender<Option<Qr>>,
    pub passkey: Mutex<Passkey>,
    /// Set while an API caller unlinks the account, so WhatsApp's echo of it is not news.
    leaving: AtomicBool,
    /// Starting, stopping and removing happen one at a time.
    lifecycle: AsyncMutex<()>,
}

/// Passes events on without dropping any; one worker per account keeps them in order.
struct Forward(mpsc::UnboundedSender<Arc<Event>>);

impl EventHandler for Forward {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.0.send(event);
    }
}

pub fn validate_id(id: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " ._@:+-".contains(c);
    if id.trim().is_empty() || id.len() > 100 || !id.chars().all(allowed) {
        return Err(ApiError::invalid("device_id must be 1 to 100 letters, digits, spaces or . _ @ : + -"));
    }
    Ok(())
}

pub fn validate_webhook(hook: &DeviceWebhook) -> Result<()> {
    if !hook.webhook_url.is_empty() {
        validate_http_url(&hook.webhook_url).map_err(|_| ApiError::invalid("webhook_url must be a valid http(s) URL"))?;
    }
    validate_secret(&hook.webhook_secret)?;
    validate_headers(&hook.webhook_headers)
}

/// Credentials are write-only on every management route.
pub fn webhook_fields(hook: &DeviceWebhook) -> Value {
    json!({
        "webhook_url": hook.webhook_url,
        "webhook_secret_set": !hook.webhook_secret.is_empty(),
        "webhook_headers_set": !hook.webhook_headers.is_empty(),
        "webhook_events": hook.webhook_events,
        "webhook_insecure_skip_verify": hook.webhook_insecure_skip_verify,
    })
}

impl Device {
    pub fn new(row: DeviceRow) -> Self {
        Self {
            id: row.device_id,
            store_id: row.store_id,
            created_at: row.created_at,
            info: Mutex::new(Info {
                display_name: row.display_name,
                push_name: String::new(),
                jid: row.jid,
                lid: row.lid,
                proxy_url: row.proxy_url,
                webhook: row.webhook,
            }),
            running: Mutex::new(None),
            qr: watch::Sender::new(None),
            passkey: Mutex::default(),
            leaving: AtomicBool::new(false),
            lifecycle: AsyncMutex::new(()),
        }
    }

    pub async fn create(app: &Arc<App>, id: &str, name: &str, proxy_url: &str, webhook: DeviceWebhook) -> Result<Arc<Self>> {
        let id = if id.is_empty() { uuid::Uuid::new_v4().to_string() } else { id.to_owned() };
        validate_id(&id)?;
        validate_proxy(proxy_url)?;
        validate_webhook(&webhook)?;
        let exists = || ApiError::new(409, "DEVICE_ALREADY_EXISTS", format!("device {id} already exists"));
        if app.device(&id).is_ok() {
            return Err(exists());
        }
        let session = app.sessions.create_device().await?;
        let store_id = session.device_id();
        if let Err(err) = app.store.add_device(&id, store_id, name, proxy_url, &webhook) {
            app.sessions.remove_device(store_id).await?;
            return Err(if err.message.contains("UNIQUE") { exists() } else { err });
        }
        let row = app.store.device(&id)?.ok_or_else(|| ApiError::internal("device was not saved"))?;
        let dev = Arc::new(Self::new(row));
        app.insert_device(dev.clone());
        app.notify(&id, "DEVICE_ADDED", format!("Device {id} added"), Value::Null);
        Ok(dev)
    }

    fn lock(&self) -> MutexGuard<'_, Info> {
        self.info.lock().unwrap()
    }

    pub fn info(&self) -> Info {
        self.lock().clone()
    }

    pub fn client(&self) -> Option<Arc<Client>> {
        self.running.lock().unwrap().as_ref().map(|r| r.client.clone())
    }

    pub fn is_connected(&self) -> bool {
        self.client().is_some_and(|c| c.is_socket_connected())
    }

    pub fn is_logged_in(&self) -> bool {
        self.client().is_some_and(|c| c.is_logged_in())
    }

    /// The client, once it can send. The error says what is missing.
    pub fn ready(&self) -> Result<Arc<Client>> {
        let client = self.client().ok_or_else(|| ApiError::not_ready("WhatsApp client is not initialized"))?;
        if !client.is_socket_connected() {
            return Err(ApiError::not_ready("WhatsApp is disconnected, please reconnect"));
        }
        if !client.is_logged_in() {
            return Err(ApiError::not_ready("WhatsApp is not logged in"));
        }
        Ok(client)
    }

    pub fn state(&self) -> &'static str {
        match self.client() {
            Some(c) if c.is_logged_in() => "logged_in",
            Some(c) if c.is_socket_connected() => "connected",
            Some(_) => "connecting",
            None => "disconnected",
        }
    }

    pub fn json(&self) -> Value {
        let info = self.info();
        let mut out = json!({
            "id": self.id,
            "state": self.state(),
            "display_name": if info.display_name.is_empty() { &info.push_name } else { &info.display_name },
            "created_at": rfc3339(self.created_at),
        });
        if !info.jid.is_empty() {
            out["phone_number"] = json!(info.jid.split('@').next());
            out["jid"] = json!(info.jid);
        }
        if !info.proxy_url.is_empty() {
            out["proxy_url"] = json!(redact_proxy(&info.proxy_url));
        }
        out
    }

    // ---- connecting ----

    pub async fn start(self: &Arc<Self>, app: &Arc<App>) -> Result<Arc<Client>> {
        let _guard = self.lifecycle.lock().await;
        self.start_locked(app).await
    }

    async fn start_locked(self: &Arc<Self>, app: &Arc<App>) -> Result<Arc<Client>> {
        if let Some(client) = self.client() {
            return Ok(client);
        }
        self.leaving.store(false, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        let mut props = DevicePropsOverride::new()
            .with_os(if app.cfg.os.is_empty() { format!("RuWa {VERSION}") } else { app.cfg.os.clone() })
            .with_platform_type(wa::device_props::PlatformType::CHROME);
        if app.cfg.full_history_sync {
            let mut history = wa::device_props::HistorySyncConfig::default();
            history.full_sync_days_limit = Some(app.cfg.full_history_days);
            history.full_sync_size_mb_limit = Some(app.cfg.full_history_size_mb);
            history.storage_quota_mb = Some(app.cfg.full_history_size_mb);
            props.platform_type = Some(wa::device_props::PlatformType::DESKTOP);
            props.require_full_sync = Some(true);
            props.history_sync_config = Some(history);
        }
        let builder = Bot::builder()
            .with_backend(app.sessions.store(self.store_id))
            .with_event_handler(Forward(tx))
            // Staying "online" around the clock would silence notifications on the phone.
            .with_presence_policy(PresencePolicy::Manual)
            .with_device_props(props);
        let proxy = Some(self.info().proxy_url).filter(|p| !p.is_empty()).unwrap_or(app.settings().proxy);
        let bot = if proxy.is_empty() {
            builder.build().await?
        } else {
            let url = url::Url::parse(&proxy)?;
            builder
                .with_transport_factory(TokioWebSocketTransportFactory::new().with_dialer(proxy::ProxyDialer(url)))
                .with_http_client(UreqHttpClient::with_agent(proxy::media_agent(&proxy)?))
                .build()
                .await?
        };
        let client = bot.client();
        tokio::spawn(events::run(app.clone(), self.clone(), client.clone(), rx));
        *self.running.lock().unwrap() = Some(Running { client: client.clone(), handle: bot.spawn() });
        Ok(client)
    }

    async fn stop_locked(&self) {
        let running = self.running.lock().unwrap().take();
        self.set_qr(None);
        *self.passkey.lock().unwrap() = Passkey::None;
        if let Some(running) = running
            && tokio::time::timeout(Duration::from_secs(10), running.handle.shutdown()).await.is_err()
        {
            log::warn!("{}: closing the connection took too long", self.id);
        }
    }

    pub async fn stop(&self) {
        let _guard = self.lifecycle.lock().await;
        self.stop_locked().await;
    }

    pub async fn reconnect(self: &Arc<Self>, app: &Arc<App>) -> Result<()> {
        let _guard = self.lifecycle.lock().await;
        self.stop_locked().await;
        self.start_locked(app).await?;
        Ok(())
    }

    // ---- signing in ----

    fn check_not_logged_in(&self) -> Result<()> {
        if self.is_logged_in() || !self.info().jid.is_empty() {
            return Err(ApiError::new(400, "ALREADY_LOGGED_IN", "you are already logged in."));
        }
        Ok(())
    }

    /// Returns the QR code to show now. Asking again after it expires returns the next one.
    pub async fn login_qr(self: &Arc<Self>, app: &Arc<App>) -> Result<Qr> {
        self.check_not_logged_in()?;
        let mut codes = self.qr.subscribe();
        self.start(app).await?;
        let fresh = codes.wait_for(|qr| qr.as_ref().is_some_and(|q| q.expires_at > now()));
        let found = match tokio::time::timeout(Duration::from_secs(30), fresh).await {
            Ok(Ok(qr)) => qr.clone(),
            _ => None,
        };
        if found.is_none() {
            self.stop().await;
        }
        found.ok_or_else(|| ApiError::new(500, "QR_CHANNEL_ERROR", "WhatsApp did not send a QR code; check the connection and try again"))
    }

    pub async fn login_code(self: &Arc<Self>, app: &Arc<App>, phone: &str) -> Result<String> {
        let phone: String = phone.chars().filter(|c| !" +-()".contains(*c)).collect();
        if !(7..=15).contains(&phone.len()) || !phone.chars().all(|c| c.is_ascii_digit()) || phone.starts_with('0') {
            return Err(ApiError::invalid("phone must be in international format, for example 628123456789"));
        }
        self.check_not_logged_in()?;
        let client = self.start(app).await?;
        client.wait_for_socket_ready(Duration::from_secs(20)).await?;
        let options = PairCodeOptions { phone_number: phone, ..Default::default() };
        Ok(client.pair_with_code(options).await?)
    }

    pub fn set_qr(&self, qr: Option<Qr>) {
        if let Some(old) = self.qr.send_replace(qr) {
            let _ = std::fs::remove_file(old.image);
        }
    }

    pub fn set_identity(&self, app: &App, jid: &str, lid: &str) -> Result<()> {
        app.store.set_identity(&self.id, jid, lid)?;
        let mut info = self.lock();
        info.jid = jid.into();
        info.lid = lid.into();
        Ok(())
    }

    pub fn set_push_name(&self, name: &str) {
        if !name.is_empty() {
            self.lock().push_name = name.into();
        }
    }

    /// Unlinks the number but keeps the account slot, its settings and its history.
    pub async fn logout(&self, app: &Arc<App>) -> Result<()> {
        let _guard = self.lifecycle.lock().await;
        self.unlink().await;
        self.reset_locked(app).await
    }

    /// Tells WhatsApp to unlink. An already dead session must not block the local cleanup.
    async fn unlink(&self) {
        self.leaving.store(true, Ordering::Relaxed);
        if let Some(client) = self.client().filter(|c| c.is_logged_in())
            && tokio::time::timeout(Duration::from_secs(15), client.logout()).await.is_err()
        {
            log::warn!("{}: WhatsApp did not confirm the logout", self.id);
        }
    }

    pub fn is_leaving(&self) -> bool {
        self.leaving.load(Ordering::Relaxed)
    }

    async fn reset_locked(&self, app: &Arc<App>) -> Result<()> {
        self.stop_locked().await;
        app.sessions.reset_device(self.store_id).await?;
        self.set_identity(app, "", "")?;
        self.lock().push_name.clear();
        app.notify(&self.id, "LOGOUT_COMPLETE", format!("Device {} logged out", self.id), Value::Null);
        Ok(())
    }

    /// Cleans up after the phone removed this account, unless something newer already happened.
    pub async fn removed_by_phone(&self, app: &Arc<App>, seen: &Arc<Client>) {
        let _guard = self.lifecycle.lock().await;
        if self.client().is_some_and(|c| Arc::ptr_eq(&c, seen))
            && let Err(err) = self.reset_locked(app).await
        {
            log::error!("{}: could not clear the session: {err}", self.id);
        }
    }

    /// Stops a sign-in that ran out of codes, unless a newer connection replaced it.
    pub async fn stop_if_current(&self, seen: &Arc<Client>) {
        let _guard = self.lifecycle.lock().await;
        if self.client().is_some_and(|c| Arc::ptr_eq(&c, seen)) {
            self.stop_locked().await;
        }
    }

    /// Unlinks the number and deletes everything stored for the account.
    pub async fn remove(&self, app: &Arc<App>) -> Result<()> {
        let _guard = self.lifecycle.lock().await;
        self.unlink().await;
        self.stop_locked().await;
        app.sessions.remove_device(self.store_id).await?;
        app.store.remove_device(&self.id)?;
        app.forget_device(&self.id);
        crate::schedule::remove_account_files(app, &self.id);
        app.notify(&self.id, "DEVICE_REMOVED", format!("Device {} removed", self.id), Value::Null);
        Ok(())
    }

    // ---- per-account settings ----

    pub fn rename(&self, app: &App, name: &str) -> Result<()> {
        let name = name.trim();
        if name.chars().count() > 100 {
            return Err(ApiError::invalid("display_name must be at most 100 characters"));
        }
        app.store.set_device_field(&self.id, DeviceField::DisplayName, name)?;
        self.lock().display_name = name.into();
        Ok(())
    }

    pub fn set_webhook(&self, app: &App, hook: DeviceWebhook) -> Result<()> {
        validate_webhook(&hook)?;
        app.store.set_device_field(&self.id, DeviceField::Webhook, &json!(hook).to_string())?;
        self.lock().webhook = hook;
        app.notify(&self.id, "DEVICE_WEBHOOK_CONFIG_UPDATED", format!("Device {} webhook config updated", self.id), Value::Null);
        Ok(())
    }

    /// Returns whether the account reconnected to use the new proxy.
    pub async fn set_proxy(self: &Arc<Self>, app: &Arc<App>, proxy: &str) -> Result<bool> {
        validate_proxy(proxy)?;
        app.store.set_device_field(&self.id, DeviceField::Proxy, proxy)?;
        self.lock().proxy_url = proxy.into();
        if self.client().is_none() {
            return Ok(false);
        }
        self.reconnect(app).await?;
        Ok(true)
    }
}

/// Draws a QR code as a PNG with the white border scanners need.
pub fn qr_png(code: &str) -> Result<Vec<u8>> {
    const SCALE: usize = 8;
    const BORDER: usize = 4;
    let qr = qrcode::QrCode::new(code)?;
    let width = qr.width();
    let colors = qr.to_colors();
    let size = ((width + 2 * BORDER) * SCALE) as u32;
    let image = image::GrayImage::from_fn(size, size, |x, y| {
        let (x, y) = (x as usize / SCALE, y as usize / SCALE);
        let inside = (BORDER..BORDER + width).contains(&x) && (BORDER..BORDER + width).contains(&y);
        let dark = inside && colors[(y - BORDER) * width + x - BORDER] == qrcode::Color::Dark;
        image::Luma([if dark { 0 } else { 255 }])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_reject_path_tricks() {
        for good in ["sales-1", "628123@s.whatsapp.net", "My shop"] {
            assert!(validate_id(good).is_ok(), "{good}");
        }
        for bad in ["", "  ", "../x", "a/b", "a\nb"] {
            assert!(validate_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn qr_png_is_square_with_white_border() {
        let img = image::load_from_memory(&qr_png("https://wa.me/settings/linked_devices#2@test").unwrap()).unwrap().to_luma8();
        assert_eq!(img.width(), img.height());
        assert_eq!(img.get_pixel(0, 0).0, [255]);
        // The finder pattern starts right after the border.
        assert_eq!(img.get_pixel(32, 32).0, [0]);
    }
}
