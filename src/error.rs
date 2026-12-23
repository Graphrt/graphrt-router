//! Errors returned to API clients, in the OpenAI error envelope.
//!
//! `{"error": {"message", "type", "code", ...}}`. Messages never carry prompt text, keys
//! or internal details.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    kind: &'static str,
    code: &'static str,
    message: String,
    extra: Map<String, Value>,
    retry_after_secs: Option<u64>,
    /// Send `x-should-retry: false`: an SDK must not retry this one (a limit until its reset).
    no_retry: bool,
}

impl ApiError {
    pub fn new(
        status: StatusCode,
        kind: &'static str,
        code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status,
            kind,
            code,
            message: message.into(),
            extra: Map::new(),
            retry_after_secs: None,
            no_retry: false,
        }
    }

    pub fn invalid_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            code,
            message,
        )
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_token",
            "missing or invalid router token",
        )
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal_error",
            "internal error",
        )
    }

    #[must_use]
    pub fn with_extra(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
        self
    }

    #[must_use]
    pub fn with_retry_after(mut self, secs: Option<u64>) -> Self {
        self.retry_after_secs = secs;
        self
    }

    /// Tell SDKs not to retry (`x-should-retry: false`, which the Anthropic and OpenAI SDKs
    /// honour), for a refusal that asking again cannot change before `Retry-After`.
    #[must_use]
    pub fn without_retry(mut self) -> Self {
        self.no_retry = true;
        self
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl ApiError {
    /// The `{"error": {...}}` body, also used for errors inside an event stream.
    pub fn body(&self) -> Value {
        // The message starts with the code word, so a client that only reads the message (a
        // text error from a library) can still tell the cases apart without matching prose.
        let mut error = json!({
            "message": format!("{}: {}", self.code, self.message),
            "type": self.kind,
            "code": self.code,
        });
        if let Some(obj) = error.as_object_mut() {
            for (k, v) in &self.extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        json!({ "error": error })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = (self.status, Json(self.body())).into_response();
        if let Some(secs) = self.retry_after_secs
            && let Ok(v) = HeaderValue::from_str(&secs.to_string())
        {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
        if self.no_retry {
            res.headers_mut().insert(
                header::HeaderName::from_static("x-should-retry"),
                HeaderValue::from_static("false"),
            );
        }
        res
    }
}
