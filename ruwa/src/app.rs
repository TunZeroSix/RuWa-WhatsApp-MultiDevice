//! State shared by the REST API, MCP, the scheduler and every account.

use crate::{
    config::{Config, Settings},
    device::Device,
    error::{ApiError, Result},
    media,
    store::Store,
    webhook::Frame,
};
use serde_json::{Map, Value, json};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;
use whatsapp_rust::store::{SqliteDatabase, SqliteDatabaseConfig};

pub struct App {
    pub cfg: Config,
    pub store: Store,
    pub sessions: SqliteDatabase,
    pub frames: broadcast::Sender<Frame>,
    pub http: reqwest::Client,
    pub http_insecure: reqwest::Client,
    /// For addresses given by API callers: refuses private networks.
    pub http_public: reqwest::Client,
    /// Signs webhooks while no secret is set. Changes on every start.
    pub fallback_secret: String,
    pub started_at: i64,
    settings: RwLock<Settings>,
    devices: RwLock<Vec<Arc<Device>>>,
}

impl App {
    pub async fn open(cfg: Config) -> Result<Arc<Self>> {
        let storage = cfg.storage_dir();
        create_private_dir(&storage)?;
        std::fs::create_dir_all(cfg.media_dir())?;
        std::fs::create_dir_all(cfg.data_dir.join("statics/qrcode"))?;
        let store = Store::open(&storage.join("ruwa.db"))?;
        let sessions =
            SqliteDatabase::open(&storage.join("whatsapp.db").to_string_lossy(), SqliteDatabaseConfig::default()).await?;
        let mut settings = cfg.settings()?;
        if let Some(Value::Object(saved)) = store.setting("settings")? {
            settings = settings.patched(&saved).unwrap_or_else(|err| {
                log::warn!("ignoring saved settings: {err}");
                settings
            });
        }
        let devices = store.devices()?.into_iter().map(|row| Arc::new(Device::new(row))).collect();
        let (frames, _) = broadcast::channel(1024);
        Ok(Arc::new(Self {
            store,
            sessions,
            frames,
            http: reqwest::Client::builder().build()?,
            http_insecure: reqwest::Client::builder().danger_accept_invalid_certs(true).build()?,
            http_public: media::public_client()?,
            fallback_secret: format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()),
            started_at: crate::store::now(),
            settings: RwLock::new(settings),
            devices: RwLock::new(devices),
            cfg,
        }))
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    /// Saves only what was changed, so later edits to `.env` still reach the other settings.
    pub fn patch_settings(&self, patch: &Map<String, Value>) -> Result<Settings> {
        let mut current = self.settings.write().unwrap();
        let next = current.patched(patch)?;
        let mut saved = match self.store.setting("settings")? {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let values = json!(next);
        for key in patch.keys() {
            saved.insert(key.clone(), values[key].clone());
        }
        self.store.save_setting("settings", &Value::Object(saved))?;
        *current = next.clone();
        Ok(next)
    }

    /// Goes back to the startup configuration.
    pub fn reset_settings(&self) -> Result<Settings> {
        let base = self.cfg.settings()?;
        self.store.delete_setting("settings")?;
        *self.settings.write().unwrap() = base.clone();
        Ok(base)
    }

    pub fn devices(&self) -> Vec<Arc<Device>> {
        self.devices.read().unwrap().clone()
    }

    pub fn device(&self, id: &str) -> Result<Arc<Device>> {
        self.devices().into_iter().find(|d| d.id == id).ok_or_else(|| ApiError::not_found("device not found"))
    }

    /// Finds the account an API call is for: by ID, by WhatsApp JID, or the only one there is.
    pub fn resolve(&self, wanted: &str) -> Result<Arc<Device>> {
        let devices = self.devices();
        if wanted.is_empty() {
            return match devices.as_slice() {
                [only] => Ok(only.clone()),
                _ => Err(ApiError::new(
                    400,
                    "DEVICE_ID_REQUIRED",
                    "device_id is required via X-Device-Id header or device_id query",
                )),
            };
        }
        let by_id = devices.iter().find(|d| d.id == wanted);
        by_id.or_else(|| devices.iter().find(|d| d.info().jid == wanted)).cloned().ok_or_else(|| {
            let mut err = ApiError::new(
                404,
                "DEVICE_NOT_FOUND",
                "device not found; create a device first from /devices or provide a valid X-Device-Id",
            );
            err.results = Some(json!({"device_id": wanted}));
            err
        })
    }

    pub fn insert_device(&self, dev: Arc<Device>) {
        self.devices.write().unwrap().push(dev);
    }

    pub fn forget_device(&self, id: &str) {
        self.devices.write().unwrap().retain(|d| d.id != id);
    }

    /// Tells open dashboards that something about an account changed.
    pub fn notify(&self, device_id: &str, code: &str, message: impl Into<String>, result: Value) {
        let text = json!({"code": code, "message": message.into(), "result": result}).to_string();
        let _ = self.frames.send(Frame { device_id: device_id.into(), event: None, text });
    }
}

/// Session keys give full access to the linked accounts, so only this user may read them.
fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
