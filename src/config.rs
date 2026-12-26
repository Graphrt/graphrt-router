//! Configuration from environment variables. Parsing takes a lookup function so tests do not
//! touch the process environment.

use std::net::SocketAddr;
use std::time::Duration;

use thiserror::Error;

use crate::provider::compat::Vendor;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{name} is not valid: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error(
        "no router token configured: set ROUTER_SERVICE_TOKENS or ROUTER_COLLAB_URL, or ROUTER_INSECURE_NO_AUTH=1 for local development"
    )]
    NoAuth,
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest request body, in bytes.
    pub max_body_bytes: usize,
    /// Most pictures one request may carry.
    pub max_images: usize,
    /// Largest picture, in bytes after base64 decoding. 5 MB is the limit of Anthropic.
    pub max_image_bytes: usize,
    /// `max_tokens` used when the client sends none.
    pub default_max_tokens: u64,
    /// Largest `max_tokens` a request may ask for.
    pub max_output_tokens: u64,
    /// Longest a stream may run, in seconds.
    pub max_stream_secs: u64,
    /// Seconds of silence after which a keepalive comment goes to the client.
    pub keepalive_secs: u64,
    /// A request whose hold is above this percent of the balance needs `x-graphrt-confirm`.
    /// 100 or more switches the check off.
    pub confirm_threshold_pct: u32,
    /// Make `x-graphrt-fit-output: balance` the default for every request: a hold the wallet
    /// cannot cover is asked again with a lower `max_tokens` (see `fit.rs`). The answer can then
    /// be cut short, so it is off unless the deployment chooses it; a client can always ask for it
    /// per request (`balance`) or refuse it (`none`).
    pub fit_output_default: bool,
    /// The smallest `max_tokens` worth fitting a request to. Under this the request is refused as
    /// before.
    pub min_fit_output_tokens: u64,
    /// Waits between the tries of a commit that billing could not take (down, 5xx, deploy).
    /// The commit goes on in the background with the same idempotency key; when the list is
    /// used up the hold is released. Empty = no background retry.
    pub commit_retry_delays: Vec<Duration>,
    /// Where an owner manages their API keys (`ROUTER_CONSOLE_URL`, for example
    /// `https://console.example.com`). Named in the message of a key limit refusal; left out
    /// when unset.
    pub console_url: Option<String>,
}

/// How an expensive request is confirmed (`confirm.rs`).
#[derive(Clone)]
pub struct ConfirmConfig {
    /// Key that signs confirm tokens. Set the same one on every router task. Without it a
    /// random key is made at start and tokens only work on that task.
    pub secret: Option<String>,
    /// How long a confirm token lives, in seconds.
    pub ttl_secs: u64,
    /// Refuse the bare `x-graphrt-confirm: true`; only a token from a 402 confirms.
    pub require_token: bool,
    /// How long one confirmation covers the later calls of the same run (`x-graphrt-run-id`),
    /// in seconds. 0 = every expensive call is confirmed on its own.
    pub run_ttl_secs: u64,
    /// What a run may use without being asked again, in percent of the balance at the confirmation.
    pub run_cap_pct: u32,
}

impl std::fmt::Debug for ConfirmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmConfig")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("ttl_secs", &self.ttl_secs)
            .field("require_token", &self.require_token)
            .field("run_ttl_secs", &self.run_ttl_secs)
            .field("run_cap_pct", &self.run_cap_pct)
            .finish()
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            // Room for a few base64 screenshots (a picture is 4/3 of its size in the body).
            max_body_bytes: 8 * 1024 * 1024,
            max_images: 10,
            max_image_bytes: 5 * 1024 * 1024,
            default_max_tokens: 4096,
            max_output_tokens: 32_000,
            max_stream_secs: 600,
            keepalive_secs: 15,
            confirm_threshold_pct: 25,
            fit_output_default: false,
            min_fit_output_tokens: 1_024,
            commit_retry_delays: [2, 5, 15, 30, 60, 120].map(Duration::from_secs).to_vec(),
            console_url: None,
        }
    }
}

/// A static bearer token of a service (a Studio server, an operator script).
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceToken {
    pub token: String,
    /// `Some(ws_id)`: the token may only use the wallet of this team.
    pub team: Option<String>,
}

impl std::fmt::Debug for ServiceToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceToken")
            .field("team", &self.team)
            .finish_non_exhaustive()
    }
}

impl ServiceToken {
    pub fn open(token: &str) -> Self {
        Self {
            token: token.to_owned(),
            team: None,
        }
    }

    pub fn for_team(team: &str, token: &str) -> Self {
        Self {
            token: token.to_owned(),
            team: Some(team.to_owned()),
        }
    }

    /// One entry of `ROUTER_SERVICE_TOKENS`: `<token>` or `team:<ws_id>=<token>`. An entry that
    /// starts with `team:` must be well formed; it is never taken for an unlabeled token,
    /// which would widen it to every wallet.
    fn parse(entry: &str) -> Result<Self, ConfigError> {
        let Some(rest) = entry.strip_prefix("team:") else {
            return Ok(Self::open(entry));
        };
        let bad = |reason: &str| ConfigError::Invalid {
            name: "ROUTER_SERVICE_TOKENS",
            reason: reason.into(),
        };
        let (team, token) = rest
            .split_once('=')
            .ok_or_else(|| bad("a team entry must look like team:<ws_id>=<token>"))?;
        let (team, token) = (team.trim(), token.trim());
        if team.is_empty() || team.len() > 128 || !team.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(bad(
                "a team entry needs a team id of printable ascii, at most 128 characters",
            ));
        }
        if token.is_empty() {
            return Err(bad("a team entry needs a token after the ="));
        }
        Ok(Self::for_team(team, token))
    }
}

#[derive(Clone)]
pub struct Config {
    pub bind: SocketAddr,
    /// After SIGTERM, how long in-flight requests get to finish before the process exits
    /// (`ROUTER_DRAIN_SECS`). Keep it under the container's stop timeout.
    pub drain_secs: u64,
    /// Static service tokens. An unlabeled one is a full access bearer token; one labeled
    /// `team:<ws_id>=<token>` may only spend that team's wallet.
    pub service_tokens: Vec<ServiceToken>,
    pub insecure_no_auth: bool,
    pub anthropic_base_url: String,
    pub anthropic_api_key: Option<String>,
    /// `anthropic-workspace-id` for calls made with the router's own key (a key not tied to a workspace needs it).
    pub anthropic_workspace_id: Option<String>,
    /// Add prompt cache breakpoints (tools and system prompt) to Anthropic calls whose request has
    /// none (`ROUTER_ANTHROPIC_AUTO_CACHE`, on unless set to 0, false or no).
    pub anthropic_auto_cache: bool,
    /// Shortest prefix, in estimated tokens, that gets an automatic breakpoint
    /// (`ROUTER_ANTHROPIC_CACHE_MIN_TOKENS`).
    pub anthropic_cache_min_tokens: u64,
    pub openai_base_url: String,
    pub openai_api_key: Option<String>,
    /// Azure OpenAI resource address, for example `https://<resource>.cognitiveservices.azure.com`. Without it there is no `azure` provider.
    pub azure_openai_endpoint: Option<String>,
    pub azure_openai_api_key: Option<String>,
    pub azure_openai_api_version: String,
    pub gemini_base_url: String,
    pub gemini_api_key: Option<String>,
    /// Vertex AI (`VERTEX_PROJECT`). With it the router's own Gemini calls go to Vertex AI in
    /// that Google Cloud project, not to the Gemini API with `GEMINI_API_KEY`.
    pub vertex: Option<VertexEnv>,
    /// The OpenAI compatible vendors this router serves (`provider/compat.rs`), each with the
    /// router's own key when one is set. Without a key a vendor only works with the caller's key.
    pub compat: Vec<CompatEnv>,
    /// Amazon Bedrock (`BEDROCK_REGION`). Without it there is no `bedrock` provider.
    pub bedrock: Option<BedrockEnv>,
    pub enable_mock_provider: bool,
    /// Billing service. Without it the router runs with `NoopMeter`.
    pub billing: Option<BillingConfig>,
    pub limits: Limits,
    pub confirm: ConfirmConfig,
    pub routing: RoutingEnv,
    pub resilience: Resilience,
    pub collab: Option<CollabConfig>,
    pub rate: RateConfig,
    /// Header that carries the client address, set by the edge (`cf-connecting-ip`). Only set
    /// it when every request comes through an edge that overwrites it. Without it the peer
    /// address is used.
    pub client_ip_header: Option<String>,
    /// Browser origins allowed to call the API (`ROUTER_CORS_ORIGINS`, comma separated, exact
    /// `https://host` values). Empty: no CORS headers, as before.
    pub cors_origins: Vec<String>,
    /// The admin API for the operator's internal dashboard (`ROUTER_ADMIN_KEY`,
    /// `ROUTER_ADMIN_BIND`, `ROUTER_ADMIN_CLIENT`). `None`: no key, no listener.
    pub admin: Option<crate::admin::AdminConfig>,
    /// The wallets that may pay `/v1/messages` (Claude Code) with credit
    /// (`ROUTER_MESSAGES_CREDIT_ALLOW`, comma separated `acct:<account id>` and `team:<ws_id>`).
    /// Empty, the default: `/v1/messages` serves the caller's own Anthropic key only (BYOK).
    pub messages_credit_allow: Vec<CreditWallet>,
    /// Put the owner (and actor) in the log line of every request paid with the caller's own
    /// provider key, on every path, and the known owners in the summary of refused requests
    /// (`ROUTER_LOG_BYOK_OWNER`, off unless set to 1, true or yes). Off, a line paid with the
    /// caller's own key names its owner only where it did before. Turn it on only once the
    /// privacy page says so.
    pub log_byok_owner: bool,
    /// API keys let past the per address limit (`ROUTER_IP_EXEMPT_KEYS`, comma separated key ids
    /// from billing). Only a key of a team, with a spending limit, while billing still knows it;
    /// its team's limit still applies. Empty, the default: every key is limited by address.
    pub ip_exempt_keys: Vec<String>,
}

/// A wallet allowed to pay `/v1/messages` with credit (`ROUTER_MESSAGES_CREDIT_ALLOW`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditWallet {
    /// `acct:<account id>`: the personal wallet of that account.
    Account(String),
    /// `team:<ws_id>`: the wallet of that team.
    Team(String),
}

impl CreditWallet {
    /// `acct:<id>` or `team:<ws_id>`. Anything else is refused at start, never read loosely.
    pub fn parse(entry: &str) -> Result<Self, ConfigError> {
        let bad = |reason: &str| ConfigError::Invalid {
            name: "ROUTER_MESSAGES_CREDIT_ALLOW",
            reason: reason.to_owned(),
        };
        let (kind, id) = entry
            .split_once(':')
            .ok_or_else(|| bad("each entry is acct:<account id> or team:<ws_id>"))?;
        let id = id.trim();
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(bad("an id is printable ascii of at most 128 characters"));
        }
        match kind.trim() {
            "acct" => Ok(Self::Account(id.to_owned())),
            "team" => Ok(Self::Team(id.to_owned())),
            _ => Err(bad("each entry is acct:<account id> or team:<ws_id>")),
        }
    }
}

/// Vertex AI as the environment describes it.
#[derive(Debug, Clone)]
pub struct VertexEnv {
    /// The Google Cloud project that is called and billed (`VERTEX_PROJECT`).
    pub project: String,
    /// `global` (the default) or a region such as `asia-southeast1` (`VERTEX_LOCATION`).
    pub location: String,
    /// Another address than Google's (`VERTEX_BASE_URL`), for a test server.
    pub base_url: Option<String>,
    pub auth: VertexAuth,
}

/// How the router signs in to Google Cloud.
#[derive(Clone)]
pub enum VertexAuth {
    /// A token given as it is (`VERTEX_ACCESS_TOKEN`). It lasts an hour: for a local run.
    Token(String),
    /// Workload identity federation from AWS: the ECS task role is the proof, no key is stored.
    Aws {
        /// The pool provider (`VERTEX_WIF_AUDIENCE`).
        audience: String,
        /// The service account whose token is used (`VERTEX_SERVICE_ACCOUNT`).
        service_account: Option<String>,
        /// The AWS region whose STS is named in the proof (`AWS_REGION`, which ECS sets).
        region: String,
        /// `None` outside an ECS task: Gemini is then listed and passed over.
        task_role: Option<crate::provider::aws::TaskRole>,
    },
}

impl std::fmt::Debug for VertexAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Token(_) => f.write_str("Token(<redacted>)"),
            Self::Aws {
                audience,
                service_account,
                region,
                task_role,
            } => f
                .debug_struct("Aws")
                .field("audience", audience)
                .field("service_account", service_account)
                .field("region", region)
                .field("task_role", &task_role.is_some())
                .finish(),
        }
    }
}

fn vertex(get: &impl Fn(&str) -> Option<String>) -> Result<Option<VertexEnv>, ConfigError> {
    let set = |name: &str| {
        get(name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let Some(project) = set("VERTEX_PROJECT") else {
        return Ok(None);
    };
    // Both become part of an address.
    let plain = |v: &str| {
        v.len() <= 64
            && v.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !plain(&project) {
        return Err(ConfigError::Invalid {
            name: "VERTEX_PROJECT",
            reason: "expected a Google Cloud project id such as my-project".into(),
        });
    }
    let location = set("VERTEX_LOCATION").unwrap_or_else(|| "global".into());
    if !plain(&location) {
        return Err(ConfigError::Invalid {
            name: "VERTEX_LOCATION",
            reason: "expected global or a region such as asia-southeast1".into(),
        });
    }
    let auth = if let Some(token) = set("VERTEX_ACCESS_TOKEN") {
        VertexAuth::Token(token)
    } else if let Some(audience) = set("VERTEX_WIF_AUDIENCE") {
        if !audience.starts_with("//iam.googleapis.com/") {
            return Err(ConfigError::Invalid {
                name: "VERTEX_WIF_AUDIENCE",
                reason: "expected //iam.googleapis.com/projects/<number>/locations/global/workloadIdentityPools/<pool>/providers/<provider>".into(),
            });
        }
        let service_account = set("VERTEX_SERVICE_ACCOUNT");
        // It becomes part of an address too.
        let ok = service_account.as_deref().is_none_or(|a| {
            a.len() <= 128
                && a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'@'))
        });
        if !ok {
            return Err(ConfigError::Invalid {
                name: "VERTEX_SERVICE_ACCOUNT",
                reason: "expected the email of a service account".into(),
            });
        }
        let region = set("AWS_REGION")
            .or_else(|| set("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into());
        if !plain(&region) {
            return Err(ConfigError::Invalid {
                name: "AWS_REGION",
                reason: "expected a region such as ap-southeast-1".into(),
            });
        }
        VertexAuth::Aws {
            audience,
            service_account,
            region,
            task_role: crate::provider::aws::TaskRole::from_lookup(get),
        }
    } else {
        return Err(ConfigError::Invalid {
            name: "VERTEX_PROJECT",
            reason: "Vertex AI needs a way to sign in: set VERTEX_WIF_AUDIENCE (on AWS) or VERTEX_ACCESS_TOKEN (a local run)".into(),
        });
    };
    Ok(Some(VertexEnv {
        project,
        location,
        base_url: set("VERTEX_BASE_URL"),
        auth,
    }))
}

/// Amazon Bedrock as the environment describes it. The calls are signed as the task role
/// (the container credentials ECS serves); there is no variable for an access key.
#[derive(Debug, Clone)]
pub struct BedrockEnv {
    /// The region whose `bedrock-runtime` is called, for example `ap-southeast-3`. Models are
    /// asked for in this region only (in-region, on demand).
    pub region: String,
    /// Another address than `https://bedrock-runtime.<region>.amazonaws.com` (`BEDROCK_BASE_URL`).
    pub base_url: Option<String>,
    /// Where the task role's credentials are read. `None` outside an ECS task: the provider is
    /// then listed and skipped.
    pub task_role: Option<crate::provider::aws::TaskRole>,
}

fn bedrock(get: &impl Fn(&str) -> Option<String>) -> Result<Option<BedrockEnv>, ConfigError> {
    let Some(region) = get("BEDROCK_REGION")
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
    else {
        return Ok(None);
    };
    // It becomes part of a host name and of the signature.
    let ok = region.len() <= 32
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !ok {
        return Err(ConfigError::Invalid {
            name: "BEDROCK_REGION",
            reason: "expected a region such as ap-southeast-3".into(),
        });
    }
    Ok(Some(BedrockEnv {
        region,
        base_url: get("BEDROCK_BASE_URL").filter(|u| !u.trim().is_empty()),
        task_role: crate::provider::aws::TaskRole::from_lookup(get),
    }))
}

/// One OpenAI compatible vendor as the environment describes it.
#[derive(Clone)]
pub struct CompatEnv {
    pub vendor: &'static Vendor,
    /// Another address than the vendor's own (`<VENDOR>_BASE_URL`).
    pub base_url: Option<String>,
    /// The router's own key (`<VENDOR>_API_KEY`).
    pub api_key: Option<String>,
}

/// The vendors of `provider/compat.rs`, minus the ones `ROUTER_DISABLE_PROVIDERS` names (comma
/// separated provider ids). A disabled vendor is not served at all, not even with a caller's key.
fn compat_vendors(get: &impl Fn(&str) -> Option<String>) -> Result<Vec<CompatEnv>, ConfigError> {
    let disabled: Vec<String> = get("ROUTER_DISABLE_PROVIDERS")
        .unwrap_or_default()
        .split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(unknown) = disabled
        .iter()
        .find(|id| crate::provider::compat::vendor(id).is_none())
    {
        return Err(ConfigError::Invalid {
            name: "ROUTER_DISABLE_PROVIDERS",
            reason: format!("{unknown} is not one of deepseek, qwen, moonshot, zhipu, minimax"),
        });
    }
    let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    Ok(crate::provider::compat::VENDORS
        .iter()
        .filter(|v| !disabled.iter().any(|d| d == v.id))
        .map(|vendor| CompatEnv {
            vendor,
            base_url: set(vendor.base_url_env),
            api_key: set(vendor.key_env),
        })
        .collect())
}

/// When a provider is given up on, and what happens next.
#[derive(Debug, Clone, Copy)]
pub struct Resilience {
    /// Failures in a row (inside `breaker_window_secs`) that pause a provider.
    pub breaker_failures: u32,
    pub breaker_window_secs: u64,
    /// How long a paused provider is left alone before one request probes it.
    pub breaker_open_secs: u64,
    /// Wait before the one retry on the same provider after a 429 or 5xx.
    pub retry_delay_ms: u64,
    /// A stream with no first token by then goes to the next provider.
    pub first_token_timeout_secs: u64,
    /// One normal (not streamed) provider call gets this long before it counts as failed.
    pub attempt_timeout_secs: u64,
    /// A model that missed its first token (or its time) is left alone for the same conversation
    /// this long, and the backup is used at once. 0 turns it off.
    pub skip_slow_model_secs: u64,
}

/// Where the routing configuration comes from and how the hosted scorer (Jev) is reached.
#[derive(Clone)]
pub struct RoutingEnv {
    /// A JSON file with tiers, models and prices, read again while running. Without it the
    /// configuration that ships with the router is used.
    pub config_path: Option<std::path::PathBuf>,
    /// How often the file is checked. 0 turns reloading off.
    pub reload_secs: u64,
    /// Jev. Without a key the rule scorer does all the scoring.
    pub jev: Option<JevEnv>,
}

#[derive(Clone)]
pub struct JevEnv {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    /// Time Jev gets before the rules answer instead.
    pub timeout_ms: u64,
    /// Characters of the last user message sent to Jev. 0 sends none.
    pub excerpt_chars: usize,
}

/// Collab, which confirms account tokens (`GET /v1/me`). Without it only service tokens work.
#[derive(Debug, Clone)]
pub struct CollabConfig {
    pub url: String,
    pub timeout_ms: u64,
    /// How long a confirmed token is remembered (never past its own expiry).
    pub cache_secs: u64,
    /// Longest token lifetime accepted; a longer one is refused even if collab accepts it.
    pub max_token_secs: u64,
}

/// Token bucket sizes, per minute and burst. 0 per minute switches that limit off.
#[derive(Debug, Clone, Copy)]
pub struct RateConfig {
    /// Per account, and per user named by a service caller.
    pub account_per_min: u64,
    pub account_burst: u64,
    /// Per team named by a service caller (a team is many people, so more).
    pub team_per_min: u64,
    pub team_burst: u64,
    /// Per client address, before any token is looked at.
    pub ip_per_min: u64,
    pub ip_burst: u64,
}

impl Default for RateConfig {
    fn default() -> Self {
        Self {
            account_per_min: 120,
            account_burst: 30,
            team_per_min: 600,
            team_burst: 100,
            ip_per_min: 300,
            ip_burst: 60,
        }
    }
}

#[derive(Clone)]
pub struct BillingConfig {
    pub url: String,
    pub service_token: String,
    pub hold_ttl_secs: i64,
    /// How often the platform keys are read from billing (`ROUTER_PLATFORM_KEYS_REFRESH_SECS`,
    /// default 60). 0 turns platform keys off: every provider uses its environment key.
    pub platform_keys_refresh_secs: u64,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("bind", &self.bind)
            .field("service_tokens", &self.service_tokens.len())
            .field("insecure_no_auth", &self.insecure_no_auth)
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("anthropic_api_key", &self.anthropic_api_key.is_some())
            .field("openai_base_url", &self.openai_base_url)
            .field("openai_api_key", &self.openai_api_key.is_some())
            .field("gemini_base_url", &self.gemini_base_url)
            .field("gemini_api_key", &self.gemini_api_key.is_some())
            .field("vertex", &self.vertex)
            .field(
                "compat",
                &self
                    .compat
                    .iter()
                    .map(|c| (c.vendor.id, c.api_key.is_some()))
                    .collect::<Vec<_>>(),
            )
            .field("bedrock", &self.bedrock)
            .field("resilience", &self.resilience)
            .field("enable_mock_provider", &self.enable_mock_provider)
            .field("billing_url", &self.billing.as_ref().map(|b| &b.url))
            .field("limits", &self.limits)
            .field("confirm", &self.confirm)
            .field("routing_config", &self.routing.config_path)
            .field("collab", &self.collab)
            .field("rate", &self.rate)
            .field("jev", &self.routing.jev.as_ref().map(|j| &j.base_url))
            .field("admin", &self.admin)
            .field("messages_credit_allow", &self.messages_credit_allow.len())
            .field("log_byok_owner", &self.log_byok_owner)
            .finish()
    }
}

fn flag(v: Option<String>) -> bool {
    matches!(v.as_deref(), Some("1" | "true" | "yes"))
}

/// A comma separated list of milliseconds. An empty value is an empty list.
fn delays_ms(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: Vec<Duration>,
) -> Result<Vec<Duration>, ConfigError> {
    let Some(raw) = get(name) else {
        return Ok(default);
    };
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<u64>()
                .map(Duration::from_millis)
                .map_err(|_| ConfigError::Invalid {
                    name,
                    reason: "expected milliseconds separated by commas".into(),
                })
        })
        .collect()
}

fn number<T: std::str::FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    match get(name) {
        None => Ok(default),
        Some(v) => v.trim().parse().map_err(|_| ConfigError::Invalid {
            name,
            reason: "expected a number".into(),
        }),
    }
}

impl Config {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let bind = get("ROUTER_BIND").unwrap_or_else(|| "127.0.0.1:8080".into());
        let bind = bind.parse().map_err(|_| ConfigError::Invalid {
            name: "ROUTER_BIND",
            reason: "expected host:port".into(),
        })?;
        let service_tokens = get("ROUTER_SERVICE_TOKENS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(ServiceToken::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let insecure_no_auth = flag(get("ROUTER_INSECURE_NO_AUTH"));
        let collab = match get("ROUTER_COLLAB_URL").filter(|u| !u.trim().is_empty()) {
            None => None,
            Some(url) => Some(CollabConfig {
                url,
                timeout_ms: number(&get, "ROUTER_COLLAB_TIMEOUT_MS", 2_000_u64)?,
                cache_secs: number(&get, "ROUTER_COLLAB_CACHE_SECS", 60_u64)?,
                max_token_secs: number(&get, "ROUTER_COLLAB_MAX_TOKEN_SECS", 900_u64)?,
            }),
        };
        if service_tokens.is_empty() && collab.is_none() && !insecure_no_auth {
            return Err(ConfigError::NoAuth);
        }
        let dr = RateConfig::default();
        let rate = RateConfig {
            account_per_min: number(&get, "ROUTER_RATE_PER_MIN", dr.account_per_min)?,
            account_burst: number(&get, "ROUTER_RATE_BURST", dr.account_burst)?,
            team_per_min: number(&get, "ROUTER_TEAM_RATE_PER_MIN", dr.team_per_min)?,
            team_burst: number(&get, "ROUTER_TEAM_RATE_BURST", dr.team_burst)?,
            ip_per_min: number(&get, "ROUTER_IP_RATE_PER_MIN", dr.ip_per_min)?,
            ip_burst: number(&get, "ROUTER_IP_RATE_BURST", dr.ip_burst)?,
        };
        let d = Limits::default();
        let limits = Limits {
            max_body_bytes: number(&get, "ROUTER_MAX_BODY_BYTES", d.max_body_bytes)?,
            max_images: number(&get, "ROUTER_MAX_IMAGES", d.max_images)?,
            max_image_bytes: number(&get, "ROUTER_MAX_IMAGE_BYTES", d.max_image_bytes)?,
            default_max_tokens: number(&get, "ROUTER_DEFAULT_MAX_TOKENS", d.default_max_tokens)?,
            max_output_tokens: number(&get, "ROUTER_MAX_OUTPUT_TOKENS", d.max_output_tokens)?,
            max_stream_secs: number(&get, "ROUTER_MAX_STREAM_SECS", d.max_stream_secs)?,
            keepalive_secs: number(&get, "ROUTER_KEEPALIVE_SECS", d.keepalive_secs)?,
            confirm_threshold_pct: number(
                &get,
                "ROUTER_CONFIRM_THRESHOLD_PCT",
                d.confirm_threshold_pct,
            )?,
            fit_output_default: flag(get("ROUTER_FIT_OUTPUT_DEFAULT")),
            min_fit_output_tokens: number(
                &get,
                "ROUTER_FIT_OUTPUT_MIN_TOKENS",
                d.min_fit_output_tokens,
            )?,
            commit_retry_delays: delays_ms(
                &get,
                "ROUTER_COMMIT_RETRY_DELAYS_MS",
                d.commit_retry_delays,
            )?,
            console_url: get("ROUTER_CONSOLE_URL")
                .map(|v| v.trim().trim_end_matches('/').to_owned())
                .filter(|v| v.starts_with("https://") || v.starts_with("http://")),
        };
        let confirm = ConfirmConfig {
            secret: get("ROUTER_CONFIRM_SECRET").filter(|v| !v.trim().is_empty()),
            ttl_secs: number(&get, "ROUTER_CONFIRM_TTL_SECS", 120_u64)?,
            require_token: flag(get("ROUTER_CONFIRM_REQUIRE_TOKEN")),
            run_ttl_secs: number(&get, "ROUTER_CONFIRM_RUN_TTL_SECS", 1_800_u64)?,
            run_cap_pct: number(&get, "ROUTER_CONFIRM_RUN_CAP_PCT", 50_u32)?,
        };
        if confirm.run_cap_pct > 100 {
            return Err(ConfigError::Invalid {
                name: "ROUTER_CONFIRM_RUN_CAP_PCT",
                reason: "must be between 0 and 100".into(),
            });
        }
        if confirm.secret.as_deref().is_some_and(|s| s.len() < 16) {
            return Err(ConfigError::Invalid {
                name: "ROUTER_CONFIRM_SECRET",
                reason: "must be at least 16 characters".into(),
            });
        }
        if limits.keepalive_secs == 0 {
            return Err(ConfigError::Invalid {
                name: "ROUTER_KEEPALIVE_SECS",
                reason: "must be at least 1".into(),
            });
        }
        let billing = match get("BILLING_URL").filter(|u| !u.trim().is_empty()) {
            None => None,
            Some(url) => {
                // A comma separated list presents its first token: while a token is rotated the
                // parameter reads "new,old" (billing accepts both, the router uses the first).
                let service_token = get("BILLING_SERVICE_TOKEN")
                    .and_then(|list| {
                        list.split(',')
                            .map(str::trim)
                            .find(|t| !t.is_empty())
                            .map(str::to_owned)
                    })
                    .ok_or(ConfigError::Invalid {
                        name: "BILLING_SERVICE_TOKEN",
                        reason: "required when BILLING_URL is set".into(),
                    })?;
                let hold_ttl_secs = number(&get, "ROUTER_HOLD_TTL_SECS", 900_i64)?;
                if hold_ttl_secs <= i64::try_from(limits.max_stream_secs).unwrap_or(i64::MAX) {
                    return Err(ConfigError::Invalid {
                        name: "ROUTER_HOLD_TTL_SECS",
                        reason: "must be longer than ROUTER_MAX_STREAM_SECS".into(),
                    });
                }
                let platform_keys_refresh_secs =
                    number(&get, "ROUTER_PLATFORM_KEYS_REFRESH_SECS", 60_u64)?;
                if platform_keys_refresh_secs != 0 && platform_keys_refresh_secs < 5 {
                    return Err(ConfigError::Invalid {
                        name: "ROUTER_PLATFORM_KEYS_REFRESH_SECS",
                        reason: "must be 0 (off) or at least 5".into(),
                    });
                }
                Some(BillingConfig {
                    url,
                    service_token,
                    hold_ttl_secs,
                    platform_keys_refresh_secs,
                })
            }
        };
        let jev = match get("JEV_API_KEY").filter(|k| !k.trim().is_empty()) {
            None => None,
            Some(api_key) => {
                let timeout_ms = number(&get, "ROUTER_JEV_TIMEOUT_MS", 400_u64)?;
                if timeout_ms == 0 {
                    return Err(ConfigError::Invalid {
                        name: "ROUTER_JEV_TIMEOUT_MS",
                        reason: "must be at least 1".into(),
                    });
                }
                Some(JevEnv {
                    api_key,
                    base_url: get("JEV_BASE_URL")
                        .filter(|u| !u.trim().is_empty())
                        .unwrap_or_else(|| "https://api.typesafe.ai".into()),
                    model: get("JEV_MODEL")
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "jev-latest".into()),
                    timeout_ms,
                    excerpt_chars: number(&get, "ROUTER_JEV_EXCERPT_CHARS", 2_000_usize)?,
                })
            }
        };
        let routing = RoutingEnv {
            config_path: get("ROUTER_ROUTING_CONFIG")
                .filter(|p| !p.trim().is_empty())
                .map(std::path::PathBuf::from),
            reload_secs: number(&get, "ROUTER_ROUTING_RELOAD_SECS", 30_u64)?,
            jev,
        };
        let resilience = Resilience {
            breaker_failures: number(&get, "ROUTER_BREAKER_FAILURES", 5_u32)?,
            breaker_window_secs: number(&get, "ROUTER_BREAKER_WINDOW_SECS", 30_u64)?,
            breaker_open_secs: number(&get, "ROUTER_BREAKER_OPEN_SECS", 20_u64)?,
            retry_delay_ms: number(&get, "ROUTER_FALLBACK_RETRY_MS", 150_u64)?,
            first_token_timeout_secs: number(&get, "ROUTER_FIRST_TOKEN_TIMEOUT_SECS", 30_u64)?,
            attempt_timeout_secs: number(&get, "ROUTER_ATTEMPT_TIMEOUT_SECS", 120_u64)?,
            skip_slow_model_secs: number(&get, "ROUTER_SKIP_SLOW_MODEL_SECS", 300_u64)?,
        };
        for (name, v) in [
            (
                "ROUTER_BREAKER_FAILURES",
                u64::from(resilience.breaker_failures),
            ),
            ("ROUTER_BREAKER_WINDOW_SECS", resilience.breaker_window_secs),
            ("ROUTER_BREAKER_OPEN_SECS", resilience.breaker_open_secs),
            (
                "ROUTER_ATTEMPT_TIMEOUT_SECS",
                resilience.attempt_timeout_secs,
            ),
            (
                "ROUTER_FIRST_TOKEN_TIMEOUT_SECS",
                resilience.first_token_timeout_secs,
            ),
        ] {
            if v == 0 {
                return Err(ConfigError::Invalid {
                    name,
                    reason: "must be at least 1".into(),
                });
            }
        }
        Ok(Self {
            bind,
            drain_secs: number(&get, "ROUTER_DRAIN_SECS", 100_u64)?,
            service_tokens,
            insecure_no_auth,
            anthropic_base_url: get("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| "https://api.anthropic.com".into()),
            anthropic_api_key: get("ANTHROPIC_API_KEY").filter(|k| !k.trim().is_empty()),
            anthropic_workspace_id: get("ANTHROPIC_WORKSPACE_ID").filter(|k| !k.trim().is_empty()),
            anthropic_auto_cache: !matches!(
                get("ROUTER_ANTHROPIC_AUTO_CACHE").as_deref(),
                Some("0" | "false" | "no")
            ),
            anthropic_cache_min_tokens: number(
                &get,
                "ROUTER_ANTHROPIC_CACHE_MIN_TOKENS",
                crate::provider::anthropic::DEFAULT_CACHE_MIN_TOKENS,
            )?,
            openai_base_url: get("OPENAI_BASE_URL")
                .unwrap_or_else(|| "https://api.openai.com".into()),
            openai_api_key: get("OPENAI_API_KEY").filter(|k| !k.trim().is_empty()),
            azure_openai_endpoint: get("AZURE_OPENAI_ENDPOINT").filter(|v| !v.trim().is_empty()),
            azure_openai_api_key: get("AZURE_OPENAI_API_KEY").filter(|k| !k.trim().is_empty()),
            azure_openai_api_version: get("AZURE_OPENAI_API_VERSION")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "2025-04-01-preview".into()),
            gemini_base_url: get("GEMINI_BASE_URL")
                .unwrap_or_else(|| "https://generativelanguage.googleapis.com".into()),
            gemini_api_key: get("GEMINI_API_KEY").filter(|k| !k.trim().is_empty()),
            vertex: vertex(&get)?,
            compat: compat_vendors(&get)?,
            bedrock: bedrock(&get)?,
            enable_mock_provider: flag(get("ROUTER_ENABLE_MOCK")),
            billing,
            limits,
            confirm,
            routing,
            resilience,
            collab,
            rate,
            client_ip_header: get("ROUTER_CLIENT_IP_HEADER")
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty()),
            cors_origins: get("ROUTER_CORS_ORIGINS")
                .map(|v| {
                    v.split(',')
                        .map(|o| o.trim().trim_end_matches('/').to_owned())
                        .filter(|o| !o.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            admin: crate::admin::AdminConfig::from_lookup(&get, bind)?,
            messages_credit_allow: get("ROUTER_MESSAGES_CREDIT_ALLOW")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(CreditWallet::parse)
                .collect::<Result<Vec<_>, _>>()?,
            log_byok_owner: flag(get("ROUTER_LOG_BYOK_OWNER")),
            ip_exempt_keys: ip_exempt_keys(get("ROUTER_IP_EXEMPT_KEYS").as_deref())?,
        })
    }
}

/// `ROUTER_IP_EXEMPT_KEYS`: key ids (UUIDs, as billing gives them), comma separated. Anything
/// else stops the start, so a mistyped id is seen at once instead of quietly exempting nobody.
fn ip_exempt_keys(raw: Option<&str>) -> Result<Vec<String>, ConfigError> {
    let mut out = Vec::new();
    for part in raw.unwrap_or_default().split(',').map(str::trim) {
        if part.is_empty() {
            continue;
        }
        let id = uuid::Uuid::parse_str(part).map_err(|_| ConfigError::Invalid {
            name: "ROUTER_IP_EXEMPT_KEYS",
            reason: "every entry must be an API key id (a UUID)".into(),
        })?;
        out.push(id.hyphenated().to_string());
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn ip_exempt_keys_are_key_ids_and_empty_by_default() {
        let c = Config::from_lookup(lookup(&[("ROUTER_SERVICE_TOKENS", "t")])).expect("parses");
        assert!(c.ip_exempt_keys.is_empty());
        let c = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "t"),
            ("ROUTER_IP_EXEMPT_KEYS", ""),
        ]))
        .expect("parses");
        assert!(c.ip_exempt_keys.is_empty());
        let c = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "t"),
            (
                "ROUTER_IP_EXEMPT_KEYS",
                " 6F1C2B0E-8A3D-4C55-9E21-0B7A1D2C3E4F , ,",
            ),
        ]))
        .expect("parses");
        assert_eq!(
            c.ip_exempt_keys,
            vec!["6f1c2b0e-8a3d-4c55-9e21-0b7a1d2c3e4f".to_owned()]
        );
        for bad in ["grt_abc", "acct_1", "6f1c2b0e"] {
            let e = Config::from_lookup(lookup(&[
                ("ROUTER_SERVICE_TOKENS", "t"),
                ("ROUTER_IP_EXEMPT_KEYS", bad),
            ]));
            assert!(e.is_err(), "{bad}");
        }
    }
    #[test]
    fn the_owner_of_an_own_key_request_is_not_logged_unless_turned_on() {
        let base = [("ROUTER_SERVICE_TOKENS", "t")];
        let c = Config::from_lookup(lookup(&base)).expect("defaults parse");
        assert!(!c.log_byok_owner, "off by default");
        for on in ["1", "true", "yes"] {
            let c = Config::from_lookup(lookup(&[
                ("ROUTER_SERVICE_TOKENS", "t"),
                ("ROUTER_LOG_BYOK_OWNER", on),
            ]))
            .expect("parses");
            assert!(c.log_byok_owner, "{on}");
        }
        let c = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "t"),
            ("ROUTER_LOG_BYOK_OWNER", "0"),
        ]))
        .expect("parses");
        assert!(!c.log_byok_owner);
    }

    #[test]
    fn credit_on_messages_is_for_the_listed_wallets_only() {
        let base = [("ROUTER_SERVICE_TOKENS", "t")];
        let c = Config::from_lookup(lookup(&base)).expect("defaults parse");
        assert!(c.messages_credit_allow.is_empty(), "nobody by default");
        let c = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "t"),
            (
                "ROUTER_MESSAGES_CREDIT_ALLOW",
                " acct:acct_1 , team:ws_core ,",
            ),
        ]))
        .expect("entries parse");
        assert_eq!(
            c.messages_credit_allow,
            vec![
                CreditWallet::Account("acct_1".into()),
                CreditWallet::Team("ws_core".into())
            ]
        );
        for bad in ["acct_1", "user:acct_1", "team:", "acct:a b"] {
            assert!(
                matches!(
                    Config::from_lookup(lookup(&[
                        ("ROUTER_SERVICE_TOKENS", "t"),
                        ("ROUTER_MESSAGES_CREDIT_ALLOW", bad),
                    ])),
                    Err(ConfigError::Invalid {
                        name: "ROUTER_MESSAGES_CREDIT_ALLOW",
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn collab_alone_is_enough_for_auth_and_rates_are_read() {
        let c = Config::from_lookup(lookup(&[
            ("ROUTER_COLLAB_URL", "https://collab.example"),
            ("ROUTER_RATE_PER_MIN", "30"),
            ("ROUTER_CLIENT_IP_HEADER", " CF-Connecting-IP "),
        ]))
        .expect("collab is an auth method");
        assert_eq!(c.collab.as_ref().map(|c| c.max_token_secs), Some(900));
        assert_eq!(c.rate.account_per_min, 30);
        assert_eq!(c.rate.ip_per_min, 300);
        assert_eq!(c.client_ip_header.as_deref(), Some("cf-connecting-ip"));
        assert!(c.cors_origins.is_empty());
        assert!(matches!(
            Config::from_lookup(lookup(&[
                ("ROUTER_COLLAB_URL", "https://c"),
                ("ROUTER_RATE_PER_MIN", "many")
            ])),
            Err(ConfigError::Invalid {
                name: "ROUTER_RATE_PER_MIN",
                ..
            })
        ));
    }

    #[test]
    fn needs_a_token_unless_insecure_mode_is_explicit() {
        assert!(matches!(
            Config::from_lookup(lookup(&[])),
            Err(ConfigError::NoAuth)
        ));
        assert!(Config::from_lookup(lookup(&[("ROUTER_INSECURE_NO_AUTH", "1")])).is_ok());
    }

    #[test]
    fn reads_tokens_and_limits() {
        let cfg = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", " a , b,,"),
            ("ROUTER_DEFAULT_MAX_TOKENS", "100"),
        ]))
        .expect("config parses");
        assert_eq!(
            cfg.service_tokens,
            vec![ServiceToken::open("a"), ServiceToken::open("b")]
        );
        assert_eq!(cfg.limits.default_max_tokens, 100);
    }

    #[test]
    fn a_team_entry_binds_the_token_and_a_broken_one_is_refused_not_widened() {
        let cfg = Config::from_lookup(lookup(&[(
            "ROUTER_SERVICE_TOKENS",
            "old, team:ws_core=s3cr=et ,team:ws_b=t2",
        )]))
        .expect("config parses");
        assert_eq!(
            cfg.service_tokens,
            vec![
                ServiceToken::open("old"),
                ServiceToken::for_team("ws_core", "s3cr=et"),
                ServiceToken::for_team("ws_b", "t2"),
            ]
        );
        for bad in ["team:ws_a", "team:=tok", "team:ws_a=", "team:", "team: =x"] {
            assert!(
                matches!(
                    Config::from_lookup(lookup(&[("ROUTER_SERVICE_TOKENS", bad)])),
                    Err(ConfigError::Invalid {
                        name: "ROUTER_SERVICE_TOKENS",
                        ..
                    })
                ),
                "{bad}"
            );
        }
        // The token is never printed.
        let shown = format!("{:?}", cfg.service_tokens);
        assert!(!shown.contains("s3cr"), "{shown}");
    }

    #[test]
    fn platform_keys_are_read_every_minute_unless_turned_off() {
        let base = [
            ("ROUTER_SERVICE_TOKENS", "a"),
            ("BILLING_URL", "http://b"),
            ("BILLING_SERVICE_TOKEN", "svc"),
        ];
        let every = |extra: Option<&'static str>| {
            let mut env = base.to_vec();
            if let Some(v) = extra {
                env.push(("ROUTER_PLATFORM_KEYS_REFRESH_SECS", v));
            }
            Config::from_lookup(lookup(&env))
                .map(|c| c.billing.map(|b| b.platform_keys_refresh_secs))
        };
        assert_eq!(every(None).expect("parses"), Some(60));
        assert_eq!(every(Some("0")).expect("parses"), Some(0));
        assert_eq!(every(Some("300")).expect("parses"), Some(300));
        assert!(matches!(
            every(Some("3")),
            Err(ConfigError::Invalid {
                name: "ROUTER_PLATFORM_KEYS_REFRESH_SECS",
                ..
            })
        ));
    }

    #[test]
    fn billing_needs_its_token_and_a_ttl_longer_than_streams() {
        let base = [("ROUTER_SERVICE_TOKENS", "a"), ("BILLING_URL", "http://b")];
        assert!(matches!(
            Config::from_lookup(lookup(&base)),
            Err(ConfigError::Invalid {
                name: "BILLING_SERVICE_TOKEN",
                ..
            })
        ));
        let mut ok = base.to_vec();
        ok.push(("BILLING_SERVICE_TOKEN", "svc"));
        let cfg = Config::from_lookup(lookup(&ok)).expect("config parses");
        assert_eq!(cfg.billing.as_ref().map(|b| b.hold_ttl_secs), Some(900));
        assert!(!format!("{cfg:?}").contains("svc"));
        // A rotation list presents its first token.
        let mut rotating = base.to_vec();
        rotating.push(("BILLING_SERVICE_TOKEN", " new-tok , old-tok"));
        let cfg = Config::from_lookup(lookup(&rotating)).expect("config parses");
        assert_eq!(
            cfg.billing.as_ref().map(|b| b.service_token.as_str()),
            Some("new-tok")
        );
        let mut short = ok.clone();
        short.push(("ROUTER_HOLD_TTL_SECS", "600"));
        assert!(matches!(
            Config::from_lookup(lookup(&short)),
            Err(ConfigError::Invalid {
                name: "ROUTER_HOLD_TTL_SECS",
                ..
            })
        ));
        assert!(
            Config::from_lookup(lookup(&[("ROUTER_SERVICE_TOKENS", "a")]))
                .expect("config parses")
                .billing
                .is_none()
        );
    }

    #[test]
    fn rejects_bad_numbers() {
        let err = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "a"),
            ("ROUTER_MAX_STREAM_SECS", "soon"),
        ]));
        assert!(matches!(err, Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn debug_output_has_no_secrets() {
        let cfg = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "tok-secret"),
            ("ANTHROPIC_API_KEY", "sk-secret"),
            ("JEV_API_KEY", "jev-secret"),
            ("OPENAI_API_KEY", "oa-secret"),
            ("GEMINI_API_KEY", "gem-secret"),
            ("VERTEX_PROJECT", "my-project"),
            ("VERTEX_ACCESS_TOKEN", "ya29.vertex-secret"),
        ]))
        .expect("config parses");
        let text = format!("{cfg:?}");
        assert!(!text.contains("vertex-secret"), "{text}");
        assert!(
            !text.contains("tok-secret")
                && !text.contains("sk-secret")
                && !text.contains("jev-secret")
                && !text.contains("oa-secret")
                && !text.contains("gem-secret")
        );
    }

    #[test]
    fn vertex_is_off_without_a_project_and_needs_a_way_to_sign_in() {
        const AUDIENCE: &str = "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/aws";
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut vars = vec![("ROUTER_SERVICE_TOKENS", "a")];
            vars.extend_from_slice(extra);
            Config::from_lookup(lookup(&vars))
        };
        // Nothing of Vertex is read without a project: a stray audience changes nothing.
        let off = with(&[("VERTEX_WIF_AUDIENCE", AUDIENCE)]).expect("config parses");
        assert!(off.vertex.is_none());

        let on = with(&[
            ("VERTEX_PROJECT", "my-project"),
            ("VERTEX_WIF_AUDIENCE", AUDIENCE),
            (
                "VERTEX_SERVICE_ACCOUNT",
                "caller@my-project.iam.gserviceaccount.com",
            ),
            ("AWS_REGION", "ap-southeast-1"),
            (
                "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                "/v2/credentials/abc",
            ),
        ])
        .expect("config parses")
        .vertex
        .expect("vertex is on");
        assert_eq!(
            (on.project.as_str(), on.location.as_str()),
            ("my-project", "global")
        );
        match on.auth {
            VertexAuth::Aws {
                audience,
                service_account,
                region,
                task_role,
            } => {
                assert_eq!(audience, AUDIENCE);
                assert_eq!(
                    service_account.as_deref(),
                    Some("caller@my-project.iam.gserviceaccount.com")
                );
                assert_eq!(region, "ap-southeast-1");
                assert!(task_role.is_some());
            }
            VertexAuth::Token(_) => unreachable!("an audience means federation"),
        }

        let region = with(&[
            ("VERTEX_PROJECT", "my-project"),
            ("VERTEX_LOCATION", "asia-southeast1"),
            ("VERTEX_ACCESS_TOKEN", "ya29.x"),
        ])
        .expect("config parses")
        .vertex
        .expect("vertex is on");
        assert_eq!(region.location, "asia-southeast1");
        assert!(matches!(region.auth, VertexAuth::Token(_)));

        for bad in [
            // A project and no way to sign in.
            vec![("VERTEX_PROJECT", "my-project")],
            // Values that would become part of an address.
            vec![
                ("VERTEX_PROJECT", "my/project"),
                ("VERTEX_ACCESS_TOKEN", "t"),
            ],
            vec![
                ("VERTEX_PROJECT", "my-project"),
                ("VERTEX_LOCATION", "evil.example/x"),
                ("VERTEX_ACCESS_TOKEN", "t"),
            ],
            vec![
                ("VERTEX_PROJECT", "my-project"),
                ("VERTEX_WIF_AUDIENCE", "https://evil.example"),
            ],
            vec![
                ("VERTEX_PROJECT", "my-project"),
                ("VERTEX_WIF_AUDIENCE", AUDIENCE),
                ("VERTEX_SERVICE_ACCOUNT", "a/b:c"),
            ],
        ] {
            assert!(
                matches!(with(&bad), Err(ConfigError::Invalid { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn resilience_has_defaults_and_refuses_zero() {
        let base = [("ROUTER_SERVICE_TOKENS", "a")];
        let cfg = Config::from_lookup(lookup(&base)).expect("config parses");
        let r = cfg.resilience;
        assert_eq!(
            (
                r.breaker_failures,
                r.breaker_window_secs,
                r.breaker_open_secs
            ),
            (5, 30, 20)
        );
        assert_eq!((r.retry_delay_ms, r.first_token_timeout_secs), (150, 30));
        assert_eq!(r.attempt_timeout_secs, 120);
        assert_eq!(r.skip_slow_model_secs, 300);
        let off = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "a"),
            ("ROUTER_SKIP_SLOW_MODEL_SECS", "0"),
        ]))
        .expect("0 turns it off, it is not an error");
        assert_eq!(off.resilience.skip_slow_model_secs, 0);
        assert_eq!(cfg.openai_base_url, "https://api.openai.com");
        for name in [
            "ROUTER_BREAKER_FAILURES",
            "ROUTER_BREAKER_OPEN_SECS",
            "ROUTER_ATTEMPT_TIMEOUT_SECS",
        ] {
            let mut env = base.to_vec();
            env.push((name, "0"));
            assert!(matches!(
                Config::from_lookup(lookup(&env)),
                Err(ConfigError::Invalid { .. })
            ));
        }
    }

    #[test]
    fn commit_retry_delays_default_parse_and_empty() {
        let cfg = Config::from_lookup(lookup(&[("ROUTER_SERVICE_TOKENS", "a")])).expect("parses");
        assert_eq!(cfg.limits.commit_retry_delays.len(), 6);
        let cfg = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "a"),
            ("ROUTER_COMMIT_RETRY_DELAYS_MS", "10, 20"),
        ]))
        .expect("parses");
        assert_eq!(
            cfg.limits.commit_retry_delays,
            [Duration::from_millis(10), Duration::from_millis(20)]
        );
        let cfg = Config::from_lookup(lookup(&[
            ("ROUTER_SERVICE_TOKENS", "a"),
            ("ROUTER_COMMIT_RETRY_DELAYS_MS", ""),
        ]))
        .expect("parses");
        assert!(cfg.limits.commit_retry_delays.is_empty());
        assert!(
            Config::from_lookup(lookup(&[
                ("ROUTER_SERVICE_TOKENS", "a"),
                ("ROUTER_COMMIT_RETRY_DELAYS_MS", "soon"),
            ]))
            .is_err()
        );
    }

    #[test]
    fn jev_is_off_without_a_key_and_has_the_plan_defaults_with_one() {
        let base = [("ROUTER_SERVICE_TOKENS", "a")];
        let cfg = Config::from_lookup(lookup(&base)).expect("config parses");
        assert!(cfg.routing.jev.is_none());
        assert_eq!(cfg.routing.reload_secs, 30);
        let mut with_key = base.to_vec();
        with_key.push(("JEV_API_KEY", "k"));
        let cfg = Config::from_lookup(lookup(&with_key)).expect("config parses");
        let jev = cfg.routing.jev.expect("jev on");
        assert_eq!(jev.timeout_ms, 400);
        assert_eq!(jev.base_url, "https://api.typesafe.ai");
        assert_eq!(jev.excerpt_chars, 2_000);
        with_key.push(("ROUTER_JEV_TIMEOUT_MS", "0"));
        assert!(matches!(
            Config::from_lookup(lookup(&with_key)),
            Err(ConfigError::Invalid {
                name: "ROUTER_JEV_TIMEOUT_MS",
                ..
            })
        ));
    }
}
