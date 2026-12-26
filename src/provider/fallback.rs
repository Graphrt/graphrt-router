//! Calls a list of providers in order until one answers.
//!
//! A request that was routed has a list for its tier (`[main, backup1, backup2]`). A provider
//! that is down, rate limiting or unreadable hands the request to the next one. A request the
//! provider refused as wrong (a 4xx that is the caller's doing) is not passed on: another
//! provider would say the same.
//!
//! Each provider has a circuit breaker (`breaker.rs`). One that is open is skipped without a
//! call. A 429 or a 5xx is tried once more on the same provider after a short random wait
//! before moving on.
//!
//! A stream can only move on while nothing has reached the client: the stream is read up to its
//! first token here, and an error before that goes to the next provider. After the first token
//! the stream belongs to that provider, a different model is never joined into the middle of a
//! sentence.
//!
//! A model that says it is reasoning (`StreamEvent::Thinking`) before its first token is at
//! work, not quiet: it gets the time of a whole call (`attempt_timeout`) for that first token.
//!
//! A provider whose account with us is out of credit (`Unavailable("billing")`) is down like any
//! other, whatever status it used to say so.
//!
//! A provider with platform keys from billing (`platform_keys.rs`) gets one of them for each try,
//! picked by weight. A key that is refused, rate limited or out of credit is paused by its own
//! breaker and the next key of the same provider is tried at once, without counting against the
//! provider's breaker. When no key of the provider is left (every one failed for this request or
//! is paused) the provider's environment key is tried, when the router has one, and only then does
//! the request go to the next provider of the list. A call with the caller's own key never takes
//! a platform key.

use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;

use super::breaker::{CircuitBreaker, Health, SlowCheck};
use super::{
    Credentials, EventStream, NormalizedRequest, NormalizedResponse, Provider, ProviderError,
    StreamEvent,
};
use crate::estimate;
use crate::platform_keys::{KeyLease, KeyPick, KeyRing, is_key_failure};

/// One place a request can go: a model and the provider that serves it.
#[derive(Clone)]
pub struct Candidate {
    pub model: String,
    pub provider: Arc<dyn Provider>,
    /// The caller's own key for this provider (hosted BYOK). Wins over the credentials of the call.
    pub creds: Option<Credentials>,
}

#[derive(Debug, Clone, Copy)]
pub struct FallbackSettings {
    /// Wait before the one retry on the same provider. Up to half as much again is added at
    /// random. Zero retries at once.
    pub retry_delay: Duration,
    /// A stream that has not produced its first token by then is given up on.
    pub first_token_timeout: Duration,
    /// One normal (not streamed) call gets this long. Past it the call counts as a timeout
    /// and the next provider is tried. A stream whose model said it is reasoning gets this
    /// long for its first token too (when it is more than the first token wait).
    pub attempt_timeout: Duration,
}

impl Default for FallbackSettings {
    fn default() -> Self {
        Self {
            retry_delay: Duration::from_millis(150),
            first_token_timeout: Duration::from_secs(30),
            attempt_timeout: Duration::from_secs(120),
        }
    }
}

/// Input tokens that a first token comes in `first_token_timeout` for. Past this a prompt is
/// read (prefilled) for longer before the first word, so the wait grows with it.
const FIRST_TOKEN_FREE_INPUT: u64 = 16_000;
/// Another second of wait for this many input tokens past the free part.
const FIRST_TOKEN_TOKENS_PER_SECOND: u64 = 2_000;
/// The wait never grows past this many times the base.
const FIRST_TOKEN_MAX_FACTOR: u32 = 2;

/// How long a stream may stay silent before its first token: the base, plus a second per 2,000
/// input tokens above 16,000, at most twice the base. A 50,000 token prompt gets 47 s of the
/// 30 s base instead of failing over at 30 s while the provider is still reading it.
pub fn first_token_budget(base: Duration, input_tokens: u64) -> Duration {
    let extra = input_tokens.saturating_sub(FIRST_TOKEN_FREE_INPUT) / FIRST_TOKEN_TOKENS_PER_SECOND;
    (base + Duration::from_secs(extra)).min(base * FIRST_TOKEN_MAX_FACTOR)
}

/// Who answered, and what happened to the ones before.
#[derive(Debug, Clone)]
pub struct Served {
    pub provider: &'static str,
    pub model: String,
    /// Position in the list. 0 is the first choice.
    pub index: usize,
    /// Why each provider before this one was passed over.
    pub passed_over: Vec<&'static str>,
    /// The same, with the model and provider that were passed over and the finer cause
    /// (`timeout`, `upstream`, `stream`, `connection`...), for the response and the log.
    pub skipped: Vec<Skipped>,
    /// The breaker of the provider that answered, when breakers are in use.
    pub breaker: Option<Arc<CircuitBreaker>>,
    /// The id of the platform key the answer came with, when it came with one.
    pub key_id: Option<String>,
    /// How long the provider that answered took to its first token. Set for every stream,
    /// `None` for a normal call.
    pub first_token: Option<FirstToken>,
}

/// When the first token of a stream came, counted from the moment its provider was asked (the
/// providers that were passed over before it are not in this number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstToken {
    /// To the first token: text, a tool call, or the end of an empty answer.
    pub first_token_ms: u64,
    /// When the model said it was reasoning, if it did.
    pub thinking_started_ms: Option<u64>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// One candidate that did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub model: String,
    pub provider: &'static str,
    /// Coarse cause: `unavailable`, `rate_limited`, `circuit_open`...
    pub reason: &'static str,
    /// Finer cause when the provider error carries one, else empty.
    pub detail: &'static str,
}

impl Served {
    pub fn is_fallback(&self) -> bool {
        self.index > 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// The provider answered, even if the answer was a refusal of the request.
    Alive,
    /// The provider is not working.
    Down,
    /// No call was made, or it says nothing about the provider.
    Skip,
}

fn class(err: &ProviderError) -> Class {
    match err {
        ProviderError::Rejected { .. } => Class::Alive,
        ProviderError::Auth
        | ProviderError::RateLimited { .. }
        | ProviderError::Unavailable(_)
        | ProviderError::Protocol => Class::Down,
        ProviderError::NotConfigured | ProviderError::CircuitOpen { .. } => Class::Skip,
    }
}

/// The provider itself is failing (as opposed to refusing a bad request, or not being set up).
pub fn is_provider_failure(err: &ProviderError) -> bool {
    class(err) == Class::Down
}

fn reason(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::Rejected { .. } => "rejected",
        ProviderError::Auth => "auth",
        ProviderError::RateLimited { .. } => "rate_limited",
        ProviderError::Unavailable(_) => "unavailable",
        ProviderError::Protocol => "protocol",
        ProviderError::NotConfigured => "not_configured",
        ProviderError::CircuitOpen { .. } => "circuit_open",
    }
}

/// Which error to give the client when nobody answered: the one that says most.
fn rank(err: &ProviderError) -> u8 {
    match err {
        ProviderError::Auth
        | ProviderError::RateLimited { .. }
        | ProviderError::Unavailable(_)
        | ProviderError::Protocol => 3,
        ProviderError::CircuitOpen { .. } => 2,
        ProviderError::NotConfigured => 1,
        ProviderError::Rejected { .. } => 0,
    }
}

fn status_of(err: &ProviderError) -> Option<u16> {
    match err {
        ProviderError::Rejected { status, .. } => Some(*status),
        _ => None,
    }
}

fn detail(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::Unavailable(d) => d,
        _ => "",
    }
}

fn retryable(err: &ProviderError) -> bool {
    match err {
        // A timeout is not retried on the same provider: the retry would wait just as long
        // again (30 s for a first token) before the next provider gets its turn.
        ProviderError::Unavailable(d) if d.ends_with("timeout") => false,
        // An account that is out of credit is still out of credit 150 ms later.
        ProviderError::Unavailable("billing") => false,
        // Nor is a key that is set up wrong set up right 150 ms later.
        ProviderError::Unavailable("key_config") => false,
        ProviderError::Unavailable(_) => true,
        // A long Retry-After is the provider asking for time we do not have.
        ProviderError::RateLimited { retry_after_secs } => retry_after_secs.is_none_or(|s| s <= 1),
        _ => false,
    }
}

fn jittered(base: Duration) -> Duration {
    if base.is_zero() {
        return base;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let spread = u64::try_from(base.as_millis() / 2).unwrap_or(0).max(1);
    base + Duration::from_millis(u64::from(nanos) % spread)
}

fn request_for<'a>(norm: &'a NormalizedRequest, model: &str) -> Cow<'a, NormalizedRequest> {
    if norm.model == model {
        Cow::Borrowed(norm)
    } else {
        let mut own = norm.clone();
        own.model = model.to_owned();
        Cow::Owned(own)
    }
}

/// Run `attempt` on each candidate in turn. `health` is `None` for a request with the
/// caller's own key: their key failing says nothing about the provider.
///
/// `scope` names the conversation. A model that missed its first token for it is left to the end
/// of the line for a while (`Health::note_slow`), so the next calls of the conversation go to the
/// backup at once instead of waiting for the same timeout again. It is still tried when everything
/// before it failed, so it is never the reason a request has no answer.
///
/// `keys` are the platform keys, `None` for a call with the caller's own key. `attempt` gets the
/// credentials of the platform key it is to use, or `None` for the usual ones.
///
/// `caller_key` is set when the caller sent their own key with the call. A candidate with
/// credentials of its own (hosted BYOK) is on the caller's key too. Either way a failed attempt
/// says `byok = true`, so a person's bad key is not read as the provider failing.
#[allow(clippy::too_many_arguments)]
async fn run<T, F, Fut>(
    candidates: &[Candidate],
    health: Option<&Health>,
    keys: Option<&KeyRing>,
    caller_key: bool,
    scope: Option<&str>,
    request_id: Option<&str>,
    settings: &FallbackSettings,
    input_tokens: u64,
    attempt: F,
) -> Result<(T, Served), ProviderError>
where
    F: Fn(usize, Option<Credentials>) -> Fut,
    Fut: Future<Output = Result<T, ProviderError>>,
{
    let mut worst: Option<ProviderError> = None;
    let mut passed_over: Vec<&'static str> = Vec::new();
    let mut skipped: Vec<Skipped> = Vec::new();
    let mut provider_failed = false;

    // Models left alone for this conversation go to the end of the line, unless all of them are.
    let memory = health.zip(scope);
    let mut left_alone: Vec<usize> = Vec::new();
    if let Some((h, s)) = memory {
        for (i, c) in candidates.iter().enumerate() {
            match h.slow_check(s, &c.model) {
                SlowCheck::Skip { remaining } => {
                    left_alone.push(i);
                    tracing::info!(
                        target: "graphrt_router::fallback",
                        request_id,
                        provider = c.provider.id(),
                        model = %c.model,
                        remaining_secs = remaining.as_secs(),
                        "model left alone for this conversation, it was too slow a moment ago"
                    );
                }
                SlowCheck::TryAgain => tracing::info!(
                    target: "graphrt_router::fallback",
                    request_id,
                    provider = c.provider.id(),
                    model = %c.model,
                    "model tried again for this conversation, the time it was left alone is over"
                ),
                SlowCheck::Unknown => {}
            }
        }
        if left_alone.len() == candidates.len() {
            left_alone.clear();
        }
    }
    let order: Vec<usize> = (0..candidates.len())
        .filter(|i| !left_alone.contains(i))
        .chain(left_alone.iter().copied())
        .collect();
    for &i in &left_alone {
        let c = &candidates[i];
        passed_over.push("skipped");
        skipped.push(Skipped {
            model: c.model.clone(),
            provider: c.provider.id(),
            reason: "skipped",
            detail: "slow_recently",
        });
    }
    // The first choice is not answering for this conversation, which is why a backup is asked
    // first now. A refusal from that backup is then its own objection, as it is right after a
    // failure, and the rest of the line still gets its turn.
    if !left_alone.is_empty() {
        provider_failed = true;
    }

    for index in order {
        let cand = &candidates[index];
        // Tried after all, because nothing before it answered: it is no longer passed over.
        if left_alone.contains(&index) {
            skipped.retain(|k| k.model != cand.model);
            if let Some(pos) = passed_over.iter().position(|r| *r == "skipped") {
                passed_over.remove(pos);
            }
        }
        let breaker = health.map(|h| h.breaker(cand.provider.id()));
        let byok = caller_key || cand.creds.is_some();
        // A candidate with the caller's stored key (hosted BYOK) keeps it.
        let ring = keys.filter(|_| cand.creds.is_none());
        // Platform keys of this provider that failed for this request.
        let mut failed_keys: Vec<String> = Vec::new();
        // Every platform key of the provider failed or is paused, and the router has the
        // provider's environment key: that one is the last try before the next provider.
        let has_env_key = cand.provider.configured();
        let mut on_env = false;
        let mut retried = false;
        loop {
            let permit = match breaker.as_ref().map(CircuitBreaker::try_acquire) {
                Some(Err(denied)) => {
                    passed_over.push("circuit_open");
                    skipped.push(Skipped {
                        model: cand.model.clone(),
                        provider: cand.provider.id(),
                        reason: "circuit_open",
                        detail: "",
                    });
                    let err = ProviderError::CircuitOpen {
                        retry_after_secs: denied.retry_after.as_secs().max(1),
                    };
                    if worst.as_ref().is_none_or(|w| rank(&err) > rank(w)) {
                        worst = Some(err);
                    }
                    break;
                }
                Some(Ok(p)) => Some(p),
                None => None,
            };
            let pick = ring
                .filter(|_| !on_env)
                .map(|r| r.pick(cand.provider.id(), &failed_keys));
            let lease: Option<KeyLease<'_>> = match pick {
                None | Some(KeyPick::Env) => None,
                Some(KeyPick::Key(lease)) => Some(lease),
                Some(KeyPick::Exhausted { .. }) if has_env_key => {
                    on_env = true;
                    note_env_key(cand.provider.id(), "keys_paused");
                    None
                }
                Some(KeyPick::Exhausted { retry_after }) => {
                    // Every key of the provider is paused: no call, like an open breaker.
                    drop(permit);
                    passed_over.push("circuit_open");
                    skipped.push(Skipped {
                        model: cand.model.clone(),
                        provider: cand.provider.id(),
                        reason: "circuit_open",
                        detail: "keys_paused",
                    });
                    let err = ProviderError::CircuitOpen {
                        retry_after_secs: retry_after.as_secs().max(1),
                    };
                    if worst.as_ref().is_none_or(|w| rank(&err) > rank(w)) {
                        worst = Some(err);
                    }
                    break;
                }
            };
            let key_creds = lease.as_ref().map(KeyLease::credentials);
            // For the log of a failed call: the key's id, never its value.
            let key_id = lease.as_ref().map(|l| l.key().id.clone());
            let started = std::time::Instant::now();
            match attempt(index, key_creds).await {
                Ok(value) => {
                    if let Some(p) = permit {
                        p.success();
                    }
                    if let Some(l) = lease {
                        l.success();
                    }
                    return Ok((
                        value,
                        Served {
                            provider: cand.provider.id(),
                            model: cand.model.clone(),
                            index,
                            passed_over,
                            skipped,
                            breaker,
                            key_id,
                            first_token: None,
                        },
                    ));
                }
                Err(err) => {
                    let class = class(&err);
                    // The key was refused, rate limited or has no credit: that says nothing
                    // about the provider, so its breaker is not told.
                    let key_failed = lease.is_some() && is_key_failure(&err);
                    if let Some(l) = lease {
                        if key_failed {
                            failed_keys.push(l.key().id.clone());
                            l.failure(&err);
                        } else if class == Class::Alive {
                            l.success();
                        }
                    }
                    if let Some(p) = permit {
                        match class {
                            _ if key_failed => drop(p),
                            Class::Alive => p.success(),
                            Class::Down => p.failure(),
                            Class::Skip => drop(p),
                        }
                    }
                    // Another key of the same provider, at once and without a wait.
                    if key_failed
                        && ring.is_some_and(|r| r.has_another(cand.provider.id(), &failed_keys))
                    {
                        if worst.as_ref().is_none_or(|w| rank(&err) > rank(w)) {
                            worst = Some(err);
                        }
                        continue;
                    }
                    // No key of the provider is left: its environment key, at once, before the
                    // next provider.
                    if key_failed && has_env_key && !on_env {
                        on_env = true;
                        note_env_key(cand.provider.id(), "keys_failed");
                        if worst.as_ref().is_none_or(|w| rank(&err) > rank(w)) {
                            worst = Some(err);
                        }
                        continue;
                    }
                    if class == Class::Down {
                        provider_failed = true;
                    }
                    // The caller's mistake, and no provider has failed yet that could have
                    // caused it: this is the answer, not a reason to try somewhere else.
                    if matches!(err, ProviderError::Rejected { .. }) && !provider_failed {
                        return Err(err);
                    }
                    // With platform keys every key had its turn already.
                    let retry = !retried && retryable(&err) && !key_failed;
                    let why = reason(&err);
                    let why_detail = detail(&err);
                    // Too slow (no first token, or no answer in time): leave this model alone for
                    // this conversation for a while.
                    if why_detail.ends_with("timeout")
                        && let Some((h, s)) = memory
                        && let Some(for_how_long) = h.note_slow(s, &cand.model)
                    {
                        tracing::warn!(
                            target: "graphrt_router::fallback",
                            request_id,
                            provider = cand.provider.id(),
                            model = %cand.model,
                            detail = why_detail,
                            skip_secs = for_how_long.as_secs(),
                            "model will be left alone for this conversation, the next calls go to the backup"
                        );
                    }
                    // What a person on call needs to tell a slow provider from a dead one:
                    // who, which cause, how long the call lasted, how big the input was. No
                    // prompt text, and the provider's own message is not logged here.
                    tracing::warn!(
                        target: "graphrt_router::fallback",
                        request_id,
                        provider = cand.provider.id(),
                        model = %cand.model,
                        reason = why,
                        detail = why_detail,
                        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        retried,
                        input_tokens,
                        first_token_timeout_secs = first_token_budget(settings.first_token_timeout, input_tokens).as_secs(),
                        attempt_timeout_secs = settings.attempt_timeout.as_secs(),
                        status = status_of(&err),
                        platform_key_id = key_id.as_deref(),
                        byok,
                        "provider did not answer"
                    );
                    // Kept now, so that if the retry is turned away by the breaker the client
                    // still hears what really went wrong.
                    if worst.as_ref().is_none_or(|w| rank(&err) > rank(w)) {
                        worst = Some(err);
                    }
                    if retry {
                        retried = true;
                        tokio::time::sleep(jittered(settings.retry_delay)).await;
                        continue;
                    }
                    passed_over.push(why);
                    skipped.push(Skipped {
                        model: cand.model.clone(),
                        provider: cand.provider.id(),
                        reason: why,
                        detail: why_detail,
                    });
                    break;
                }
            }
        }
    }
    Err(worst.unwrap_or(ProviderError::NotConfigured))
}

/// Said once per request and provider when the platform keys are out and the environment key
/// takes over. The provider and why; never a key's value.
fn note_env_key(provider: &'static str, why: &'static str) {
    tracing::warn!(
        target: "graphrt_router::platform_keys",
        provider,
        source = "env",
        reason = why,
        "no platform key of the provider can serve, its environment key is used"
    );
}

/// The platform keys a call may take: none with the caller's own key (`health` is `None` then,
/// and `creds` holds their key).
fn platform_keys<'a>(health: Option<&'a Health>, creds: &Credentials) -> Option<&'a KeyRing> {
    health
        .filter(|_| creds.api_key.is_none())
        .map(|h| h.keys().as_ref())
}

/// A normal (not streamed) call.
pub async fn chat(
    candidates: &[Candidate],
    norm: &NormalizedRequest,
    creds: &Credentials,
    health: Option<&Health>,
    settings: &FallbackSettings,
) -> Result<(NormalizedResponse, Served), ProviderError> {
    chat_in(candidates, norm, creds, health, None, None, settings).await
}

/// [`chat`] for a conversation (`scope`), which remembers the models that were too slow.
/// `request_id` goes on every line logged about an attempt, to follow one request.
#[allow(clippy::too_many_arguments)]
pub async fn chat_in(
    candidates: &[Candidate],
    norm: &NormalizedRequest,
    creds: &Credentials,
    health: Option<&Health>,
    scope: Option<&str>,
    request_id: Option<&str>,
    settings: &FallbackSettings,
) -> Result<(NormalizedResponse, Served), ProviderError> {
    run(
        candidates,
        health,
        platform_keys(health, creds),
        creds.api_key.is_some(),
        scope,
        request_id,
        settings,
        estimate::input_tokens(norm),
        |i, key: Option<Credentials>| async move {
            let c = &candidates[i];
            tokio::time::timeout(
                settings.attempt_timeout,
                c.provider.chat(
                    &request_for(norm, &c.model),
                    c.creds.as_ref().or(key.as_ref()).unwrap_or(creds),
                ),
            )
            .await
            .unwrap_or(Err(ProviderError::Unavailable("attempt_timeout")))
        },
    )
    .await
}

/// A streamed call. The stream that comes back has already produced its first token (or its
/// end), so everything after is the answer of the provider in `Served`.
pub async fn chat_stream(
    candidates: &[Candidate],
    norm: &NormalizedRequest,
    creds: &Credentials,
    health: Option<&Health>,
    settings: &FallbackSettings,
) -> Result<(EventStream, Served), ProviderError> {
    chat_stream_in(candidates, norm, creds, health, None, None, settings).await
}

/// [`chat_stream`] for a conversation (`scope`), which remembers the models that were too slow.
/// `request_id` goes on every line logged about an attempt, to follow one request.
#[allow(clippy::too_many_arguments)]
pub async fn chat_stream_in(
    candidates: &[Candidate],
    norm: &NormalizedRequest,
    creds: &Credentials,
    health: Option<&Health>,
    scope: Option<&str>,
    request_id: Option<&str>,
    settings: &FallbackSettings,
) -> Result<(EventStream, Served), ProviderError> {
    let ((stream, first_token), mut served) = run(
        candidates,
        health,
        platform_keys(health, creds),
        creds.api_key.is_some(),
        scope,
        request_id,
        settings,
        estimate::input_tokens(norm),
        |i, key: Option<Credentials>| async move {
            let c = &candidates[i];
            let asked = tokio::time::Instant::now();
            let stream = c
                .provider
                .chat_stream(
                    &request_for(norm, &c.model),
                    c.creds.as_ref().or(key.as_ref()).unwrap_or(creds),
                )
                .await?;
            let budget =
                first_token_budget(settings.first_token_timeout, estimate::input_tokens(norm));
            prime(stream, budget, settings.attempt_timeout, asked).await
        },
    )
    .await?;
    served.first_token = Some(first_token);
    Ok((stream, served))
}

/// Read a stream up to its first token. Usage reports that come before it are kept and handed
/// on, in order. Dropping a stream that failed cancels its upstream call.
///
/// A model that says it is reasoning is given `thinking_timeout` (counted from the start) for its
/// first token instead of `timeout`, when that is longer: the silence is the model at work.
///
/// `asked` is when the provider was called. The times that come back are counted from it, so
/// they hold the wait for the provider's headers too; the two waits are counted from here.
async fn prime(
    mut stream: EventStream,
    timeout: Duration,
    thinking_timeout: Duration,
    asked: tokio::time::Instant,
) -> Result<(EventStream, FirstToken), ProviderError> {
    let mut held: Vec<Result<StreamEvent, ProviderError>> = Vec::new();
    let opened = tokio::time::Instant::now();
    let mut deadline = opened + timeout;
    let mut thinking = false;
    let mut thinking_started_ms: Option<u64> = None;
    loop {
        let next = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| {
                ProviderError::Unavailable(if thinking {
                    "thinking_timeout"
                } else {
                    "first_token_timeout"
                })
            })?;
        match next {
            None => return Err(ProviderError::Unavailable("stream")),
            Some(Err(e)) => return Err(e),
            // Not part of the answer, so it is not kept.
            Some(Ok(StreamEvent::Thinking)) => {
                if !thinking {
                    thinking = true;
                    thinking_started_ms = Some(millis(asked.elapsed()));
                    deadline = opened + timeout.max(thinking_timeout);
                }
            }
            Some(Ok(event)) => {
                let started = matches!(
                    event,
                    StreamEvent::Delta(_) | StreamEvent::ToolCall(_) | StreamEvent::Finish(_)
                );
                held.push(Ok(event));
                if started {
                    break;
                }
            }
        }
    }
    let first_token = FirstToken {
        first_token_ms: millis(asked.elapsed()),
        thinking_started_ms,
    };
    Ok((
        Box::pin(futures_util::stream::iter(held).chain(stream)),
        first_token,
    ))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::provider::breaker::{BreakerSettings, BreakerState};
    use crate::provider::mock::{MockFailure, MockProvider, Script};
    use crate::provider::{FinishReason, NormMessage, Role, Usage};

    fn req() -> NormalizedRequest {
        NormalizedRequest {
            model: "a-main".into(),
            system: None,
            messages: vec![NormMessage::text(Role::User, "hi")],
            max_tokens: 10,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: None,
            reasoning_effort: None,
            response_format: None,
            cache: Default::default(),
        }
    }

    fn settings() -> FallbackSettings {
        FallbackSettings {
            retry_delay: Duration::ZERO,
            first_token_timeout: Duration::from_millis(200),
            attempt_timeout: Duration::from_millis(200),
        }
    }

    struct Rig {
        a: MockProvider,
        b: MockProvider,
        chain: Vec<Candidate>,
        health: Health,
    }

    fn rig() -> Rig {
        let a = MockProvider::with_identity("a", "a-");
        let b = MockProvider::with_identity("b", "b-");
        let chain = vec![
            Candidate {
                model: "a-main".into(),
                provider: Arc::new(a.clone()),
                creds: None,
            },
            Candidate {
                model: "b-backup".into(),
                provider: Arc::new(b.clone()),
                creds: None,
            },
        ];
        Rig {
            a,
            b,
            chain,
            health: Health::new(BreakerSettings {
                failure_threshold: 3,
                window: Duration::from_secs(60),
                open_for: Duration::from_secs(20),
            }),
        }
    }

    async fn ask(r: &Rig) -> Result<(NormalizedResponse, Served), ProviderError> {
        chat(
            &r.chain,
            &req(),
            &Credentials::default(),
            Some(&r.health),
            &settings(),
        )
        .await
    }

    #[tokio::test]
    async fn the_first_choice_answers_when_it_is_well() {
        let r = rig();
        let (resp, served) = ask(&r).await.expect("answered");
        assert_eq!((served.provider, served.index), ("a", 0));
        assert_eq!(resp.model, "a-main");
        assert_eq!(r.b.calls(), 0);
    }

    #[tokio::test]
    async fn a_provider_that_is_down_hands_over_after_one_retry() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Unavailable));
        let (resp, served) = ask(&r).await.expect("answered");
        assert_eq!((served.provider, served.index), ("b", 1));
        assert_eq!(
            resp.model, "b-backup",
            "the backup is asked for its own model"
        );
        assert_eq!(served.passed_over, vec!["unavailable"]);
        assert_eq!(r.a.calls(), 2, "tried, retried once");
        assert_eq!(r.b.calls(), 1);
        assert_eq!(
            served.skipped,
            vec![Skipped {
                model: "a-main".into(),
                provider: "a",
                reason: "unavailable",
                detail: "upstream",
            }]
        );
    }

    #[test]
    fn a_big_prompt_gets_more_time_for_its_first_token_but_not_without_limit() {
        let base = Duration::from_secs(30);
        assert_eq!(first_token_budget(base, 0), base);
        assert_eq!(first_token_budget(base, 16_000), base);
        assert_eq!(first_token_budget(base, 28_000), Duration::from_secs(36));
        assert_eq!(first_token_budget(base, 51_000), Duration::from_secs(47));
        assert_eq!(first_token_budget(base, 1_000_000), Duration::from_secs(60));
        // A short test timeout stays short.
        assert_eq!(
            first_token_budget(Duration::from_millis(300), 100),
            Duration::from_millis(300)
        );
    }

    #[tokio::test]
    async fn a_timeout_is_not_retried_on_the_same_provider() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Timeout));
        let (_, served) = ask(&r).await.expect("answered");
        assert_eq!(served.provider, "b");
        assert_eq!(r.a.calls(), 1, "a retry would wait as long again");
        assert_eq!(served.skipped[0].detail, "timeout");
    }

    #[tokio::test]
    async fn a_retry_that_works_stays_on_the_same_provider() {
        let r = rig();
        r.a.push(Script::FailEarly(MockFailure::Unavailable));
        let (_, served) = ask(&r).await.expect("answered");
        assert_eq!(served.provider, "a");
        assert_eq!(r.a.calls(), 2);
        assert_eq!(r.b.calls(), 0);
    }

    #[tokio::test]
    async fn a_long_retry_after_is_not_waited_for_the_next_provider_gets_it() {
        let r = rig();
        // The mock asks for 2 seconds.
        r.a.set_down(Some(MockFailure::RateLimited));
        let (_, served) = ask(&r).await.expect("answered");
        assert_eq!(served.provider, "b");
        assert_eq!(r.a.calls(), 1, "no retry");
        assert_eq!(served.passed_over, vec!["rate_limited"]);
    }

    #[tokio::test]
    async fn a_rejection_is_the_answer_and_is_not_passed_on() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Rejected));
        let err = ask(&r).await.expect_err("refused");
        assert!(matches!(err, ProviderError::Rejected { .. }));
        assert_eq!(r.a.calls(), 1, "no retry for a 4xx");
        assert_eq!(r.b.calls(), 0);
    }

    #[tokio::test]
    async fn a_rejection_after_a_failure_is_that_providers_own_trouble() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Unavailable));
        r.b.set_down(Some(MockFailure::Rejected));
        let err = ask(&r).await.expect_err("nobody answered");
        // What went wrong first is what the client is told.
        assert!(matches!(err, ProviderError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_provider_with_no_key_is_skipped_and_never_trips_its_breaker() {
        let r = rig();
        r.a.set_down(Some(MockFailure::NotConfigured));
        for _ in 0..10 {
            let (_, served) = ask(&r).await.expect("answered");
            assert_eq!(served.provider, "b");
        }
        assert_eq!(r.health.breaker("a").state(), BreakerState::Closed);
    }

    #[tokio::test]
    async fn nobody_answering_is_an_error_not_a_hang() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Unavailable));
        r.b.set_down(Some(MockFailure::RateLimited));
        let err = ask(&r).await.expect_err("nobody answered");
        assert!(matches!(err, ProviderError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_open_breaker_is_skipped_without_a_call_then_probed_and_closed() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Unavailable));
        // Three failed calls in a row (one request is a call and its retry) open it.
        ask(&r).await.expect("answered by b");
        ask(&r).await.expect("answered by b");
        assert_eq!(r.health.breaker("a").state(), BreakerState::Open);
        let calls = r.a.calls();
        let (_, served) = ask(&r).await.expect("answered by b");
        assert_eq!(served.passed_over, vec!["circuit_open"]);
        assert_eq!(r.a.calls(), calls, "a was not called while open");

        // Open for 20 seconds, then a probe. It is a real clock here, so shorten the wait by
        // opening a breaker with a short cooldown.
        let short = Health::new(BreakerSettings {
            failure_threshold: 1,
            window: Duration::from_secs(60),
            open_for: Duration::from_millis(60),
        });
        r.a.set_down(Some(MockFailure::Unavailable));
        chat(
            &r.chain,
            &req(),
            &Credentials::default(),
            Some(&short),
            &settings(),
        )
        .await
        .expect("b answers");
        assert_eq!(short.breaker("a").state(), BreakerState::Open);
        tokio::time::sleep(Duration::from_millis(80)).await;
        r.a.set_down(None);
        let (_, served) = chat(
            &r.chain,
            &req(),
            &Credentials::default(),
            Some(&short),
            &settings(),
        )
        .await
        .expect("the probe works");
        assert_eq!(served.provider, "a");
        assert_eq!(short.breaker("a").state(), BreakerState::Closed);
    }

    #[tokio::test]
    async fn every_breaker_open_is_a_clear_error_with_a_wait() {
        let r = rig();
        for p in ["a", "b"] {
            for _ in 0..3 {
                r.health.breaker(p).note_failure();
            }
        }
        let err = ask(&r).await.expect_err("nothing to call");
        assert!(
            matches!(err, ProviderError::CircuitOpen { retry_after_secs } if retry_after_secs >= 1)
        );
        assert_eq!((r.a.calls(), r.b.calls()), (0, 0));
    }

    #[tokio::test]
    async fn own_key_requests_do_not_touch_breakers() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Auth));
        for _ in 0..5 {
            let _ = chat(
                &r.chain[..1],
                &req(),
                &Credentials::default(),
                None,
                &settings(),
            )
            .await;
        }
        assert_eq!(r.health.breaker("a").state(), BreakerState::Closed);
    }

    fn pieces(text: &str) -> Script {
        Script::Reply {
            pieces: vec![text.into()],
            usage: Usage {
                input: 3,
                output: 2,
                ..Usage::default()
            },
            finish: FinishReason::Stop,
        }
    }

    async fn collect(mut s: EventStream) -> (String, Option<ProviderError>) {
        let mut text = String::new();
        while let Some(item) = s.next().await {
            match item {
                Ok(StreamEvent::Delta(t)) => text.push_str(&t),
                Ok(_) => {}
                Err(e) => return (text, Some(e)),
            }
        }
        (text, None)
    }

    #[tokio::test]
    async fn a_stream_that_fails_before_its_first_token_moves_on() {
        let r = rig();
        // Fails when opened, and fails as its first event.
        r.a.push(Script::FailEarly(MockFailure::Unavailable));
        r.a.push(Script::FailMidStream {
            pieces: Vec::new(),
            usage: None,
            failure: MockFailure::Unavailable,
        });
        let (stream, served) = chat_stream(
            &r.chain,
            &req(),
            &Credentials::default(),
            Some(&r.health),
            &settings(),
        )
        .await
        .expect("b streams");
        assert_eq!(served.provider, "b");
        let (text, err) = collect(stream).await;
        assert_eq!(text, "mock reply");
        assert!(err.is_none());

        r.a.push(Script::FailMidStream {
            pieces: Vec::new(),
            usage: Some(Usage {
                input: 2,
                ..Usage::default()
            }),
            failure: MockFailure::Unavailable,
        });
        r.a.push(Script::FailEarly(MockFailure::Unavailable));
        let (stream, served) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &settings())
                .await
                .expect("b streams");
        assert_eq!(served.provider, "b");
        drop(stream);
    }

    #[tokio::test]
    async fn a_stream_that_breaks_after_its_first_token_is_not_moved() {
        let r = rig();
        r.a.push(Script::FailMidStream {
            pieces: vec!["Hel".into()],
            usage: None,
            failure: MockFailure::Unavailable,
        });
        let (stream, served) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &settings())
                .await
                .expect("a started");
        assert_eq!(served.provider, "a");
        let (text, err) = collect(stream).await;
        assert_eq!(text, "Hel");
        assert!(matches!(err, Some(ProviderError::Unavailable(_))));
        assert_eq!(r.b.calls(), 0, "no other model joins the sentence");
    }

    #[tokio::test]
    async fn usage_before_the_first_token_is_kept_in_order() {
        let r = rig();
        r.a.push(pieces("ok"));
        let (mut stream, _) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &settings())
                .await
                .expect("streams");
        let mut kinds = Vec::new();
        while let Some(Ok(ev)) = stream.next().await {
            kinds.push(match ev {
                StreamEvent::Usage(_) => "usage",
                StreamEvent::Delta(_) => "delta",
                StreamEvent::ToolCall(_) => "tool_call",
                StreamEvent::Finish(_) => "finish",
                StreamEvent::Thinking => "thinking",
            });
        }
        assert_eq!(kinds, vec!["usage", "delta", "usage", "finish"]);
    }

    #[tokio::test]
    async fn a_call_that_takes_too_long_counts_as_a_timeout_and_moves_on() {
        let r = rig();
        for _ in 0..2 {
            r.a.push(Script::Slow {
                pieces: vec!["late".into()],
                usage: Usage::default(),
                gap: Duration::from_secs(5),
            });
        }
        let started = std::time::Instant::now();
        let (_, served) = ask(&r).await.expect("answered");
        assert_eq!(served.provider, "b");
        assert_eq!(served.passed_over, vec!["unavailable"]);
        assert_eq!(served.skipped[0].detail, "attempt_timeout");
        assert_eq!(r.a.calls(), 1, "a timeout is not retried");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_stream_that_never_starts_is_given_up_on() {
        let r = rig();
        for _ in 0..2 {
            // Once, and again on the retry.
            r.a.push(Script::Slow {
                pieces: vec!["late".into()],
                usage: Usage::default(),
                gap: Duration::from_secs(5),
            });
        }
        let started = std::time::Instant::now();
        let (stream, served) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &settings())
                .await
                .expect("b streams");
        assert_eq!(served.provider, "b");
        assert_eq!(served.skipped[0].detail, "first_token_timeout");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(stream);
    }

    #[tokio::test]
    async fn a_provider_out_of_credit_hands_over_at_once_and_counts_against_its_breaker() {
        let r = rig();
        r.a.set_down(Some(MockFailure::Billing));
        let (_, served) = ask(&r).await.expect("answered");
        assert_eq!((served.provider, served.index), ("b", 1));
        assert_eq!(r.a.calls(), 1, "no retry: the credit is not back in 150 ms");
        assert_eq!(served.skipped[0].reason, "unavailable");
        assert_eq!(served.skipped[0].detail, "billing");
        // Three of them pause the provider, so the next request does not even ask.
        for _ in 0..2 {
            ask(&r).await.expect("answered");
        }
        assert_eq!(r.health.breaker("a").state(), BreakerState::Open);
        ask(&r).await.expect("answered");
        assert_eq!(r.a.calls(), 3, "paused, not called again");
    }

    /// Three in a line, as the hosted tiers are: `[a-main, b-backup, c-last]`.
    fn rig_of_three() -> (Rig, MockProvider) {
        let mut r = rig();
        let c = MockProvider::with_identity("c", "c-");
        r.chain.push(Candidate {
            model: "c-last".into(),
            provider: Arc::new(c.clone()),
            creds: None,
        });
        (r, c)
    }

    async fn stream_in(
        r: &Rig,
        scope: &str,
        settings: &FallbackSettings,
    ) -> Result<(EventStream, Served), ProviderError> {
        chat_stream_in(
            &r.chain,
            &req(),
            &Credentials::default(),
            Some(&r.health),
            Some(scope),
            None,
            settings,
        )
        .await
    }

    // Round 21: Sonnet had timed out for the conversation, so the third call asked Gemini first.
    // Gemini refused (its account was out of credit, a 4xx), and with nobody "failed" before it
    // in that call the refusal went to the client although Azure was next in line.
    #[tokio::test]
    async fn a_backup_that_refuses_while_the_first_choice_is_left_alone_is_passed_over() {
        let (r, c) = rig_of_three();
        r.health.set_skip_for(Duration::from_secs(300));
        r.a.set_down(Some(MockFailure::Timeout));
        r.b.set_down(Some(MockFailure::Rejected));
        let (_, served) = stream_in(&r, "talk", &settings()).await.expect("c streams");
        assert_eq!(served.provider, "c", "a failed, so b's refusal is b's own");

        // The next call of the conversation: a is left alone, b is asked first and refuses.
        let (stream, served) = stream_in(&r, "talk", &settings()).await.expect("c streams");
        assert_eq!(served.provider, "c");
        assert_eq!(r.a.calls(), 1, "a was left alone, then not needed");
        assert_eq!(c.calls(), 2);
        assert_eq!(
            served
                .skipped
                .iter()
                .map(|k| (k.model.as_str(), k.reason, k.detail))
                .collect::<Vec<_>>(),
            vec![
                ("a-main", "skipped", "slow_recently"),
                ("b-backup", "rejected", "")
            ]
        );
        drop(stream);
    }

    #[tokio::test]
    async fn every_stream_has_a_first_token_time_and_a_normal_call_has_none() {
        let r = rig();
        let (stream, served) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &settings())
                .await
                .expect("a streams");
        let timing = served.first_token.expect("a stream has a first token time");
        assert_eq!(timing.thinking_started_ms, None, "it did not reason");
        assert!(timing.first_token_ms < 200, "{timing:?}");
        drop(stream);

        let (_, served) = chat(&r.chain, &req(), &Credentials::default(), None, &settings())
            .await
            .expect("a answers");
        assert_eq!(served.first_token, None);
    }

    #[tokio::test]
    async fn a_model_that_is_reasoning_gets_the_time_of_a_whole_call_for_its_first_token() {
        let r = rig();
        let patient = FallbackSettings {
            retry_delay: Duration::ZERO,
            first_token_timeout: Duration::from_millis(100),
            attempt_timeout: Duration::from_secs(5),
        };
        // Quiet for four times the first token wait, but it said it was reasoning.
        r.a.push(Script::Thinking {
            think_for: Duration::from_millis(400),
            pieces: vec!["thought it through".into()],
            usage: Usage {
                input: 3,
                output: 9,
                ..Usage::default()
            },
        });
        let (mut stream, served) =
            chat_stream(&r.chain, &req(), &Credentials::default(), None, &patient)
                .await
                .expect("a streams");
        assert_eq!((served.provider, served.index), ("a", 0));
        assert_eq!(r.b.calls(), 0);
        // How long it reasoned is known to whoever logs the call.
        let timing = served.first_token.expect("a stream has a first token time");
        let began = timing.thinking_started_ms.expect("it said it reasoned");
        assert!(began < 400, "the marker came at once: {timing:?}");
        assert!(
            (400..5_000).contains(&timing.first_token_ms),
            "the first token came after the reasoning: {timing:?}"
        );
        let mut kinds = Vec::new();
        let mut text = String::new();
        while let Some(Ok(ev)) = stream.next().await {
            kinds.push(match ev {
                StreamEvent::Usage(_) => "usage",
                StreamEvent::Delta(t) => {
                    text.push_str(&t);
                    "delta"
                }
                StreamEvent::ToolCall(_) => "tool_call",
                StreamEvent::Finish(_) => "finish",
                StreamEvent::Thinking => "thinking",
            });
        }
        assert_eq!(text, "thought it through");
        assert_eq!(
            kinds,
            vec!["usage", "delta", "usage", "finish"],
            "the reasoning marker is not part of the answer"
        );
    }

    #[tokio::test]
    async fn reasoning_without_end_is_given_up_on_and_the_model_is_left_alone() {
        let r = rig();
        r.health.set_skip_for(Duration::from_secs(300));
        let s = FallbackSettings {
            retry_delay: Duration::ZERO,
            first_token_timeout: Duration::from_millis(50),
            attempt_timeout: Duration::from_millis(250),
        };
        r.a.push(Script::Thinking {
            think_for: Duration::from_secs(5),
            pieces: vec!["late".into()],
            usage: Usage::default(),
        });
        let started = std::time::Instant::now();
        let (stream, served) = stream_in(&r, "talk", &s).await.expect("b streams");
        assert_eq!(served.provider, "b");
        assert_eq!(served.skipped[0].detail, "thinking_timeout");
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "it had the longer wait, not the first token one"
        );
        // The time is the backup's own: the 250 ms spent on the first choice is not in it, and
        // the backup did not reason.
        let timing = served.first_token.expect("a stream has a first token time");
        assert!(timing.first_token_ms < 250, "{timing:?}");
        assert_eq!(timing.thinking_started_ms, None);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(r.a.calls(), 1, "a timeout is not retried");
        drop(stream);
        // Too slow is too slow: the conversation's next call goes to the backup at once.
        let (_, served) = stream_in(&r, "talk", &s).await.expect("b streams");
        assert_eq!(served.skipped[0].detail, "slow_recently");
        assert_eq!(r.a.calls(), 1);
    }
}
