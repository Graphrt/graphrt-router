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
    tracing::warn!(
        target: "graphrt_router::provider",
        status = status.as_u16(),
        retry_after_secs,
        "provider answered with an error"
    );
    // Our account at the provider has no credit left (Google AI Studio answers 402 "Your prepayment
    // credits are depleted"). The caller did nothing wrong, so this is the provider being
    // unavailable: the next one of the tier is tried and the provider's billing text stays here.
    if is_out_of_credit(status, &message) {
        return ProviderError::Unavailable("billing");
    }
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

/// An error status that is about the account's credit or billing at the provider, not about the
/// request: a 402, or a 400 whose message says so.
pub(super) fn is_out_of_credit(status: StatusCode, message: &str) -> bool {
    status == StatusCode::PAYMENT_REQUIRED
        || (status == StatusCode::BAD_REQUEST && is_billing_message(message))
}

/// The wording providers use when the account has no credit left or is over a spend limit
/// (Anthropic: "Your credit balance is too low"; Google: "Your prepayment credits are depleted";
/// OpenAI: "You exceeded your current quota, please check your plan and billing details").
pub(super) fn is_billing_message(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "credit balance",
        "billing",
        "spend limit",
        "prepayment credits",
        "credits are depleted",
        "exceeded your current quota",
    ]
    .iter()
    .any(|needle| m.contains(needle))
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

/// Gives every tool call of one answer a dense index from 0, whatever the provider calls it:
/// OpenAI compatible servers number their calls (some do not), Anthropic numbers all content
/// blocks, text included.
#[derive(Default)]
pub(super) struct ToolIndexer {
    keys: Vec<u64>,
    last: Option<u32>,
}

impl ToolIndexer {
    /// `key` is the provider's own number for the call, if it has one. `new_call` says the
    /// piece starts a call (it carries an id). A piece with neither continues the last call.
    pub(super) fn index(&mut self, key: Option<u64>, new_call: bool) -> u32 {
        let found = key.and_then(|k| self.keys.iter().position(|x| *x == k));
        let idx = match (found, key) {
            (Some(i), _) => i,
            (None, Some(k)) => {
                self.keys.push(k);
                self.keys.len() - 1
            }
            (None, None) if new_call || self.last.is_none() => {
                // Count the call under a key no provider number can take.
                self.keys
                    .push(u64::MAX - u64::try_from(self.keys.len()).unwrap_or(0));
                self.keys.len() - 1
            }
            (None, None) => usize::try_from(self.last.unwrap_or(0)).unwrap_or(0),
        };
        let idx = u32::try_from(idx).unwrap_or(u32::MAX);
        self.last = Some(idx);
        idx
    }

    pub(super) fn seen(&self) -> usize {
        self.keys.len()
    }
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use super::{ToolIndexer, error_for_status};
    use crate::provider::ProviderError;

    #[test]
    fn an_account_out_of_credit_is_the_provider_unavailable_not_a_bad_request() {
        // What Google AI Studio answered in round 21, and the same thing said with a 400.
        let google = "Your prepayment credits are depleted. Please go to AI Studio at \
                      https://ai.studio/projects to manage your project and billing.";
        for (status, message) in [
            (402, google),
            (402, ""),
            (400, google),
            (
                400,
                "You exceeded your current quota, please check your plan and billing details.",
            ),
        ] {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
            let err = error_for_status(status, None, message.to_owned());
            assert!(
                matches!(err, ProviderError::Unavailable("billing")),
                "{status} {message}: {err:?}"
            );
        }
        // A request the provider does not accept is still the caller's to fix.
        let err = error_for_status(StatusCode::BAD_REQUEST, None, "bad input".to_owned());
        assert!(matches!(err, ProviderError::Rejected { status: 400, .. }));
    }

    #[test]
    fn indexes_are_dense_from_zero() {
        // Anthropic style: the text block is 0, the calls are blocks 1 and 3.
        let mut i = ToolIndexer::default();
        assert_eq!(i.index(Some(1), true), 0);
        assert_eq!(i.index(Some(1), false), 0);
        assert_eq!(i.index(Some(3), true), 1);
        assert_eq!(i.seen(), 2);
    }

    #[test]
    fn servers_that_send_no_index_still_get_one() {
        let mut i = ToolIndexer::default();
        assert_eq!(i.index(None, true), 0); // call with an id
        assert_eq!(i.index(None, false), 0); // more arguments for it
        assert_eq!(i.index(None, true), 1); // a second call
        assert_eq!(i.index(None, false), 1);
        assert_eq!(i.seen(), 2);
    }
}
