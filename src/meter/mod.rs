//! The meter is how the router talks about credit. The router holds no money logic: it asks
//! the meter to reserve before a provider call and reports raw usage after it.
//!
//! `NoopMeter` lets the router run alone (self host). `BillingMeter` is a thin HTTP client for
//! a billing service that implements `docs/billing-contract.openapi.yaml`.

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;

use crate::provider::Usage;

mod billing;
mod noop;

pub use billing::{BillingMeter, BillingSettings};
pub use noop::NoopMeter;

/// Whose BYOK setup (or usage) a call is about: an account's own, or a team's.
#[derive(Debug, Clone, Copy)]
pub struct ByokWho<'a> {
    /// The person. For a team call, the member who made the request or the page.
    pub account_id: &'a str,
    /// The team wallet, `None` for the account's own.
    pub team_id: Option<&'a str>,
    /// The credential the person (or the team's service token) showed the router. Billing checks
    /// it itself for a team; empty when there is none to show.
    pub proof: &'a str,
}

impl<'a> ByokWho<'a> {
    /// An account's own setup. Management calls of a person need no proof.
    #[must_use]
    pub fn personal(account_id: &'a str, proof: &'a str) -> Self {
        Self {
            account_id,
            team_id: None,
            proof,
        }
    }

    /// The key of this owner in memory caches.
    #[must_use]
    pub fn cache_key(&self) -> String {
        match self.team_id {
            Some(team) => format!("team:{team}"),
            None => self.account_id.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    User,
    Team,
}

impl OwnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnerKind::User => "user",
            OwnerKind::Team => "team",
        }
    }
}

/// Whose wallet pays. A team request always names the member that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub kind: OwnerKind,
    /// User id, or the team workspace id (`ws_...`).
    pub owner_ref: String,
    /// The account that caused the request. For a personal wallet this is the owner.
    pub actor: String,
}

/// Which product a request came from, for usage per product (`source` in the billing contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// A service token: a Studio server.
    Studio,
    /// A person's sign in, from the Desktop app (no browser `Origin`).
    Desktop,
    /// A caller's own API key (`grt_...`).
    ApiKey,
    /// A person's sign in, from the web console (a browser, so an `Origin` header).
    Console,
    /// Claude Code (or another Anthropic Messages client) on `/v1/messages`, whatever the token.
    ClaudeCode,
}

impl UsageSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Desktop => "desktop",
            Self::ApiKey => "api_key",
            Self::Console => "console",
            Self::ClaudeCode => "claude_code",
        }
    }
}

/// Worst case of a request in tokens. The meter turns it into an amount, the router never
/// knows a price.
#[derive(Debug, Clone)]
pub struct ReserveRequest {
    pub principal: Principal,
    pub request_id: String,
    pub run_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub max_output_tokens: u64,
    /// 0 for the first hold of a request. A hold asked again with a lower `max_output_tokens`
    /// (see `fit.rs`) counts up, so it has an idempotency key of its own: the same key with another
    /// body would be a conflict.
    pub attempt: u8,
    /// Which product the request came from. Sent as `source`; `None` sends nothing.
    pub source: Option<UsageSource>,
    /// The id (from `keys/verify`) of the `grt_` key the request came with, so billing counts the
    /// request for that key and checks its limits. Sent as `api_key_id`; `None` sends nothing.
    pub api_key_id: Option<String>,
}

/// A reservation. With `NoopMeter` there is no `hold_id` and nothing to settle.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub hold_id: Option<String>,
    pub request_id: String,
    pub held_micro: i64,
    /// What the wallet could spend right after the reservation, when the meter knows.
    pub available_after_micro: Option<i64>,
}

impl Reservation {
    /// Balance the request started with, when known.
    pub fn balance_before_micro(&self) -> Option<i64> {
        self.available_after_micro
            .map(|a| a.saturating_add(self.held_micro))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settlement {
    /// What the wallet can spend after the charge, when the meter knows.
    pub available_micro: Option<i64>,
    /// What the charge was, when the meter says.
    pub charged_micro: Option<i64>,
    /// The model the charge was priced as, when the meter says. After a fallback this is the
    /// cheaper of the tier's model and the one that answered.
    pub priced: Option<PricedAs>,
}

/// The provider and model a commit was priced as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PricedAs {
    pub provider: String,
    pub model: String,
}

/// The provider and model that really answered, when it is not the one the request is stamped
/// with (a fallback). Billing prices the cheaper of the two with the real tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedBy {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct CommitRequest {
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// The tier that served the request, when it was routed.
    pub route_tier: Option<&'static str>,
    pub served_by: Option<ServedBy>,
    /// How the request ended: `ok`, `partial` (the provider broke off after tokens went out),
    /// `client_disconnected`.
    pub outcome: &'static str,
    /// True when the numbers are the router's own count, not the provider's.
    pub usage_estimated: bool,
    /// The id (from billing's `GET /v1/service/platform-keys`) of the platform key the call that
    /// answered used. `None` for an environment key, cloud credentials, the caller's own key, or
    /// when nothing was called. Never the key's value.
    pub platform_key_id: Option<String>,
}

/// What a wallet looks like to its owner. All amounts are micro credits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletInfo {
    pub wallet_id: String,
    pub available_micro: i64,
    pub paid_micro: i64,
    pub trial_micro: i64,
    pub held_micro: i64,
    /// Only for a personal wallet: where the free credit stands.
    pub trial: Option<TrialInfo>,
    /// Only for a team wallet: the balance is under the level the owner set.
    pub low_balance: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialInfo {
    /// `unclaimed`, `active`, `used_up` or `expired`.
    pub status: String,
    /// When the free credit expires, once it was granted.
    pub expires_at: Option<String>,
}

#[derive(Debug, Error)]
pub enum MeterError {
    #[error("not enough credit")]
    InsufficientCredit {
        requested_micro: i64,
        available_micro: i64,
        resumable: bool,
    },
    #[error("request too large for a trial wallet")]
    TrialLimit {
        requested_micro: i64,
        limit_micro: i64,
    },
    /// The team owner's monthly limit for this member is reached.
    #[error("member cap reached")]
    MemberCap {
        requested_micro: i64,
        used_micro: i64,
        cap_micro: i64,
    },
    /// A limit the owner of the API key set refuses the hold (billing's `docs/api-key-limits.md`).
    #[error("api key limit: {}", .0.code)]
    KeyLimit(Box<KeyLimitRefusal>),
    #[error("model has no price")]
    ModelNotPriced,
    #[error("wallet is frozen")]
    WalletFrozen,
    /// The hold is no longer open: it was released or swept after it expired.
    #[error("hold is not open")]
    HoldClosed,
    /// The billing service could not be reached or failed.
    #[error("billing unavailable")]
    Unavailable,
    /// Billing answered with something the router cannot act on (bad request, conflict, ...).
    #[error("billing rejected the call: {0}")]
    Rejected(String),
}

/// Why billing refused a hold for a limit of its API key, as billing says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyLimitRefusal {
    /// `key_limit_exceeded` (used up, or the request is larger than what is left: wait for the
    /// reset) or `key_limit_held` (running requests of the key hold the room: ask again soon).
    pub code: &'static str,
    /// `daily`, `weekly` or `monthly`.
    pub period: String,
    /// `used_up`, `too_large` or `held`.
    pub reason: String,
    pub requested_micro: i64,
    /// Charged in the period (commits only).
    pub used_micro: i64,
    /// Open holds of the key's other requests.
    pub held_micro: i64,
    pub limit_micro: i64,
    /// What a hold could take now.
    pub available_micro: i64,
    /// RFC 3339, the start of the next period.
    pub resets_at: String,
    pub retry_after_secs: u64,
}

/// Which wallet a top up is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopupWallet {
    Personal,
    /// The team workspace id (`ws_...`).
    Team(String),
}

/// A top up asked by an account the router has already verified with collab.
#[derive(Debug, Clone)]
pub struct TopupRequest {
    pub account_id: String,
    pub wallet: TopupWallet,
    /// The role of the account in the team, as collab said it. Only for a team wallet.
    pub team_role: Option<crate::auth::TeamRole>,
    pub amount_idr: i64,
    /// Left out: one hosted page where the payer picks the channel.
    pub channel_code: Option<String>,
    pub idempotency_key: String,
}

/// A top up as billing reports it, with whose it is so the router can decide who may look.
#[derive(Debug, Clone, PartialEq)]
pub struct TopupInfo {
    pub topup_id: String,
    /// `pending`, `paid`, `expired`, `failed` or `mismatch`.
    pub status: String,
    pub amount_idr: i64,
    pub fee_idr: i64,
    pub total_idr: i64,
    pub expires_at: String,
    pub paid_at: Option<String>,
    pub payment_url: Option<String>,
    pub channel_code: Option<String>,
    /// How to pay when a channel was named: QR string, account number, link.
    pub actions: serde_json::Value,
    pub account_id: String,
    pub owner_kind: OwnerKind,
    pub owner_ref: String,
    /// Once paid: what the payer really paid (the bill plus a fee the payer bore). `None` before, and
    /// from a billing that does not send it (0.1.15 and older).
    pub customer_paid_idr: Option<i64>,
    /// The payment gateway's fee, and who bore it: `customer` (in `customer_paid_idr`) or `merchant`.
    pub gateway_fee_idr: Option<i64>,
    pub fee_borne_by: Option<String>,
    /// The method chosen on the gateway's page: `qris`, `va` or `ewallet`.
    pub payment_method: Option<String>,
    /// Made with a test key of the gateway: never credited, whatever its status says. `false` from a
    /// billing that does not send it.
    pub test_mode: bool,
}

/// One unpaid payment page of the caller, as billing lists it when there are too many open: only
/// what lets the caller pay it, nothing of the wallet or of anyone else.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenTopup {
    pub topup_id: String,
    pub amount_idr: i64,
    pub expires_at: String,
    /// An `https` page only. `None` when billing has none for it.
    pub payment_url: Option<String>,
}

#[derive(Debug, Error)]
pub enum TopupError {
    /// This meter has no top up, or billing has no payment gateway configured.
    #[error("top up is not configured")]
    NotConfigured,
    /// 400 or 409 from billing: a rule about the request. `message` is billing's own, for the caller.
    #[error("top up refused: {code}")]
    Refused {
        status: u16,
        code: String,
        message: String,
        /// With `too_many_open_topups`: the caller's own unpaid pages, to pay one of them.
        open_topups: Vec<OpenTopup>,
    },
    /// The account may not top this wallet up.
    #[error("only the owner may top up")]
    Forbidden,
    #[error("not found")]
    NotFound,
    /// `code` is billing's own word (`topup_rate_limited` for pages asked for too fast), for the caller.
    #[error("rate limited")]
    RateLimited { retry_after_secs: u64, code: String },
    /// The payment gateway behind billing is busy (503) or refused the payment (502).
    #[error("payment gateway {0}")]
    Gateway(u16),
    /// Billing could not be reached or failed.
    #[error("billing unavailable")]
    Unavailable,
    #[error("billing rejected the call: {0}")]
    Rejected(String),
}

/// A trial claim as the account sent it, with what the router saw.
#[derive(Debug, Clone)]
pub struct TrialClaim {
    /// The caller's own collab access token.
    pub account_token: String,
    pub idempotency_key: String,
    pub client_ip: Option<String>,
    pub device_id: String,
}

/// A failed call to billing for the console endpoints (keys, usage, trial).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConsoleError {
    /// This meter keeps no accounts (`NoopMeter`).
    #[error("not available")]
    NotConfigured,
    /// A rule about the request. `status`, `code` and `message` are billing's own.
    #[error("refused: {code}")]
    Refused {
        status: u16,
        code: String,
        message: String,
    },
    #[error("not found")]
    NotFound,
    #[error("rate limited")]
    RateLimited { retry_after_secs: u64 },
    /// Billing could not be reached or failed.
    #[error("billing unavailable")]
    Unavailable,
    #[error("billing rejected the call: {0}")]
    Rejected(String),
}

/// Who a presented API key speaks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyOwner {
    /// The person: the owner of a personal key, the member who made a team key.
    pub account_id: String,
    pub key_id: String,
    /// The team whose wallet the key spends. `None` for a personal key.
    pub team_id: Option<String>,
    /// A limit of the key that is used up, when billing says one is. Stops the requests of the key
    /// that hold no credit (BYOK); a request with a hold is checked by billing on the hold.
    pub limit_reached: Option<KeyLimitReached>,
    /// The key has a daily, weekly or monthly spending limit (`has_limit` of `keys/verify`). A
    /// billing that does not say is read as no limit.
    pub has_limit: bool,
}

/// A limit of an API key that its charges reached (`limit_reached` of `keys/verify`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyLimitReached {
    pub period: String,
    pub used_micro: i64,
    pub limit_micro: i64,
    /// RFC 3339.
    pub resets_at: String,
}

#[async_trait]
pub trait Meter: Send + Sync {
    /// Whether this meter charges anybody. A request needs an owner only when it does.
    fn charges(&self) -> bool;

    async fn reserve(&self, req: &ReserveRequest) -> Result<Reservation, MeterError>;

    async fn commit(
        &self,
        reservation: &Reservation,
        commit: &CommitRequest,
    ) -> Result<Settlement, MeterError>;

    async fn release(&self, reservation: &Reservation) -> Result<(), MeterError>;

    /// The wallet of an owner, created on first look. A meter that keeps no wallets
    /// (`NoopMeter`) says `Unavailable`.
    async fn wallet(&self, _kind: OwnerKind, _owner_ref: &str) -> Result<WalletInfo, MeterError> {
        Err(MeterError::Unavailable)
    }

    /// Start a top up for a verified account. The default is for a meter with no payments.
    async fn start_topup(&self, _req: &TopupRequest) -> Result<TopupInfo, TopupError> {
        Err(TopupError::NotConfigured)
    }

    /// One top up, with its owner. Billing asks the payment gateway while it is pending.
    async fn topup(&self, _topup_id: &str) -> Result<TopupInfo, TopupError> {
        Err(TopupError::NotConfigured)
    }

    /// The account behind an API key, `None` for an unknown or revoked key.
    async fn verify_key(&self, _key: &str) -> Result<Option<KeyOwner>, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Make a key of the account, or of the team in `who` (then `who.account_id` is the member
    /// who makes it and `who.proof` their own token, which billing checks the role with). The
    /// answer holds the secret once (`key`).
    async fn create_key(&self, _who: &ByokWho<'_>, _label: &str) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// The keys of the account, or of the team in `who`.
    async fn list_keys(&self, _who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    async fn revoke_key(&self, _who: &ByokWho<'_>, _key_id: &str) -> Result<(), ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Replace the daily, weekly and monthly limit of a key of the account, or of the team in `who`
    /// (then billing checks with `who.proof` that the person is the team's owner). `limits` is
    /// `{daily_micro, weekly_micro, monthly_micro}`, each a number or null.
    async fn set_key_limits(
        &self,
        _who: &ByokWho<'_>,
        _key_id: &str,
        _limits: &Value,
    ) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// What the personal wallet of the account used, newest first.
    async fn usage(
        &self,
        _account_id: &str,
        _before: Option<i64>,
        _limit: Option<u32>,
    ) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// What billing says about the BYOK setup of an account or a team: mode, model pool, stored
    /// keys in plaintext (only in `byok` mode) and what the route would cost. `who.proof` is the
    /// credential the end user presented (collab access token, `grt_` key, or the team's service
    /// token): billing checks that it belongs to `who` before it hands out any key.
    async fn byok_resolve(&self, _who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Report an answered BYOK request so billing records it and charges the route fee (to the
    /// team wallet for a team, with `who.account_id` as the member). `key` makes a repeat charge once.
    async fn byok_record(
        &self,
        _who: &ByokWho<'_>,
        _usage: &Value,
        _key: &str,
    ) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Store the key of one provider. The answer has the last 4 characters, never the key.
    async fn byok_put_key(
        &self,
        _who: &ByokWho<'_>,
        _provider: &str,
        _label: &str,
        _api_key: &str,
        _endpoint: Option<&str>,
        _workspace_id: Option<&str>,
    ) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    async fn byok_keys(&self, _who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    async fn byok_delete_key(
        &self,
        _who: &ByokWho<'_>,
        _provider: &str,
    ) -> Result<(), ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    async fn byok_settings(&self, _who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    async fn byok_put_settings(
        &self,
        _who: &ByokWho<'_>,
        _mode: &str,
        _pool: &Value,
    ) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Totals per day and per model, today and this month, for the dashboard (of the team wallet
    /// for a team, with a line per member).
    async fn usage_summary(&self, _who: &ByokWho<'_>, _days: u32) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// The models billing has a price for, one entry per model name (its price book). Nothing
    /// is sold without a price, so this is what a client may ask for.
    async fn priced_models(&self) -> Result<Vec<String>, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }

    /// Claim the trial credit. Billing checks the account token itself (it needs the verified
    /// email), so the caller's own token is passed on, not the service token.
    async fn claim_trial(&self, _claim: &TrialClaim) -> Result<Value, ConsoleError> {
        Err(ConsoleError::NotConfigured)
    }
}
