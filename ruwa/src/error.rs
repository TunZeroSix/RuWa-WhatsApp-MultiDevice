use axum::{
    Json,
    http::{HeaderValue, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::fmt;

/// An error with the HTTP status and stable code API clients check for.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub results: Option<Value>,
}

pub type Result<T, E = ApiError> = std::result::Result<T, E>;

impl ApiError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), results: None }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(400, "VALIDATION_ERROR", message)
    }
    pub fn jid(message: impl Into<String>) -> Self {
        Self::new(400, "INVALID_JID", message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "NOT_FOUND", message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(500, "INTERNAL_SERVER_ERROR", message)
    }
    pub fn not_ready(message: impl Into<String>) -> Self {
        Self::new(409, "DEVICE_NOT_READY", message)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// WhatsApp and storage failures. Refusals from WhatsApp keep their meaning for API clients.
impl<E: std::error::Error + 'static> From<E> for ApiError {
    fn from(err: E) -> Self {
        let mut text = err.to_string();
        let mut source = err.source();
        while let Some(cause) = source {
            let cause_text = cause.to_string();
            if !text.contains(&cause_text) {
                text = format!("{text}: {cause_text}");
            }
            source = cause.source();
        }
        if text.contains("463") && text.contains("reject") {
            return Self::new(429, "WA_REACHOUT_TIMELOCK", text);
        }
        if text.contains("not logged in") {
            return Self::not_ready("WhatsApp is not logged in");
        }
        if text.contains("timed out") || text.contains("timeout") {
            return Self::new(504, "GATEWAY_TIMEOUT", "Request timed out waiting for WhatsApp server response");
        }
        Self::internal(text)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry = self.results.as_ref().and_then(|r| r["retry_after"].as_i64());
        let mut body = json!({"code": self.code, "message": self.message});
        if let Some(results) = self.results {
            body["results"] = results;
        }
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry {
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}
