//! Who is calling.
//!
//! Two kinds of caller:
//! - a **service** (a Studio server, an operator script) with one of the static
//!   `ROUTER_SERVICE_TOKENS`. It names the owner and the actor in headers and is trusted to;
//! - an **account** (Desktop, a browser) with its collab access token. The router never
//!   holds collab's signing key (the router is public and open source; a key that could forge
//!   tokens for all of collab must not live in it). Instead the token is shown to collab
//!   (`GET /v1/me`), which says whose it is, the roles in each workspace, and that it is still
//!   valid. The answer is cached briefly, never past the token's own expiry, and when collab
//!   cannot answer the request fails closed.
//!
//! The roles and the account id of an account caller come from collab, never from request
//! headers, so a user cannot ask to be someone else or claim a role.
//!
//! A later move to asymmetric tokens checked locally against a JWKS is a new
//! [`AccountVerifier`], nothing else changes.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

/// Role in a team workspace. Each role may do what the ones below it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamRole {
    Viewer,
    Operator,
    Owner,
}

/// What collab said about a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub account_id: String,
    pub roles: HashMap<String, TeamRole>,
    /// Unix seconds when the token stops being valid.
    pub expires_at: i64,
    /// The workspace the token is scoped to (`ws` claim of a scoped collab token), if any.
    pub team_scope: Option<String>,
}

impl TeamRole {
    pub fn as_str(self) -> &'static str {
        match self {
            TeamRole::Viewer => "viewer",
            TeamRole::Operator => "operator",
            TeamRole::Owner => "owner",
        }
    }
}

impl Identity {
    pub fn role_in(&self, team_id: &str) -> Option<TeamRole> {
        self.roles.get(team_id).copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// A bad, expired or too long lived token.
    Unauthorized(&'static str),
    /// Collab could not answer. Never a pass.
    Unavailable,
}

/// The caller of a request, as decided by the guard.
#[derive(Debug, Clone)]
pub enum Caller {
    Service,
    Account(Identity),
    /// An API key (`grt_...`) of this account. It calls models and reads its wallet, and nothing
    /// else: it cannot manage keys, top up or claim the trial.
    Key(Identity),
}

#[async_trait]
pub trait AccountVerifier: Send + Sync {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError>;
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `gca1.<payload>.<mac>`: the claims, read without checking the mac. Only for refusing
/// junk early and bounding the cache; collab still decides if the token is valid.
#[derive(Deserialize)]
struct Claims {
    iat: i64,
    exp: i64,
    #[serde(default)]
    ws: Option<String>,
}

fn peek(token: &str) -> Option<Claims> {
    let payload = token.strip_prefix("gca1.")?.split_once('.')?.0;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

const LEEWAY_SECS: i64 = 30;

#[derive(Deserialize)]
struct Me {
    account: MeAccount,
    #[serde(default)]
    workspaces: Vec<MeWorkspace>,
}

#[derive(Deserialize)]
struct MeAccount {
    id: String,
}

#[derive(Deserialize)]
struct MeWorkspace {
    id: String,
    role: TeamRole,
}

/// Asks collab, one request per call, with a hard timeout.
pub struct CollabVerifier {
    client: reqwest::Client,
    me_url: String,
    max_token_lifetime: Duration,
}

impl CollabVerifier {
    pub fn new(
        base_url: &str,
        timeout: Duration,
        max_token_lifetime: Duration,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .connect_timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            me_url: format!("{}/v1/me", base_url.trim_end_matches('/')),
            max_token_lifetime,
        })
    }
}

#[async_trait]
impl AccountVerifier for CollabVerifier {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        let claims = peek(token).ok_or(AuthError::Unauthorized("malformed_token"))?;
        if claims.exp.saturating_add(LEEWAY_SECS) < now_secs() {
            return Err(AuthError::Unauthorized("token_expired"));
        }
        let lifetime = u64::try_from(claims.exp.saturating_sub(claims.iat)).unwrap_or(u64::MAX);
        if lifetime > self.max_token_lifetime.as_secs() {
            return Err(AuthError::Unauthorized("token_lifetime_too_long"));
        }
        let response = self
            .client
            .get(&self.me_url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|err| {
                tracing::warn!(error = %err, "collab unreachable");
                AuthError::Unavailable
            })?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(AuthError::Unauthorized("token_rejected"));
        }
        if !status.is_success() {
            tracing::warn!(%status, "collab answered with an error");
            return Err(AuthError::Unavailable);
        }
        let me: Me = response.json().await.map_err(|_| AuthError::Unavailable)?;
        if me.account.id.trim().is_empty() {
            return Err(AuthError::Unavailable);
        }
        Ok(Identity {
            account_id: me.account.id,
            roles: me.workspaces.into_iter().map(|w| (w.id, w.role)).collect(),
            expires_at: claims.exp,
            team_scope: claims.ws.filter(|w| !w.is_empty()),
        })
    }
}

type CacheMap = HashMap<[u8; 32], (Instant, Result<Identity, AuthError>)>;

/// Short cache in front of a verifier, keyed by the hash of the token (the token itself is
/// not kept). A good answer lives at most `ttl` and never past the token's expiry; a refusal
/// lives `negative_ttl` so a bad token cannot hammer collab; an outage is never cached.
pub struct CachedVerifier<V> {
    inner: V,
    ttl: Duration,
    negative_ttl: Duration,
    max_entries: usize,
    entries: Mutex<CacheMap>,
}

impl<V: AccountVerifier> CachedVerifier<V> {
    pub fn new(inner: V, ttl: Duration, negative_ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            negative_ttl,
            max_entries: 10_000,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lookup(&self, key: &[u8; 32]) -> Option<Result<Identity, AuthError>> {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get(key) {
            Some((until, answer)) if *until > Instant::now() => Some(answer.clone()),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }

    fn store(&self, key: [u8; 32], life: Duration, answer: Result<Identity, AuthError>) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= self.max_entries {
            let now = Instant::now();
            map.retain(|_, (until, _)| *until > now);
            if map.len() >= self.max_entries {
                map.clear();
            }
        }
        map.insert(key, (Instant::now() + life, answer));
    }
}

#[async_trait]
impl<V: AccountVerifier> AccountVerifier for CachedVerifier<V> {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if let Some(hit) = self.lookup(&key) {
            return hit;
        }
        let answer = self.inner.verify(token).await;
        match &answer {
            Ok(identity) => {
                let left =
                    u64::try_from(identity.expires_at.saturating_sub(now_secs())).unwrap_or(0);
                let life = self.ttl.min(Duration::from_secs(left));
                if !life.is_zero() {
                    self.store(key, life, answer.clone());
                }
            }
            Err(AuthError::Unauthorized(_)) => self.store(key, self.negative_ttl, answer.clone()),
            Err(AuthError::Unavailable) => {}
        }
        answer
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting {
        calls: AtomicUsize,
        answer: Result<Identity, AuthError>,
    }

    #[async_trait]
    impl AccountVerifier for Counting {
        async fn verify(&self, _t: &str) -> Result<Identity, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }

    fn identity(valid_secs: i64) -> Identity {
        Identity {
            account_id: "acct_1".into(),
            roles: HashMap::new(),
            expires_at: now_secs() + valid_secs,
            team_scope: None,
        }
    }

    fn cached(answer: Result<Identity, AuthError>) -> CachedVerifier<Counting> {
        CachedVerifier::new(
            Counting {
                calls: AtomicUsize::new(0),
                answer,
            },
            Duration::from_secs(60),
            Duration::from_secs(5),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn good_answers_live_for_the_ttl_and_never_past_the_token() {
        let v = cached(Ok(identity(600)));
        v.verify("t").await.unwrap();
        v.verify("t").await.unwrap();
        assert_eq!(v.inner.calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(61)).await;
        v.verify("t").await.unwrap();
        assert_eq!(v.inner.calls.load(Ordering::SeqCst), 2);

        let short = cached(Ok(identity(10)));
        short.verify("t").await.unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        short.verify("t").await.unwrap();
        assert_eq!(short.inner.calls.load(Ordering::SeqCst), 2);
        let expired = cached(Ok(identity(-5)));
        let _ = expired.verify("t").await;
        let _ = expired.verify("t").await;
        assert_eq!(expired.inner.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn refusals_are_brief_and_outages_are_never_cached() {
        let v = cached(Err(AuthError::Unauthorized("token_rejected")));
        assert!(v.verify("bad").await.is_err());
        assert!(v.verify("bad").await.is_err());
        assert_eq!(v.inner.calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(v.verify("bad").await.is_err());
        assert_eq!(v.inner.calls.load(Ordering::SeqCst), 2);
        let down = cached(Err(AuthError::Unavailable));
        let _ = down.verify("t").await;
        let _ = down.verify("t").await;
        assert_eq!(down.inner.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn peek_reads_claims_and_rejects_junk() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"a","iat":100,"exp":700}"#);
        let c = peek(&format!("gca1.{payload}.mac")).unwrap();
        assert_eq!((c.iat, c.exp), (100, 700));
        assert!(peek("garbage").is_none());
        assert!(peek("gca1.!!.x").is_none());
        assert!(peek(&format!("jwt.{payload}.mac")).is_none());
    }
}
