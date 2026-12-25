use crate::error::{ApiError, Result};
use chrono_tz::Tz;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

pub const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

pub const MAX_IMAGE: u64 = 20_000_000;
pub const MAX_FILE: u64 = 50_000_000;
pub const MAX_VIDEO: u64 = 100_000_000;
pub const MAX_DOWNLOAD: u64 = 500_000_000;

/// Startup options. Flags win over environment variables, which win over `.env`.
/// Names match the Go server, so an existing `.env` keeps working.
#[derive(Parser, Clone, Debug)]
#[command(name = "ruwa", version, about = "WhatsApp multi-account server: REST API, MCP and dashboard")]
pub struct Config {
    #[arg(long, env = "APP_PORT", default_value_t = 3000)]
    pub port: u16,
    #[arg(long, env = "APP_HOST", default_value = "127.0.0.1")]
    pub host: String,
    #[arg(long, env = "APP_DEBUG", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    pub debug: bool,
    /// Name shown under Linked devices on the phone.
    #[arg(long, env = "APP_OS", default_value = "")]
    pub os: String,
    /// Accounts for the dashboard and API, as user:password,user2:password2.
    #[arg(short = 'b', long, env = "APP_BASIC_AUTH", default_value = "", hide_env_values = true)]
    pub basic_auth: String,
    /// Allow a non-local address without a password (only behind an authenticating proxy).
    #[arg(long, env = "APP_ALLOW_UNAUTHENTICATED", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    pub allow_unauthenticated: bool,
    #[arg(long, env = "APP_STATICS_REQUIRE_AUTH", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    pub statics_require_auth: bool,
    #[arg(long, env = "APP_BASE_PATH", default_value = "")]
    pub base_path: String,
    #[arg(long, env = "APP_TRUSTED_ORIGINS", default_value = "")]
    pub trusted_origins: String,
    #[arg(long, env = "APP_CORS_ALLOWED_ORIGINS", default_value = "")]
    pub cors_allowed_origins: String,
    /// Extra host names this server answers to while no password is set, comma separated.
    /// IP addresses and localhost always work.
    #[arg(long, env = "APP_ALLOWED_HOSTS", default_value = "")]
    pub allowed_hosts: String,
    /// Folder for the databases, downloaded media and queued uploads.
    #[arg(long, env = "APP_DATA_DIR", default_value = ".")]
    pub data_dir: PathBuf,

    /// Time zone of scheduled messages that do not name one.
    #[arg(long, env = "APP_TIMEZONE", default_value = "UTC")]
    timezone: String,
    #[arg(long, env = "APP_UI_ENABLED", default_value = "true", action = clap::ArgAction::Set, value_parser = flag)]
    pub ui_enabled: bool,
    #[arg(long, env = "MCP_ENABLED", default_value = "true", action = clap::ArgAction::Set, value_parser = flag)]
    mcp_enabled: bool,
    #[arg(long, env = "WHATSAPP_AUTO_REPLY", default_value = "")]
    autoreply: String,
    #[arg(long, env = "WHATSAPP_AUTO_MARK_READ", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    auto_mark_read: bool,
    #[arg(long, env = "WHATSAPP_AUTO_REJECT_CALL", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    auto_reject_call: bool,
    #[arg(long, env = "WHATSAPP_AUTO_DOWNLOAD_MEDIA", default_value = "true", action = clap::ArgAction::Set, value_parser = flag)]
    auto_download_media: bool,
    #[arg(long, env = "WHATSAPP_IGNORE_STATUS_MEDIA", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    ignore_status_media: bool,
    #[arg(short = 'w', long, env = "WHATSAPP_WEBHOOK", default_value = "")]
    webhook: String,
    #[arg(long, env = "WHATSAPP_WEBHOOK_SECRET", default_value = "", hide_env_values = true)]
    webhook_secret: String,
    #[arg(long, env = "WHATSAPP_WEBHOOK_EVENTS", default_value = "")]
    webhook_events: String,
    #[arg(long, env = "WHATSAPP_WEBHOOK_IGNORE_JIDS", default_value = "")]
    webhook_ignore_jids: String,
    #[arg(long, env = "WHATSAPP_WEBHOOK_HEADERS", default_value = "", hide_env_values = true)]
    webhook_headers: String,
    #[arg(long, env = "WHATSAPP_WEBHOOK_INSECURE_SKIP_VERIFY", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    webhook_insecure_skip_verify: bool,
    #[arg(long, env = "WHATSAPP_WEBHOOK_DEVICE_MERGE_GLOBAL", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    webhook_device_merge_global: bool,
    #[arg(long, env = "WHATSAPP_WEBHOOK_INCLUDE_OUTGOING", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    webhook_include_outgoing: bool,
    #[arg(long, env = "WHATSAPP_WEBHOOK_ALL_DEVICE_RECEIPTS", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    webhook_all_device_receipts: bool,
    #[arg(long, env = "WHATSAPP_WEBHOOK_MAX_ATTEMPTS", default_value_t = 5)]
    webhook_max_attempts: u32,
    /// Seconds one delivery attempt may take; "10s" also works.
    #[arg(long, env = "WHATSAPP_WEBHOOK_TIMEOUT", default_value = "10s", value_parser = seconds)]
    webhook_timeout: u64,
    #[arg(long, env = "WHATSAPP_PRESENCE_ON_CONNECT", default_value = "unavailable")]
    presence_on_connect: String,
    #[arg(long, env = "WHATSAPP_PROXY", default_value = "", hide_env_values = true)]
    proxy: String,
    /// Ask the phone for its full history when a new account is linked.
    #[arg(long, env = "WHATSAPP_FULL_HISTORY_SYNC", default_value = "false", action = clap::ArgAction::Set, value_parser = flag)]
    pub full_history_sync: bool,
    #[arg(long, env = "WHATSAPP_FULL_HISTORY_DAYS", default_value_t = 3650)]
    pub full_history_days: u32,
    #[arg(long, env = "WHATSAPP_FULL_HISTORY_SIZE_MB", default_value_t = 10240)]
    pub full_history_size_mb: u32,
}

fn flag(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" | "" => Ok(false),
        other => Err(format!("{other} is not true or false")),
    }
}

fn seconds(raw: &str) -> Result<u64, String> {
    raw.trim().trim_end_matches('s').parse().map_err(|_| format!("{raw} is not a number of seconds"))
}

pub fn csv(raw: &str) -> Vec<String> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

impl Config {
    pub fn accounts(&self) -> Result<Vec<(String, String)>, String> {
        csv(&self.basic_auth)
            .into_iter()
            .map(|pair| match pair.split_once(':') {
                Some((user, pass)) if !user.is_empty() && !pass.is_empty() => Ok((user.into(), pass.into())),
                _ => Err("APP_BASIC_AUTH must look like user:password,user2:password2".into()),
            })
            .collect()
    }

    /// Refuses combinations that would open the accounts to strangers, and tidies the base path.
    pub fn checked(mut self) -> Result<Self, String> {
        if self.accounts()?.is_empty() && !self.is_loopback() && !self.allow_unauthenticated {
            return Err(format!(
                "{} can be reached from other computers, so it needs a password. Set APP_BASIC_AUTH=user:password",
                self.host
            ));
        }
        let base = self.base_path.trim().trim_matches('/').to_owned();
        if base.contains(['{', '}', '?', '#', '%', ' ']) {
            return Err("APP_BASE_PATH must be a plain path such as /whatsapp".into());
        }
        self.base_path = if base.is_empty() { base } else { format!("/{base}") };
        Ok(self)
    }

    pub fn is_loopback(&self) -> bool {
        self.host == "localhost" || self.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub fn media_dir(&self) -> PathBuf {
        self.data_dir.join("statics/media")
    }

    pub fn storage_dir(&self) -> PathBuf {
        self.data_dir.join("storages")
    }

    /// The editable settings as given at startup, before saved changes apply.
    pub fn settings(&self) -> Result<Settings> {
        let settings = Settings {
            auto_reply: self.autoreply.clone(),
            auto_mark_read: self.auto_mark_read,
            auto_reject_call: self.auto_reject_call,
            auto_download_media: self.auto_download_media,
            ignore_status_media: self.ignore_status_media,
            webhook_urls: csv(&self.webhook),
            webhook_secret: self.webhook_secret.clone(),
            webhook_events: csv(&self.webhook_events),
            webhook_ignore_jids: csv(&self.webhook_ignore_jids),
            webhook_headers: parse_headers(&self.webhook_headers),
            webhook_insecure_skip_verify: self.webhook_insecure_skip_verify,
            webhook_device_merge_global: self.webhook_device_merge_global,
            webhook_include_outgoing: self.webhook_include_outgoing,
            webhook_all_device_receipts: self.webhook_all_device_receipts,
            webhook_max_attempts: self.webhook_max_attempts,
            webhook_timeout_seconds: self.webhook_timeout,
            presence_on_connect: self.presence_on_connect.clone(),
            proxy: self.proxy.clone(),
            timezone: if self.timezone.is_empty() { "UTC".into() } else { self.timezone.clone() },
            mcp_enabled: self.mcp_enabled,
        };
        settings.validate()?;
        Ok(settings)
    }
}

/// A part that does not start with a header name continues the previous value.
fn parse_headers(raw: &str) -> BTreeMap<String, String> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for part in raw.split(',') {
        match part.split_once(':') {
            Some((name, value)) if !name.trim().is_empty() && !name.trim().contains(' ') => {
                headers.push((name.trim().into(), value.trim().into()));
            }
            _ => {
                if let Some(last) = headers.last_mut() {
                    last.1 = format!("{},{part}", last.1);
                }
            }
        }
    }
    headers.into_iter().collect()
}

/// Settings the dashboard and `PATCH /app/settings` can change while running.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub auto_reply: String,
    pub auto_mark_read: bool,
    pub auto_reject_call: bool,
    pub auto_download_media: bool,
    pub ignore_status_media: bool,
    pub webhook_urls: Vec<String>,
    pub webhook_secret: String,
    pub webhook_events: Vec<String>,
    pub webhook_ignore_jids: Vec<String>,
    pub webhook_headers: BTreeMap<String, String>,
    pub webhook_insecure_skip_verify: bool,
    pub webhook_device_merge_global: bool,
    pub webhook_include_outgoing: bool,
    pub webhook_all_device_receipts: bool,
    pub webhook_max_attempts: u32,
    pub webhook_timeout_seconds: u64,
    pub presence_on_connect: String,
    pub proxy: String,
    pub timezone: String,
    pub mcp_enabled: bool,
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        for url in &self.webhook_urls {
            validate_http_url(url).map_err(|_| ApiError::invalid(format!("webhook_urls: {url} is not a valid http(s) URL")))?;
        }
        validate_secret(&self.webhook_secret)?;
        validate_headers(&self.webhook_headers)?;
        validate_proxy(&self.proxy)?;
        if !(1..=20).contains(&self.webhook_max_attempts) {
            return Err(ApiError::invalid("webhook_max_attempts must be between 1 and 20"));
        }
        if !(1..=120).contains(&self.webhook_timeout_seconds) {
            return Err(ApiError::invalid("webhook_timeout_seconds must be between 1 and 120"));
        }
        if !["available", "unavailable", "none"].contains(&self.presence_on_connect.as_str()) {
            return Err(ApiError::invalid("presence_on_connect must be available, unavailable or none"));
        }
        if self.timezone.parse::<Tz>().is_err() {
            return Err(ApiError::invalid("timezone must be a valid IANA timezone, for example Asia/Jakarta"));
        }
        Ok(())
    }

    /// Credentials are write-only: clients only learn whether they are set.
    pub fn public(&self) -> Value {
        let mut value = json!(self);
        let map = value.as_object_mut().expect("settings serialize to an object");
        map.remove("webhook_secret");
        map.remove("webhook_headers");
        map.insert("webhook_secret_set".into(), json!(!self.webhook_secret.is_empty()));
        map.insert("webhook_headers_set".into(), json!(!self.webhook_headers.is_empty()));
        map.insert("proxy".into(), json!(redact_proxy(&self.proxy)));
        value
    }

    /// Applies only the fields present in `patch` and checks the result.
    pub fn patched(&self, patch: &serde_json::Map<String, Value>) -> Result<Self> {
        let mut value = json!(self);
        let map = value.as_object_mut().expect("settings serialize to an object");
        for (key, new) in patch {
            // The redacted proxy a client read back must not replace the real one.
            if key == "proxy" && new.as_str() == Some(redact_proxy(&self.proxy).as_str()) {
                continue;
            }
            map.insert(key.clone(), new.clone());
        }
        let next: Self = serde_json::from_value(value).map_err(|e| ApiError::invalid(e.to_string()))?;
        next.validate()?;
        Ok(next)
    }
}

pub fn validate_http_url(raw: &str) -> Result<url::Url> {
    match url::Url::parse(raw.trim()) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => Ok(url),
        _ => Err(ApiError::invalid("must be a valid URL")),
    }
}

/// Values once published in documentation are not secrets.
pub fn validate_secret(secret: &str) -> Result<()> {
    if ["secret", "super-secret-key", "your-private-key"].contains(&secret) {
        return Err(ApiError::invalid("webhook_secret: this published example value is not a secret; choose a private one"));
    }
    Ok(())
}

pub fn validate_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    const RESERVED: [&str; 6] =
        ["content-type", "content-length", "host", "transfer-encoding", "connection", "x-hub-signature-256"];
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if RESERVED.contains(&lower.as_str()) || lower.starts_with("x-webhook-") {
            return Err(ApiError::invalid(format!("webhook_headers: {name} is set by the server")));
        }
        if reqwest::header::HeaderName::try_from(name).is_err() || reqwest::header::HeaderValue::try_from(value).is_err() {
            return Err(ApiError::invalid(format!("webhook_headers: {name} is not a valid header")));
        }
    }
    Ok(())
}

pub fn validate_proxy(raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Ok(());
    }
    match url::Url::parse(raw) {
        Ok(url) if matches!(url.scheme(), "http" | "socks5") && url.host().is_some() => Ok(()),
        _ => Err(ApiError::invalid("proxy_url must be an http:// or socks5:// address")),
    }
}

pub fn redact_proxy(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut url) if url.password().is_some() => {
            let _ = url.set_password(Some("xxxxx"));
            url.to_string()
        }
        _ => raw.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Config::parse_from(["ruwa", "--proxy", "socks5://me:hunter2@proxy.test:1080", "--webhook-secret", "s3cr3t-key"])
            .settings()
            .unwrap()
    }

    #[test]
    fn public_settings_hide_credentials() {
        let text = settings().public().to_string();
        assert!(!text.contains("hunter2") && !text.contains("s3cr3t-key"), "{text}");
        assert!(text.contains("\"webhook_secret_set\":true"));
    }

    #[test]
    fn patch_changes_only_given_fields_and_validates() {
        let base = settings();
        let patch = json!({"auto_reply": "hi", "proxy": redact_proxy(&base.proxy)});
        let next = base.patched(patch.as_object().unwrap()).unwrap();
        assert_eq!((next.auto_reply.as_str(), &next.proxy), ("hi", &base.proxy));
        for bad in [json!({"nope": 1}), json!({"timezone": "Mars/Base"}), json!({"webhook_urls": ["ftp://x"]}), json!({"webhook_secret": "secret"})] {
            assert!(base.patched(bad.as_object().unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn header_list_keeps_commas_inside_values() {
        let headers = parse_headers("Accept: a, b,X-Tenant: 42");
        assert_eq!(headers["Accept"], "a, b");
        assert_eq!(headers["X-Tenant"], "42");
    }
}
