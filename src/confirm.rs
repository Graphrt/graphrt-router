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
//! The older `x-graphrt-confirm: true` is still accepted unless `ROUTER_CONFIRM_REQUIRE_TOKEN=1`.
//! It confirms any request by anyone who sends it, so a deployment that wants the binding
//! turns it off once its clients send the token.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
