//! The error vocabulary: `pdf_contracts.CODES` and `DEFAULT_REASON`, plus the worker's own
//! `INTERNAL` (ENGINE_HOST_CONTRACT.md §4).

use serde_json::{Map, Value, json};
use std::borrow::Cow;

pub const SESSION_CLOSED: &str = "SESSION_CLOSED";
pub const STALE_REVISION: &str = "STALE_REVISION";
pub const STALE_GEOMETRY: &str = "STALE_GEOMETRY";
pub const REFUSED: &str = "REFUSED";
pub const INTEGRITY_FAILED: &str = "INTEGRITY_FAILED";
pub const RECOVERY_FAILED: &str = "RECOVERY_FAILED";
pub const HISTORY_LIMIT: &str = "HISTORY_LIMIT";
pub const CANCELLED: &str = "CANCELLED";
pub const PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";
pub const NOT_FOUND: &str = "NOT_FOUND";
pub const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
pub const UNAVAILABLE: &str = "UNAVAILABLE";
pub const VERSION_GONE: &str = "VERSION_GONE";
pub const RESOURCE_LIMIT: &str = "RESOURCE_LIMIT";
pub const TIMEOUT: &str = "TIMEOUT";
/// Worker-only: a fault in the worker, or an exception the engine did not classify.
pub const INTERNAL: &str = "INTERNAL";

/// `(code, default reason)` in `pdf_contracts.CODES` order, then `INTERNAL`.
pub const CODES: [(&str, &str); 16] = [
    (SESSION_CLOSED, "no_document"),
    (STALE_REVISION, "stale_revision"),
    (STALE_GEOMETRY, "stale_geometry"),
    (REFUSED, "edit_refused"),
    (INTEGRITY_FAILED, "edit_refused"),
    (RECOVERY_FAILED, "recovery_failed"),
    (HISTORY_LIMIT, "history_limit"),
    (CANCELLED, "cancelled"),
    (PROTOCOL_ERROR, "protocol_error"),
    (NOT_FOUND, "not_found"),
    (INVALID_ARGUMENT, "invalid_request"),
    (UNAVAILABLE, "unavailable"),
    (VERSION_GONE, "version_gone"),
    (RESOURCE_LIMIT, "raster_limit"),
    (TIMEOUT, "timeout"),
    (INTERNAL, "internal_error"),
];

pub fn default_reason(code: &str) -> &'static str {
    CODES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, r)| *r)
        .unwrap_or("internal_error")
}

/// A typed error answer: `{code, reason, message, details}`.
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorBody {
    pub code: &'static str,
    pub reason: Cow<'static, str>,
    pub message: String,
    /// Boxed so a `Result<_, ErrorBody>` stays small on the success path.
    pub details: Box<Map<String, Value>>,
}

impl ErrorBody {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason: Cow::Borrowed(default_reason(code)),
            message: message.into(),
            details: Box::default(),
        }
    }

    pub fn reason(mut self, reason: &'static str) -> Self {
        self.reason = Cow::Borrowed(reason);
        self
    }

    pub fn detail(mut self, key: &str, value: Value) -> Self {
        self.details.insert(key.to_owned(), value);
        self
    }

    pub fn to_value(&self) -> Value {
        json!({
            "code": self.code,
            "reason": self.reason,
            "message": self.message,
            "details": Value::Object((*self.details).clone()),
        })
    }
}
