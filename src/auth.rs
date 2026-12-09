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

    /// The names of the given workspaces, asked with the token of a member (only for the console
    /// picker). A workspace whose name cannot be had is left out: a name is a label, never a
    /// reason to refuse anything.
    async fn workspace_names(&self, _token: &str, _ids: &[String]) -> HashMap<String, String> {
        HashMap::new()
    }

    /// What collab says of the members of one workspace, by account id, asked with the token of
    /// a member (only for the usage table of the console). Like a name it is a label: a member
    /// collab does not tell about is left out, and nothing is refused for it.
    async fn workspace_members(&self, _token: &str, _id: &str) -> HashMap<String, MemberLabel> {
        HashMap::new()
    }
}

/// What the console may call a member of a team. Either part may be missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberLabel {
    pub name: Option<String>,
    pub email: Option<String>,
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
    workspaces_url: String,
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
            workspaces_url: format!("{}/v1/workspaces", base_url.trim_end_matches('/')),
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

    async fn workspace_names(&self, token: &str, ids: &[String]) -> HashMap<String, String> {
        let asks = ids.iter().filter(|id| is_path_id(id)).map(|id| async move {
            let url = format!("{}/{id}", self.workspaces_url);
            let response = self.client.get(url).bearer_auth(token).send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body: WorkspaceName = response.json().await.ok()?;
            let name = clean_name(&body.name?)?;
            Some((id.clone(), name))
        });
        futures_util::future::join_all(asks)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn workspace_members(&self, token: &str, id: &str) -> HashMap<String, MemberLabel> {
        if !is_path_id(id) {
            return HashMap::new();
        }
        let url = format!("{}/{id}", self.workspaces_url);
        let Ok(response) = self.client.get(url).bearer_auth(token).send().await else {
            return HashMap::new();
        };
        if !response.status().is_success() {
            return HashMap::new();
        }
        let Ok(body) = response.json::<WorkspaceMembers>().await else {
            return HashMap::new();
        };
        body.members_list
            .into_iter()
            .filter_map(|m| {
                let label = MemberLabel {
                    name: m.name.as_deref().and_then(clean_name),
                    email: m.email.as_deref().and_then(clean_email),
                };
                let known = label.name.is_some() || label.email.is_some();
                (known && !m.id.is_empty()).then_some((m.id, label))
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct WorkspaceName {
    name: Option<String>,
}

#[derive(Deserialize)]
struct WorkspaceMembers {
    #[serde(default)]
    members_list: Vec<WorkspaceMember>,
}

#[derive(Deserialize)]
struct WorkspaceMember {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

/// An email for the usage table: trimmed, no spaces, one `@`, of a sane length. Anything else is no email.
fn clean_email(raw: &str) -> Option<String> {
    let email = raw.trim();
    let sane = email.len() <= 254
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    sane.then(|| email.to_string())
}

/// A workspace id that is safe as a path segment.
fn is_path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A name for the picker: one line, at most 80 characters; empty is no name.
fn clean_name(raw: &str) -> Option<String> {
    let one_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = one_line.chars().take(80).collect();
    (!name.is_empty()).then_some(name)
}

/// The members of one workspace, by account id.
type Members = HashMap<String, MemberLabel>;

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
    names: Mutex<HashMap<String, (Instant, String)>>,
    members: Mutex<HashMap<String, (Instant, Members)>>,
}

/// How long a workspace name is kept: names rarely change and are only a label.
const NAME_TTL: Duration = Duration::from_secs(600);

impl<V: AccountVerifier> CachedVerifier<V> {
    pub fn new(inner: V, ttl: Duration, negative_ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            negative_ttl,
            max_entries: 10_000,
            entries: Mutex::new(HashMap::new()),
            names: Mutex::new(HashMap::new()),
            members: Mutex::new(HashMap::new()),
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

    async fn workspace_names(&self, token: &str, ids: &[String]) -> HashMap<String, String> {
        let now = Instant::now();
        let mut found = HashMap::new();
        let mut missing = Vec::new();
        {
            let map = self.names.lock().unwrap_or_else(PoisonError::into_inner);
            for id in ids {
                match map.get(id) {
                    Some((until, name)) if *until > now => {
                        found.insert(id.clone(), name.clone());
                    }
                    _ => missing.push(id.clone()),
                }
            }
        }
        if missing.is_empty() {
            return found;
        }
        let fresh = self.inner.workspace_names(token, &missing).await;
        let mut map = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= self.max_entries {
            map.clear();
        }
        for (id, name) in fresh {
            map.insert(id.clone(), (now + NAME_TTL, name.clone()));
            found.insert(id, name);
        }
        found
    }

    async fn workspace_members(&self, token: &str, id: &str) -> HashMap<String, MemberLabel> {
        let now = Instant::now();
        {
            let map = self.members.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, labels)) = map.get(id).filter(|(until, _)| *until > now) {
                return labels.clone();
            }
        }
        let fresh = self.inner.workspace_members(token, id).await;
        // An empty answer (collab down, or it would not say) is asked again next time.
        if !fresh.is_empty() {
            let mut map = self.members.lock().unwrap_or_else(PoisonError::into_inner);
            if map.len() >= self.max_entries {
                map.clear();
            }
            map.insert(id.to_string(), (now + NAME_TTL, fresh.clone()));
        }
        fresh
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

    struct Named {
        asks: AtomicUsize,
    }

    #[async_trait]
    impl AccountVerifier for Named {
        async fn verify(&self, _t: &str) -> Result<Identity, AuthError> {
            Ok(identity(600))
        }

        async fn workspace_names(&self, _t: &str, ids: &[String]) -> HashMap<String, String> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            ids.iter()
                .filter(|id| id.as_str() != "ws_nameless")
                .map(|id| (id.clone(), format!("Team {id}")))
                .collect()
        }
    }

    #[tokio::test]
    async fn names_are_kept_and_a_missing_name_is_asked_again() {
        let v = CachedVerifier::new(
            Named {
                asks: AtomicUsize::new(0),
            },
            Duration::from_secs(60),
            Duration::from_secs(5),
        );
        let ids = vec!["ws_a".to_string(), "ws_nameless".to_string()];
        let first = v.workspace_names("t", &ids).await;
        assert_eq!(first.get("ws_a").map(String::as_str), Some("Team ws_a"));
        assert!(!first.contains_key("ws_nameless"));
        let second = v.workspace_names("t", &ids).await;
        assert_eq!(second, first);
        // ws_a came from the cache, only the nameless one was asked again
        assert_eq!(v.inner.asks.load(Ordering::SeqCst), 2);
        let only_known = v.workspace_names("t", &ids[..1]).await;
        assert_eq!(only_known.len(), 1);
        assert_eq!(v.inner.asks.load(Ordering::SeqCst), 2);
    }

    struct Staffed {
        asks: AtomicUsize,
    }

    #[async_trait]
    impl AccountVerifier for Staffed {
        async fn verify(&self, _t: &str) -> Result<Identity, AuthError> {
            Ok(identity(600))
        }

        async fn workspace_members(&self, _t: &str, id: &str) -> HashMap<String, MemberLabel> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            if id == "ws_silent" {
                return HashMap::new();
            }
            HashMap::from([(
                "acct_ana".to_string(),
                MemberLabel {
                    name: Some("Ana".into()),
                    email: None,
                },
            )])
        }
    }

    #[tokio::test]
    async fn members_are_kept_per_workspace_and_an_empty_answer_is_asked_again() {
        let v = CachedVerifier::new(
            Staffed {
                asks: AtomicUsize::new(0),
            },
            Duration::from_secs(60),
            Duration::from_secs(5),
        );
        let first = v.workspace_members("t", "ws_a").await;
        assert_eq!(first["acct_ana"].name.as_deref(), Some("Ana"));
        assert_eq!(v.workspace_members("t", "ws_a").await, first);
        assert_eq!(v.inner.asks.load(Ordering::SeqCst), 1);
        assert!(v.workspace_members("t", "ws_silent").await.is_empty());
        assert!(v.workspace_members("t", "ws_silent").await.is_empty());
        assert_eq!(v.inner.asks.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn an_email_is_one_plain_address() {
        assert_eq!(
            clean_email("  ana@insignia.id ").as_deref(),
            Some("ana@insignia.id")
        );
        for junk in [
            "",
            "ana",
            "@insignia.id",
            "ana@",
            "a b@c.id",
            "a@b@c",
            "a@b\n.id",
        ] {
            assert_eq!(clean_email(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn a_name_is_one_short_line() {
        assert_eq!(
            clean_name("  Insignia \n Tim  Data ").as_deref(),
            Some("Insignia Tim Data")
        );
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(&"x".repeat(200)).map(|n| n.len()), Some(80));
        assert!(is_path_id("ws_abc-1"));
        assert!(!is_path_id("../x"));
        assert!(!is_path_id(""));
    }
}
