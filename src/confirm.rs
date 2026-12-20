//! Confirmation of an expensive request, tied to who confirms and to what they confirm.
//!
//! A request whose hold is a large part of the balance is answered `402 confirm_required`. The
//! answer carries a `confirm_token`. Sending the SAME request again with
//! `x-graphrt-confirm: <confirm_token>` goes ahead. The token:
//!
//! - is bound to the owner wallet, to the **actor** (the member that asked) and to a
//!   fingerprint of the request (model, messages, tools, limits). Another member, another wallet
//!   or a changed request cannot use it;
//! - lives a short time (`ROUTER_CONFIRM_TTL_SECS`, 120 by default) and works **once**;
//! - is signed (HMAC-SHA256) and carries its own claims, so whoever asks for confirmation (a
//!   Studio server for its web users) stores nothing per token.
//!
//! "Once" is remembered in this process. With several router tasks, set the same
//! `ROUTER_CONFIRM_SECRET` on all of them (tokens then work on any task) and know that a
//! replay of a token within its short life can succeed on a different task. The worst a replay
//! can do is let the same member send the same request again.
//!
//! ## Once per run
//!
//! An agent that makes many expensive calls in one run should not ask the person at every call.
//! A client that names its run (`x-graphrt-run-id`) gets this: when a request is confirmed with a
//! real token (never with the bare `true`), the router opens an **allowance** for that run, kept
//! under `(wallet kind, owner, actor, run id)`. Later calls of the same run, by the same actor, on
//! the same wallet, are not asked again while the allowance lasts. The allowance:
//!
//! - belongs to the wallet and the actor that confirmed. The same run id sent by another wallet or
//!   another member finds nothing, so a run id cannot be borrowed or guessed into a free pass;
//! - lives `ROUTER_CONFIRM_RUN_TTL_SECS` (1800) from the confirmation, and is not renewed;
//! - has a total: `ROUTER_CONFIRM_RUN_CAP_PCT` (50) percent of the balance at the moment of the
//!   confirmation. Holds are counted against it while a call is open and the real charge once it
//!   settles. A call starts while the run is under its total; the call that crosses it is covered
//!   too (its hold is a worst case, often several times the real charge, and a hold bigger than
//!   what is left must not end the run), and the next one is asked again like a first one. So a
//!   run can go over its total by at most one call. It never widens what the wallet allows:
//!   every call still has its own hold, and billing refuses a hold the balance cannot cover, so
//!   the balance cannot go negative;
//! - is remembered in this process only. Another router task has no allowance and asks again,
//!   which is the safe direction.
//!
//! It is the same token flow as before (the 402, the token, `x-graphrt-confirm`), so it works with
//! `ROUTER_CONFIRM_REQUIRE_TOKEN` on or off and needs nothing new from a client except the run id.
//!
//! The older `x-graphrt-confirm: true` is still accepted unless `ROUTER_CONFIRM_REQUIRE_TOKEN=1`.
//! It confirms any request by anyone who sends it, so a deployment that wants the binding
//! turns it off once its clients send the token.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::meter::Principal;
use crate::provider::NormalizedRequest;

const PREFIX: &str = "gcf1.";

/// The key that carries the token at the end of the `confirm_required` message.
const MESSAGE_KEY: &str = "confirm_token=";

/// `message` with the token appended as ` confirm_token=<token>`, the last thing in the text.
///
/// A client that only keeps `error.message` reads the token back with [`token_in_message`].
/// The format is a stable contract (see `docs/errors.md`). A token never has a space in it.
pub fn message_with_token(message: &str, token: &str) -> String {
    format!("{message} {MESSAGE_KEY}{token}")
}

/// The token at the end of a `confirm_required` message, if there is one: the text after the
/// last ` confirm_token=`, up to the end, with no whitespace in it.
pub fn token_in_message(message: &str) -> Option<&str> {
    let (_, token) = message.rsplit_once(&format!(" {MESSAGE_KEY}"))?;
    (!token.is_empty() && !token.contains(char::is_whitespace)).then_some(token)
}

const MICRO_PER_CREDIT: i64 = 1_000_000;

/// The numbers a `confirm_required` shows a person, in whole credits. One credit is one rupiah
/// (a top up of Rp N brings N credits), so the rupiah fields repeat the credit ones.
///
/// Only the caller's own wallet and own hold go in: nothing here comes from another wallet.
/// The router does not know prices (billing turns tokens into the hold), so there is only an
/// upper figure: the hold is the worst case of the request (input plus the whole `max_tokens`),
/// and a call usually costs less. There is no lower figure until billing sends one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amounts {
    /// The hold, rounded up: what the request could use at most.
    pub estimate_credits_max: i64,
    /// The balance the request started with, rounded down.
    pub balance_credits: i64,
}

impl Amounts {
    pub fn new(held_micro: i64, balance_micro: i64) -> Self {
        let held = held_micro.max(0);
        Self {
            estimate_credits_max: held / MICRO_PER_CREDIT + i64::from(held % MICRO_PER_CREDIT > 0),
            balance_credits: balance_micro.max(0) / MICRO_PER_CREDIT,
        }
    }

    /// The sentence of the 402 (without the token): says the numbers, in credits and rupiah.
    pub fn prose(&self) -> String {
        let (est, bal) = (
            with_thousands(self.estimate_credits_max),
            with_thousands(self.balance_credits),
        );
        format!(
            "this request could use up to {est} credits (about Rp {est}) of your balance of {bal} credits (Rp {bal}), a large part of your balance; the call usually costs less; send the same request again with x-graphrt-confirm set to the confirm_token to go ahead"
        )
    }
}

/// `1234567` as `1,234,567`.
fn with_thousands(n: i64) -> String {
    let digits = n.to_string();
    let (sign, digits) = digits
        .strip_prefix('-')
        .map_or(("", digits.as_str()), |d| ("-", d));
    let mut out = String::from(sign);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Why a confirmation was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// Not a token of this router (damaged, another key, or the bare word with tokens required).
    Invalid,
    Expired,
    /// A token of someone else, or of another request.
    NotForThis,
    /// Already used.
    Used,
}

impl Rejected {
    pub fn code(self) -> &'static str {
        match self {
            Rejected::Invalid => "invalid",
            Rejected::Expired => "expired",
            Rejected::NotForThis => "not_for_this_request",
            Rejected::Used => "already_used",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Claims {
    exp: u64,
    /// `user` or `team`.
    k: String,
    o: String,
    a: String,
    f: String,
}

pub struct Confirmer {
    key: Vec<u8>,
    ttl: Duration,
    require_token: bool,
    used: Mutex<HashMap<[u8; 32], u64>>,
    run_ttl: Duration,
    run_cap_pct: u32,
    runs: Mutex<HashMap<RunKey, Allowance>>,
}

/// The most allowances kept at once. When it is full of live ones, no new one is opened and
/// every call asks again, which is the safe direction.
const MAX_RUNS: usize = 20_000;

/// Which run of which wallet and actor an allowance is for. A hash, so the run id the client
/// chose is never kept and a key cannot be built without the wallet and the actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunKey([u8; 32]);

impl RunKey {
    pub fn new(who: &Principal, run_id: &str) -> Self {
        let mut h = Sha256::new();
        for part in [who.kind.as_str(), &who.owner_ref, &who.actor, run_id] {
            h.update((part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        Self(h.finalize().into())
    }
}

struct Allowance {
    expires: Instant,
    /// What the run may use without being asked again, in micro credits.
    cap: i64,
    /// Open holds plus what settled calls were charged.
    spent: i64,
}

/// Why a run's allowance did not cover a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunRefusal {
    /// It ran out: this call does not fit in what is left.
    Exhausted,
    /// Its time is over.
    Expired,
}

impl RunRefusal {
    pub fn code(self) -> &'static str {
        match self {
            RunRefusal::Exhausted => "exhausted",
            RunRefusal::Expired => "expired",
        }
    }
}

/// A call covered by an allowance, to be settled when the call is.
#[derive(Debug, Clone)]
pub struct RunCover {
    key: RunKey,
    held: i64,
    /// Which allowance it was counted against: one opened again since is not touched.
    expires: Instant,
    /// Seconds the allowance still has.
    pub expires_in_secs: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

impl Confirmer {
    /// `secret` of at least 16 bytes. `None` makes a random one for this process, so tokens do
    /// not survive a restart and do not work across tasks.
    pub fn new(secret: Option<&str>, ttl: Duration, require_token: bool) -> Self {
        let key = match secret {
            Some(s) if s.len() >= 16 => s.as_bytes().to_vec(),
            _ => [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()]
                .iter()
                .flat_map(|u| u.as_bytes().to_vec())
                .collect(),
        };
        Self {
            key,
            ttl,
            require_token,
            used: Mutex::new(HashMap::new()),
            run_ttl: Duration::ZERO,
            run_cap_pct: 0,
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// Turn on confirming once per run: allowances live `ttl` and hold `cap_pct` percent
    /// (1 to 100) of the balance at the confirmation. A zero `ttl` or `cap_pct` leaves it off.
    #[must_use]
    pub fn with_runs(mut self, ttl: Duration, cap_pct: u32) -> Self {
        self.run_ttl = ttl;
        self.run_cap_pct = cap_pct.min(100);
        self
    }

    /// Whether one confirmation can cover a run on this router.
    pub fn runs_on(&self) -> bool {
        self.runs_enabled()
    }

    fn runs_enabled(&self) -> bool {
        !self.run_ttl.is_zero() && self.run_cap_pct > 0
    }

    /// Does the allowance of this run cover a call that holds `held`? A covered call is counted
    /// against the total at once. `Err(None)` means the run has no allowance.
    pub fn cover_run(&self, key: RunKey, held: i64) -> Result<RunCover, Option<RunRefusal>> {
        if !self.runs_enabled() {
            return Err(None);
        }
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let Some(a) = runs.get_mut(&key) else {
            return Err(None);
        };
        if a.expires <= now {
            runs.remove(&key);
            return Err(Some(RunRefusal::Expired));
        }
        // The run may start a call while it is still under its total. The call that crosses the
        // total is covered too: its hold is the worst case, often several times what it really
        // costs, and a hold bigger than what is left must not end the run (a wallet of 64 with
        // calls that hold 29 and cost 8 asked at every call). The next call is asked.
        let fits = held >= 0 && a.spent < a.cap && a.spent.checked_add(held).is_some();
        if !fits {
            return Err(Some(RunRefusal::Exhausted));
        }
        a.spent += held;
        Ok(RunCover {
            key,
            held,
            expires: a.expires,
            expires_in_secs: a.expires.saturating_duration_since(now).as_secs(),
        })
    }

    /// A call was just confirmed with a valid token: open (or replace) the allowance of its run.
    /// The confirmed call counts against it. `None` when runs are off or the table is full.
    pub fn open_run(&self, key: RunKey, balance_micro: i64, held: i64) -> Option<RunCover> {
        if !self.runs_enabled() || balance_micro <= 0 || held < 0 {
            return None;
        }
        let cap =
            i64::try_from(i128::from(balance_micro) * i128::from(self.run_cap_pct) / 100).ok()?;
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if runs.len() >= MAX_RUNS && !runs.contains_key(&key) {
            runs.retain(|_, a| a.expires > now);
            if runs.len() >= MAX_RUNS {
                return None;
            }
        }
        let expires = now + self.run_ttl;
        runs.insert(
            key,
            Allowance {
                expires,
                cap,
                spent: held,
            },
        );
        Some(RunCover {
            key,
            held,
            expires,
            expires_in_secs: self.run_ttl.as_secs(),
        })
    }

    /// The covered call settled: count what it was charged instead of what it held.
    pub fn settle_run(&self, cover: &RunCover, charged_micro: Option<i64>) {
        let Some(charged) = charged_micro else {
            return;
        };
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(a) = runs
            .get_mut(&cover.key)
            .filter(|a| a.expires == cover.expires)
        {
            a.spent = a
                .spent
                .saturating_sub(cover.held)
                .saturating_add(charged.max(0));
        }
    }

    /// The covered call was released (nothing was spent): give its hold back.
    pub fn release_run(&self, cover: &RunCover) {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(a) = runs
            .get_mut(&cover.key)
            .filter(|a| a.expires == cover.expires)
        {
            a.spent = a.spent.saturating_sub(cover.held).max(0);
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    fn mac(&self, signed: &str) -> Option<Hmac<Sha256>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).ok()?;
        mac.update(signed.as_bytes());
        Some(mac)
    }

    /// A token for this owner, actor and request.
    pub fn issue(&self, who: &Principal, fingerprint: &str) -> Option<String> {
        let claims = Claims {
            exp: now_secs().saturating_add(self.ttl.as_secs()),
            k: who.kind.as_str().to_owned(),
            o: who.owner_ref.clone(),
            a: who.actor.clone(),
            f: fingerprint.to_owned(),
        };
        let payload = b64(&serde_json::to_vec(&claims).ok()?);
        let signed = format!("{PREFIX}{payload}");
        let tag = self.mac(&signed)?.finalize().into_bytes();
        Some(format!("{signed}.{}", b64(&tag)))
    }

    /// Accept or refuse what the client sent in `x-graphrt-confirm`. A token that is accepted
    /// is used up.
    pub fn check(
        &self,
        presented: &str,
        who: &Principal,
        fingerprint: &str,
    ) -> Result<(), Rejected> {
        if presented == "true" && !self.require_token {
            return Ok(());
        }
        let rest = presented.strip_prefix(PREFIX).ok_or(Rejected::Invalid)?;
        let (payload, tag) = rest.rsplit_once('.').ok_or(Rejected::Invalid)?;
        let tag = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(tag)
            .map_err(|_| Rejected::Invalid)?;
        self.mac(&format!("{PREFIX}{payload}"))
            .ok_or(Rejected::Invalid)?
            .verify_slice(&tag)
            .map_err(|_| Rejected::Invalid)?;
        let claims: Claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(Rejected::Invalid)?;
        let now = now_secs();
        if claims.exp < now {
            return Err(Rejected::Expired);
        }
        let kind_ok = claims.k == who.kind.as_str();
        if !(kind_ok
            && claims.o == who.owner_ref
            && claims.a == who.actor
            && claims.f == fingerprint)
        {
            return Err(Rejected::NotForThis);
        }
        let id: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.retain(|_, exp| *exp >= now);
        if used.contains_key(&id) {
            return Err(Rejected::Used);
        }
        used.insert(id, claims.exp);
        Ok(())
    }
}

/// A fingerprint of everything the client asked for, so a token confirms this request and
/// not a bigger one. Length prefixed so two requests cannot hash alike by moving a boundary.
pub fn fingerprint(req: &NormalizedRequest) -> String {
    let mut h = Sha256::new();
    let mut field = |tag: &str, value: &str| {
        h.update(tag.as_bytes());
        h.update((value.len() as u64).to_le_bytes());
        h.update(value.as_bytes());
    };
    field("model", &req.model);
    field("system", req.system.as_deref().unwrap_or(""));
    for m in &req.messages {
        field("role", m.role.as_str());
        field("text", &m.text);
        for i in &m.images {
            field("image_at", &i.at.to_string());
            match &i.source {
                crate::provider::ImageSource::Data { mime, base64 } => {
                    field("image_data", mime);
                    field("image_bytes", base64);
                }
                crate::provider::ImageSource::Url(u) => field("image_url", u),
            }
            field("image_detail", i.detail.as_deref().unwrap_or(""));
        }
        for c in &m.tool_calls {
            field("call", &c.id);
            field("call_name", &c.name);
            field("call_args", &c.arguments);
        }
        for r in &m.tool_results {
            field("result_for", &r.call_id);
            field("result", &r.content);
        }
    }
    for t in &req.tools {
        field("tool", &t.name);
        field("tool_description", t.description.as_deref().unwrap_or(""));
        field("tool_schema", &t.parameters.to_string());
    }
    field("tool_choice", &format!("{:?}", req.tool_choice));
    field(
        "parallel_tool_calls",
        &format!("{:?}", req.parallel_tool_calls),
    );
    field("max_tokens", &req.max_tokens.to_string());
    field("temperature", &format!("{:?}", req.temperature));
    field("top_p", &format!("{:?}", req.top_p));
    for s in &req.stop {
        field("stop", s);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    #[test]
    fn amounts_round_the_estimate_up_and_the_balance_down() {
        let a = Amounts::new(1_000_001, 2_999_999);
        assert_eq!(a.estimate_credits_max, 2);
        assert_eq!(a.balance_credits, 2);
        let a = Amounts::new(25_000_000_000, 80_000_000_000);
        assert_eq!(
            (a.estimate_credits_max, a.balance_credits),
            (25_000, 80_000)
        );
        // A negative or zero figure never shows as a negative number.
        let a = Amounts::new(-5, -5);
        assert_eq!((a.estimate_credits_max, a.balance_credits), (0, 0));
        // The largest number does not overflow.
        let a = Amounts::new(i64::MAX, i64::MAX);
        assert!(a.estimate_credits_max > 0);
    }

    #[test]
    fn the_prose_has_the_numbers_with_thousands_and_keeps_the_token_contract() {
        let a = Amounts::new(12_000_000_000, 1_234_567_000_000);
        let prose = a.prose();
        assert!(
            prose.contains("up to 12,000 credits (about Rp 12,000)"),
            "{prose}"
        );
        assert!(prose.contains("balance of 1,234,567 credits"), "{prose}");
        let m = message_with_token(&prose, "gcf1.a.b");
        assert_eq!(token_in_message(&m), Some("gcf1.a.b"));
        assert_eq!(with_thousands(0), "0");
        assert_eq!(with_thousands(999), "999");
        assert_eq!(with_thousands(1_000), "1,000");
    }

    use super::*;
    use crate::meter::OwnerKind;

    fn who(actor: &str) -> Principal {
        Principal {
            kind: OwnerKind::Team,
            owner_ref: "ws_acme".into(),
            actor: actor.into(),
        }
    }

    fn confirmer(require: bool) -> Confirmer {
        Confirmer::new(
            Some("0123456789abcdef-secret"),
            Duration::from_secs(120),
            require,
        )
    }

    #[test]
    fn the_token_is_the_last_word_of_the_message_and_reads_back() {
        let c = confirmer(false);
        let t = c.issue(&who("alice"), "fp").expect("issues");
        assert!(!t.contains(char::is_whitespace));
        let m = message_with_token("confirm_required: send it again", &t);
        assert_eq!(
            m,
            format!("confirm_required: send it again confirm_token={t}")
        );
        assert_eq!(token_in_message(&m), Some(t.as_str()));
        assert_eq!(
            c.check(token_in_message(&m).expect("token"), &who("alice"), "fp"),
            Ok(())
        );
    }

    #[test]
    fn a_message_without_a_clean_token_gives_none() {
        assert_eq!(token_in_message("confirm_required: nothing here"), None);
        assert_eq!(token_in_message("confirm_required: x confirm_token="), None);
        assert_eq!(
            token_in_message("confirm_required: x confirm_token=a b"),
            None
        );
        // The last one wins, so prose that mentions the key cannot hide the real token.
        assert_eq!(
            token_in_message("confirm_required: say confirm_token=old confirm_token=gcf1.x.y"),
            Some("gcf1.x.y")
        );
    }

    #[test]
    fn a_token_works_once_for_the_actor_and_request_it_was_made_for() {
        let c = confirmer(false);
        let t = c.issue(&who("alice"), "fp1").expect("issues");
        assert_eq!(c.check(&t, &who("bob"), "fp1"), Err(Rejected::NotForThis));
        assert_eq!(c.check(&t, &who("alice"), "fp2"), Err(Rejected::NotForThis));
        let other_wallet = Principal {
            owner_ref: "ws_other".into(),
            ..who("alice")
        };
        assert_eq!(c.check(&t, &other_wallet, "fp1"), Err(Rejected::NotForThis));
        // Refusals did not use it up.
        assert_eq!(c.check(&t, &who("alice"), "fp1"), Ok(()));
        assert_eq!(c.check(&t, &who("alice"), "fp1"), Err(Rejected::Used));
    }

    #[test]
    fn damaged_foreign_and_expired_tokens_are_refused() {
        let c = confirmer(false);
        let t = c.issue(&who("alice"), "fp").expect("issues");
        let mut broken = t.clone();
        broken.push('x');
        assert_eq!(
            c.check(&broken, &who("alice"), "fp"),
            Err(Rejected::Invalid)
        );
        assert_eq!(
            c.check("gcf1.e30.AAAA", &who("alice"), "fp"),
            Err(Rejected::Invalid)
        );
        assert_eq!(
            c.check("nonsense", &who("alice"), "fp"),
            Err(Rejected::Invalid)
        );
        // Another key (another deployment) cannot mint one.
        let foreign = Confirmer::new(
            Some("another-secret-0123456"),
            Duration::from_secs(120),
            false,
        );
        let ft = foreign.issue(&who("alice"), "fp").expect("issues");
        assert_eq!(c.check(&ft, &who("alice"), "fp"), Err(Rejected::Invalid));
        // Expired: a token that lived 0 seconds is over one second later.
        let short = Confirmer::new(Some("0123456789abcdef-secret"), Duration::ZERO, false);
        let st = short.issue(&who("alice"), "fp").expect("issues");
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(
            short.check(&st, &who("alice"), "fp"),
            Err(Rejected::Expired)
        );
    }

    #[test]
    fn the_bare_word_is_accepted_only_when_tokens_are_not_required() {
        assert_eq!(confirmer(false).check("true", &who("a"), "fp"), Ok(()));
        assert_eq!(
            confirmer(true).check("true", &who("a"), "fp"),
            Err(Rejected::Invalid)
        );
    }

    fn runs(ttl_ms: u64, pct: u32) -> Confirmer {
        confirmer(false).with_runs(Duration::from_millis(ttl_ms), pct)
    }

    #[test]
    fn an_allowance_is_bound_to_wallet_actor_and_run() {
        let c = runs(60_000, 100);
        let key = RunKey::new(&who("alice"), "run-1");
        assert!(c.cover_run(key, 10).is_err(), "nothing confirmed yet");
        assert!(c.open_run(key, 100, 30).is_some());
        assert!(c.cover_run(key, 30).is_ok());
        let other_actor = RunKey::new(&who("bob"), "run-1");
        let other_run = RunKey::new(&who("alice"), "run-2");
        let other_wallet = RunKey::new(
            &Principal {
                owner_ref: "ws_other".into(),
                ..who("alice")
            },
            "run-1",
        );
        let other_kind = RunKey::new(
            &Principal {
                kind: OwnerKind::User,
                ..who("alice")
            },
            "run-1",
        );
        for k in [other_actor, other_run, other_wallet, other_kind] {
            assert_eq!(c.cover_run(k, 1).err(), Some(None));
        }
        // Moving a boundary between the parts does not make the same key.
        let a = Principal {
            owner_ref: "ws_a".into(),
            ..who("bc")
        };
        let b = Principal {
            owner_ref: "ws_ab".into(),
            ..who("c")
        };
        assert_ne!(RunKey::new(&a, "r"), RunKey::new(&b, "r"));
    }

    #[test]
    fn the_total_counts_holds_then_what_was_charged_and_gives_back_a_release() {
        let c = runs(60_000, 50);
        let key = RunKey::new(&who("alice"), "run-1");
        // 50 of 100; the confirmed call holds 30, so 30 is spent: still under the total.
        let first = c.open_run(key, 100, 30).expect("opens");
        let crossing = c
            .cover_run(key, 30)
            .expect("starts under the total, may cross it");
        // 60 spent: the total is passed, the next call is asked.
        assert_eq!(c.cover_run(key, 1).err(), Some(Some(RunRefusal::Exhausted)));
        // The crossing call was released: its hold is given back, room again.
        c.release_run(&crossing);
        // The first was charged 5, not 30: more room.
        c.settle_run(&first, Some(5));
        let second = c.cover_run(key, 30).expect("fits after settling");
        // A call that was released gives its hold back.
        c.release_run(&second);
        let third = c.cover_run(key, 30).expect("fits after a release");
        // Billing said nothing about the charge: the hold keeps counting (5 + 30 = 35, under
        // 50, so one more call starts; 65 is over).
        c.settle_run(&third, None);
        c.cover_run(key, 30).expect("35 is under the total");
        assert_eq!(c.cover_run(key, 1).err(), Some(Some(RunRefusal::Exhausted)));
        // A negative hold is nonsense, never a way to make room.
        assert!(c.cover_run(key, -10).is_err());
    }

    #[test]
    fn an_allowance_ends_with_its_time_and_a_new_one_replaces_the_old() {
        let c = runs(50, 100);
        let key = RunKey::new(&who("alice"), "run-1");
        let old = c.open_run(key, 100, 30).expect("opens");
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(c.cover_run(key, 1).err(), Some(Some(RunRefusal::Expired)));
        assert_eq!(c.cover_run(key, 1).err(), Some(None), "forgotten once told");
        // A late settle of the old call does not touch an allowance opened since.
        let c = runs(60_000, 100);
        let old2 = c.open_run(key, 100, 30).expect("opens");
        let new = c.open_run(key, 100, 10).expect("replaces");
        c.settle_run(&old2, Some(0));
        assert!(
            c.cover_run(key, 90).is_ok(),
            "10 spent, under the total of 100"
        );
        assert!(c.cover_run(key, 1).is_err(), "100 spent: no more");
        let _ = (old, new);
    }

    #[test]
    fn a_hold_bigger_than_what_is_left_does_not_end_the_run_while_the_run_is_under_its_total() {
        // The round 17 numbers, in thousands: a wallet of 64, a total of 50 percent (32), calls
        // that hold 29 and are charged 8. A strict fit (8 + 29 > 32) asked at every call.
        let c = runs(60_000, 50);
        let key = RunKey::new(&who("alice"), "run-1");
        let first = c.open_run(key, 64_000, 29_000).expect("opens");
        c.settle_run(&first, Some(8_000));
        let mut covered = 0;
        while let Ok(call) = c.cover_run(key, 29_000) {
            c.settle_run(&call, Some(8_000));
            covered += 1;
            assert!(covered < 20, "the total never stopped the run");
        }
        // 8, 16, 24 are under 32, so three calls start; at 32 the run is asked again.
        assert_eq!(covered, 3);
        assert_eq!(c.cover_run(key, 1).err(), Some(Some(RunRefusal::Exhausted)));
    }

    #[test]
    fn runs_are_off_by_default_and_with_a_zero_setting() {
        let key = RunKey::new(&who("alice"), "run-1");
        for c in [confirmer(false), runs(0, 50), runs(1000, 0)] {
            assert!(!c.runs_on());
            assert!(c.open_run(key, 100, 30).is_none());
            assert!(c.cover_run(key, 1).is_err());
        }
        // No balance, no allowance.
        assert!(runs(1000, 50).open_run(key, 0, 0).is_none());
    }

    fn request() -> NormalizedRequest {
        use crate::provider::{NormMessage, Role};
        NormalizedRequest {
            model: "m".into(),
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

    #[test]
    fn the_fingerprint_follows_tools_calls_and_results() {
        use crate::provider::{ToolCall, ToolChoice, ToolDef, ToolResult};
        let base = fingerprint(&request());
        assert_eq!(base, fingerprint(&request()));
        let tool = |name: &str, schema: serde_json::Value| ToolDef {
            name: name.into(),
            description: None,
            parameters: schema,
        };
        let mut a = request();
        a.tools
            .push(tool("clock", serde_json::json!({"type": "object"})));
        assert_ne!(fingerprint(&a), base, "adding a tool is another request");
        let mut b = request();
        b.tools.push(tool(
            "clock",
            serde_json::json!({"type": "object", "properties": {"tz": {}}}),
        ));
        assert_ne!(fingerprint(&a), fingerprint(&b), "another schema");
        let mut c = a.clone();
        c.tool_choice = Some(ToolChoice::Required);
        assert_ne!(fingerprint(&a), fingerprint(&c));
        let mut d = a.clone();
        d.parallel_tool_calls = Some(false);
        assert_ne!(fingerprint(&a), fingerprint(&d));
        let mut e = request();
        e.messages[0].tool_calls.push(ToolCall {
            id: "c".into(),
            name: "f".into(),
            arguments: "{}".into(),
        });
        let mut f = e.clone();
        f.messages[0].tool_calls[0].arguments = "{\"x\":1}".into();
        assert_ne!(fingerprint(&e), base);
        assert_ne!(fingerprint(&e), fingerprint(&f));
        let mut g = request();
        g.messages[0].tool_results.push(ToolResult {
            call_id: "c".into(),
            name: "f".into(),
            content: "one".into(),
        });
        let mut h = g.clone();
        h.messages[0].tool_results[0].content = "two".into();
        assert_ne!(fingerprint(&g), fingerprint(&h));
    }
}
