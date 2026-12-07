//! Helpers the adapters share.

use reqwest::StatusCode;

use super::{EventStream, ProviderError, StreamEvent};

/// Build an `EventStream` from a producer task. Dropping the stream drops the receiver, the
/// producer's next send fails, and it returns, which drops the upstream HTTP body and so
/// cancels the provider call.
pub(super) fn spawn_stream<F, Fut>(producer: F) -> EventStream
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<StreamEvent, ProviderError>>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(producer(tx));
    Box::pin(ReceiverStream { rx })
}

struct ReceiverStream {
    rx: tokio::sync::mpsc::Receiver<Result<StreamEvent, ProviderError>>,
}

impl futures_util::Stream for ReceiverStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// What an error status from a provider means, for the providers that follow the usual HTTP
/// meanings. `message` is the provider's own error text, only used for a rejection.
pub(super) fn error_for_status(
    status: StatusCode,
    retry_after_secs: Option<u64>,
    message: String,
) -> ProviderError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ProviderError::Auth,
        StatusCode::TOO_MANY_REQUESTS => ProviderError::RateLimited { retry_after_secs },
        StatusCode::REQUEST_TIMEOUT => ProviderError::Unavailable("timeout"),
        s if s.is_server_error() || s.as_u16() == 529 => ProviderError::Unavailable("upstream"),
        s => ProviderError::Rejected {
            status: s.as_u16(),
            message,
        },
    }
}

/// `Retry-After` in whole seconds, when the header is a number.
pub(super) fn retry_after(res: &reqwest::Response) -> Option<u64> {
    res.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// A transport error as the provider error it should be.
pub(super) fn transport_error(e: &reqwest::Error) -> ProviderError {
    if e.is_timeout() {
        ProviderError::Unavailable("timeout")
    } else {
        ProviderError::Unavailable("connection")
    }
}
