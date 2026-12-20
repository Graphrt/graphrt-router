//! A scriptable provider for tests and local runs. It never leaves the process.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;

use super::{
    Credentials, EventStream, FinishReason, ImageSupport, NormalizedRequest, NormalizedResponse,
    Provider, ProviderError, StreamEvent, ToolCall, ToolCallDelta, Usage,
};

/// What one call does.
#[derive(Debug, Clone)]
pub enum Script {
    /// Answer with these text pieces and report this usage.
    Reply {
        pieces: Vec<String>,
        usage: Usage,
        finish: FinishReason,
    },
    /// Answer with these tool calls (and perhaps some text first). Streamed, each call comes
    /// as an opening piece with its id and name and then its arguments in pieces of at most
    /// `chunk` characters, so a test sees arguments that arrive bit by bit.
    ToolCalls {
        text: Vec<String>,
        calls: Vec<ToolCall>,
        chunk: usize,
        usage: Usage,
        /// Break the stream with this after the calls were sent, instead of finishing it
        /// (a call cut off in the middle).
        fail_after: Option<MockFailure>,
    },
    /// Fail before any token.
    FailEarly(MockFailure),
    /// Send these pieces and usage, then break the stream.
    FailMidStream {
        pieces: Vec<String>,
        usage: Option<Usage>,
        failure: MockFailure,
    },
    /// Send the pieces and usage, then stop without a stop reason.
    EndWithoutFinish { pieces: Vec<String>, usage: Usage },
    /// Send the pieces, one every `gap`, and never finish unless the consumer goes away.
    Slow {
        pieces: Vec<String>,
        usage: Usage,
        gap: Duration,
    },
    /// Say the model is reasoning, stay quiet for `think_for`, then answer with the pieces.
    Thinking {
        think_for: Duration,
        pieces: Vec<String>,
        usage: Usage,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum MockFailure {
    Unavailable,
    /// The provider says our account with it has no credit left.
    Billing,
    /// A timeout (not retried on the same provider).
    Timeout,
    RateLimited,
    Rejected,
    Auth,
    /// The key is set up wrong (an Anthropic workspace it does not belong to).
    KeyConfig,
    NotConfigured,
}

impl MockFailure {
    fn error(self) -> ProviderError {
        match self {
            MockFailure::Unavailable => ProviderError::Unavailable("upstream"),
            MockFailure::Billing => ProviderError::Unavailable("billing"),
            MockFailure::Timeout => ProviderError::Unavailable("timeout"),
            MockFailure::RateLimited => ProviderError::RateLimited {
                retry_after_secs: Some(2),
            },
            MockFailure::Rejected => ProviderError::Rejected {
                status: 400,
                message: "mock rejected the request".into(),
            },
            MockFailure::Auth => ProviderError::Auth,
            MockFailure::KeyConfig => ProviderError::Unavailable("key_config"),
            MockFailure::NotConfigured => ProviderError::NotConfigured,
        }
    }
}

#[derive(Clone)]
pub struct MockProvider {
    inner: Arc<Inner>,
    id: &'static str,
    prefix: &'static str,
}

struct Inner {
    queue: Mutex<VecDeque<Script>>,
    calls: AtomicUsize,
    cancelled: AtomicBool,
    last_key: Mutex<Option<String>>,
    last_request: Mutex<Option<NormalizedRequest>>,
    down: Mutex<Option<MockFailure>>,
    /// Calls with one of these keys fail so, before any script is used.
    key_failures: Mutex<HashMap<String, MockFailure>>,
    /// The key of every call, in order (`None`: the provider's own).
    keys: Mutex<Vec<Option<String>>>,
    /// The router has no key of its own for this mock (no environment key).
    no_env_key: AtomicBool,
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockProvider {
    pub fn new() -> Self {
        Self::with_identity("mock", "mock-")
    }

    /// A mock that is a provider of its own: it has this id and serves the models that start
    /// with this prefix. Lets a test have several providers to fall back between.
    pub fn with_identity(id: &'static str, prefix: &'static str) -> Self {
        Self {
            id,
            prefix,
            inner: Arc::new(Inner {
                queue: Mutex::new(VecDeque::new()),
                calls: AtomicUsize::new(0),
                cancelled: AtomicBool::new(false),
                last_key: Mutex::new(None),
                last_request: Mutex::new(None),
                down: Mutex::new(None),
                key_failures: Mutex::new(HashMap::new()),
                keys: Mutex::new(Vec::new()),
                no_env_key: AtomicBool::new(false),
            }),
        }
    }

    /// Queue the behaviour of the next call. With an empty queue a call answers with a
    /// short fixed reply and usage taken from the request size.
    pub fn push(&self, script: Script) {
        if let Ok(mut q) = self.inner.queue.lock() {
            q.push_back(script);
        }
    }

    /// Make every call that has no queued script fail with this, until set back to `None`.
    /// A provider that is down, or that comes back.
    pub fn set_down(&self, failure: Option<MockFailure>) {
        if let Ok(mut d) = self.inner.down.lock() {
            *d = failure;
        }
    }

    /// Make every call with this api key fail with this (a refused or rate limited key), until
    /// set back to `None`. Calls with other keys go on as scripted.
    pub fn fail_key(&self, key: &str, failure: Option<MockFailure>) {
        if let Ok(mut map) = self.inner.key_failures.lock() {
            match failure {
                Some(f) => {
                    map.insert(key.to_owned(), f);
                }
                None => {
                    map.remove(key);
                }
            }
        }
    }

    /// The api key of every call so far, in order. `None` for a call with the provider's own key.
    pub fn keys(&self) -> Vec<Option<String>> {
        self.inner
            .keys
            .lock()
            .map(|k| k.clone())
            .unwrap_or_default()
    }

    pub fn calls(&self) -> usize {
        self.inner.calls.load(Ordering::SeqCst)
    }

    /// True once a stream was dropped before it finished.
    pub fn was_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// The api key the last call carried (a BYOK key), for tests.
    pub fn last_key(&self) -> Option<String> {
        self.inner.last_key.lock().ok().and_then(|k| k.clone())
    }

    /// The request the last call carried, as the router handed it to the provider.
    pub fn last_request(&self) -> Option<NormalizedRequest> {
        self.inner.last_request.lock().ok().and_then(|r| r.clone())
    }

    fn next_script(&self, req: &NormalizedRequest) -> Script {
        if let Ok(mut last) = self.inner.last_request.lock() {
            *last = Some(req.clone());
        }
        let queued = self.inner.queue.lock().ok().and_then(|mut q| q.pop_front());
        let down = self.inner.down.lock().ok().and_then(|d| *d);
        if let (None, Some(failure)) = (&queued, down) {
            return Script::FailEarly(failure);
        }
        queued.unwrap_or_else(|| {
            let chars: usize = req.messages.iter().map(|m| m.text.chars().count()).sum();
            Script::Reply {
                pieces: vec!["mock ".into(), "reply".into()],
                usage: Usage {
                    input: u64::try_from(chars / 4 + 1).unwrap_or(1),
                    output: 2,
                    ..Usage::default()
                },
                finish: FinishReason::Stop,
            }
        })
    }

    /// Act as a provider the router has no environment key for: `configured()` is false, and a
    /// call without a key (platform or the caller's) fails with `NotConfigured`.
    pub fn without_env_key(self) -> Self {
        self.inner.no_env_key.store(true, Ordering::SeqCst);
        self
    }

    /// Count the call and remember its key. A key set to fail says how.
    fn record(&self, creds: &Credentials) -> Option<MockFailure> {
        self.inner.calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut k) = self.inner.last_key.lock() {
            k.clone_from(&creds.api_key);
        }
        if let Ok(mut keys) = self.inner.keys.lock() {
            keys.push(creds.api_key.clone());
        }
        let Some(key) = creds.api_key.as_deref() else {
            return self
                .inner
                .no_env_key
                .load(Ordering::SeqCst)
                .then_some(MockFailure::NotConfigured);
        };
        self.inner
            .key_failures
            .lock()
            .ok()
            .and_then(|map| map.get(key).copied())
    }
}

struct CancelGuard {
    inner: Arc<Inner>,
    done: bool,
}

impl CancelGuard {
    fn finish(mut self) {
        self.done = true;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.done {
            self.inner.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with(self.prefix)
    }

    fn configured(&self) -> bool {
        !self.inner.no_env_key.load(Ordering::SeqCst)
    }

    /// Every mock model reads pictures, except one whose name has `novision` and one whose name
    /// has `inline` (data URLs only), so tests can have each kind.
    fn images(&self, model: &str) -> ImageSupport {
        if model.contains("novision") {
            ImageSupport::None
        } else if model.contains("inline") {
            ImageSupport::Inline
        } else {
            ImageSupport::InlineAndUrl
        }
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        if let Some(failure) = self.record(creds) {
            return Err(failure.error());
        }
        match self.next_script(req) {
            Script::Reply {
                pieces,
                usage,
                finish,
            } => Ok(NormalizedResponse {
                id: "mock-msg".into(),
                model: req.model.clone(),
                text: pieces.concat(),
                tool_calls: Vec::new(),
                finish,
                usage,
            }),
            Script::ToolCalls {
                fail_after: Some(f),
                ..
            } => Err(f.error()),
            Script::ToolCalls {
                text, calls, usage, ..
            } => Ok(NormalizedResponse {
                id: "mock-msg".into(),
                model: req.model.clone(),
                text: text.concat(),
                tool_calls: calls,
                finish: FinishReason::ToolCalls,
                usage,
            }),
            Script::FailEarly(f) | Script::FailMidStream { failure: f, .. } => Err(f.error()),
            Script::EndWithoutFinish { pieces, usage } => Ok(NormalizedResponse {
                id: "mock-msg".into(),
                model: req.model.clone(),
                text: pieces.concat(),
                tool_calls: Vec::new(),
                finish: FinishReason::Stop,
                usage,
            }),
            Script::Thinking {
                think_for: gap,
                pieces,
                usage,
            }
            | Script::Slow { pieces, usage, gap } => {
                tokio::time::sleep(gap).await;
                Ok(NormalizedResponse {
                    id: "mock-msg".into(),
                    model: req.model.clone(),
                    text: pieces.concat(),
                    tool_calls: Vec::new(),
                    finish: FinishReason::Stop,
                    usage,
                })
            }
        }
    }

    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError> {
        if let Some(failure) = self.record(creds) {
            return Err(failure.error());
        }
        let script = self.next_script(req);
        let inner = Arc::clone(&self.inner);
        let items: Vec<Result<StreamEvent, ProviderError>>;
        let mut gap = None;
        let mut hang = false;
        // Waited once, right after the model said it is reasoning.
        let mut think_for = None;
        match script {
            Script::Reply {
                pieces,
                usage,
                finish,
            } => {
                let mut v = vec![Ok(StreamEvent::Usage(Usage { output: 0, ..usage }))];
                v.extend(pieces.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                v.push(Ok(StreamEvent::Usage(usage)));
                v.push(Ok(StreamEvent::Finish(finish)));
                items = v;
            }
            Script::ToolCalls {
                text,
                calls,
                chunk,
                usage,
                fail_after,
            } => {
                let mut v = vec![Ok(StreamEvent::Usage(Usage { output: 0, ..usage }))];
                v.extend(text.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                for (i, call) in calls.into_iter().enumerate() {
                    let index = u32::try_from(i).unwrap_or(u32::MAX);
                    v.push(Ok(StreamEvent::ToolCall(ToolCallDelta {
                        index,
                        id: Some(call.id),
                        name: Some(call.name),
                        arguments: String::new(),
                    })));
                    let chars: Vec<char> = call.arguments.chars().collect();
                    for part in chars.chunks(chunk.max(1)) {
                        v.push(Ok(StreamEvent::ToolCall(ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            arguments: part.iter().collect(),
                        })));
                    }
                }
                if let Some(f) = fail_after {
                    v.push(Err(f.error()));
                } else {
                    v.push(Ok(StreamEvent::Usage(usage)));
                    v.push(Ok(StreamEvent::Finish(FinishReason::ToolCalls)));
                }
                items = v;
            }
            Script::FailEarly(f) => return Err(f.error()),
            Script::EndWithoutFinish { pieces, usage } => {
                let mut v = vec![Ok(StreamEvent::Usage(usage))];
                v.extend(pieces.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                items = v;
            }
            Script::FailMidStream {
                pieces,
                usage,
                failure,
            } => {
                let mut v: Vec<Result<StreamEvent, ProviderError>> = Vec::new();
                if let Some(u) = usage {
                    v.push(Ok(StreamEvent::Usage(u)));
                }
                v.extend(pieces.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                v.push(Err(failure.error()));
                items = v;
            }
            Script::Thinking {
                think_for: t,
                pieces,
                usage,
            } => {
                let mut v = vec![
                    Ok(StreamEvent::Usage(Usage { output: 0, ..usage })),
                    Ok(StreamEvent::Thinking),
                ];
                v.extend(pieces.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                v.push(Ok(StreamEvent::Usage(usage)));
                v.push(Ok(StreamEvent::Finish(FinishReason::Stop)));
                items = v;
                think_for = Some(t);
            }
            Script::Slow {
                pieces,
                usage,
                gap: g,
            } => {
                let mut v = vec![Ok(StreamEvent::Usage(usage))];
                v.extend(pieces.into_iter().map(|p| Ok(StreamEvent::Delta(p))));
                items = v;
                gap = Some(g);
                hang = true;
            }
        }
        let guard = CancelGuard { inner, done: false };
        let stream = futures_util::stream::iter(items).then(move |item| async move {
            if let Some(g) = gap {
                tokio::time::sleep(g).await;
            }
            let said_thinking = matches!(item, Ok(StreamEvent::Thinking));
            (item, said_thinking)
        });
        // The quiet time comes after the reasoning event was handed over, not before it.
        let mut wait_next = false;
        let stream = stream.then(move |(item, said_thinking)| {
            let wait = std::mem::replace(&mut wait_next, said_thinking)
                .then_some(think_for)
                .flatten();
            async move {
                if let Some(t) = wait {
                    tokio::time::sleep(t).await;
                }
                item
            }
        });
        let stream = stream.chain(futures_util::stream::once(async move {
            if hang {
                // Never finishes by itself. The guard flags the cancel when the stream drops.
                std::future::pending::<()>().await;
            }
            guard.finish();
            Ok(StreamEvent::Usage(Usage::default()))
        }));
        Ok(Box::pin(stream.filter_map(|r| async move {
            match r {
                Ok(StreamEvent::Usage(u)) if u.is_empty() => None,
                other => Some(other),
            }
        })))
    }
}
