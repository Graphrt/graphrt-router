//! The providers that speak the OpenAI Chat Completions shape without being OpenAI: DeepSeek,
//! Qwen (Alibaba Cloud Model Studio, international), Moonshot (Kimi), Zhipu (Z.ai, GLM) and
//! MiniMax. The OpenAI adapter makes the call; this module holds what differs per vendor:
//!
//! - the address and the model names it serves;
//! - the request fields it does not take, or takes under another name ([`Vendor::adapt`]);
//! - how it says "this account has no credit left", which must end as the provider being
//!   unavailable so the next model is tried ([`Vendor::error`], [`Vendor::body_error`]).
//!
//! Every rule here comes from the vendor's own API documents, read 2026-12-09 and listed in
//! `docs/china-models.md`. None of it was tried against a live key.

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::stream::error_for_status;
use super::{ImageSupport, NormalizedRequest, ProviderError, ToolChoice};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    DeepSeek,
    Qwen,
    Moonshot,
    Zhipu,
    MiniMax,
}

/// A model the catalog offers by name. A vendor serves more names than these (see
/// [`Vendor::supports`]); the list is what a person is shown.
#[derive(Debug, Clone, Copy)]
pub struct KnownModel {
    pub id: &'static str,
    pub vision: bool,
}

#[derive(Debug)]
pub struct Vendor {
    kind: Kind,
    /// The provider id: in logs, in stored BYOK keys and in billing's price book.
    pub id: &'static str,
    /// The address `/chat/completions` is appended to. The international one: the mainland
    /// China addresses of these vendors are never a default.
    pub base_url: &'static str,
    /// Environment variable of the router's own key, and of another base address.
    pub key_env: &'static str,
    pub base_url_env: &'static str,
    /// Lower case prefixes of the model names this vendor serves.
    prefixes: &'static [&'static str],
    pub models: &'static [KnownModel],
}

const fn known(id: &'static str, vision: bool) -> KnownModel {
    KnownModel { id, vision }
}

pub static VENDORS: [Vendor; 5] = [
    Vendor {
        kind: Kind::DeepSeek,
        id: "deepseek",
        base_url: "https://api.deepseek.com",
        key_env: "DEEPSEEK_API_KEY",
        base_url_env: "DEEPSEEK_BASE_URL",
        prefixes: &["deepseek-"],
        models: &[
            known("deepseek-flash", true),
            known("deepseek-v4-pro", false),
        ],
    },
    Vendor {
        kind: Kind::Qwen,
        id: "qwen",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        key_env: "DASHSCOPE_API_KEY",
        base_url_env: "DASHSCOPE_BASE_URL",
        prefixes: &["qwen", "qwq-", "qvq-"],
        models: &[
            known("qwen4-max", true),
            known("qwen3.8-max", true),
            known("qwen3.7-plus", true),
            known("qwen3.8-flash", true),
        ],
    },
    Vendor {
        kind: Kind::Moonshot,
        id: "moonshot",
        base_url: "https://api.moonshot.ai/v1",
        key_env: "MOONSHOT_API_KEY",
        base_url_env: "MOONSHOT_BASE_URL",
        prefixes: &["kimi-", "moonshot-"],
        models: &[
            known("kimi-k3.1-pro", true),
            known("kimi-k3.1-pro-highspeed", true),
            known("kimi-k3", true),
        ],
    },
    Vendor {
        kind: Kind::Zhipu,
        id: "zhipu",
        base_url: "https://api.z.ai/api/paas/v4",
        key_env: "ZAI_API_KEY",
        base_url_env: "ZAI_BASE_URL",
        prefixes: &["glm-"],
        models: &[
            known("glm-5.4", true),
            known("glm-5.3", false),
            known("glm-5.3-flash", true),
            known("glm-5.3-flashx", true),
        ],
    },
    Vendor {
        kind: Kind::MiniMax,
        id: "minimax",
        base_url: "https://api.minimax.io/v1",
        key_env: "MINIMAX_API_KEY",
        base_url_env: "MINIMAX_BASE_URL",
        prefixes: &["minimax-"],
        models: &[
            known("MiniMax-M4", true),
            known("MiniMax-M3.1-Flash", true),
            known("MiniMax-M3", true),
        ],
    },
];

/// The vendor with this provider id.
pub fn vendor(id: &str) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.id == id)
}

/// The vendor that serves a model name, whether or not the catalog lists the name.
pub fn vendor_of_model(model: &str) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.supports(model))
}

/// A model name a person may save for one of these vendors without it being in the catalog:
/// their lists change every few weeks, and a name the vendor does not know is the vendor's 404.
pub fn valid_model_name(model: &str) -> bool {
    (1..=64).contains(&model.len())
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        && vendor_of_model(model).is_some()
}

fn as_code(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

impl Vendor {
    /// Model names are matched without case: Zhipu and MiniMax write theirs with capitals.
    pub fn supports(&self, model: &str) -> bool {
        let m = model.to_ascii_lowercase();
        self.prefixes
            .iter()
            .any(|p| m.len() > p.len() && m.starts_with(p))
    }

    /// Whether the model reads pictures: the catalog's word for a listed name, the vendor's
    /// naming habit for any other. All of them take data URLs and https addresses.
    pub fn images(&self, model: &str) -> ImageSupport {
        let m = model.to_ascii_lowercase();
        let vision = match self
            .models
            .iter()
            .find(|k| k.id.eq_ignore_ascii_case(model))
        {
            Some(k) => k.vision,
            None => match self.kind {
                Kind::DeepSeek => m.contains("flash"),
                Kind::Qwen => {
                    m.contains("-vl")
                        || m.contains("omni")
                        || m.starts_with("qvq")
                        || m.starts_with("qwen4")
                        || ["qwen3.5", "qwen3.6", "qwen3.7", "qwen3.8", "qwen3.9"]
                            .iter()
                            .any(|p| m.starts_with(p))
                }
                Kind::Moonshot => {
                    m.starts_with("kimi-k3")
                        || m.starts_with("kimi-k2.5")
                        || m.starts_with("kimi-k2.6")
                        || m.contains("vision")
                }
                Kind::Zhipu => {
                    m.starts_with("glm-5.4")
                        || (m.starts_with("glm-5.3") && m.contains("flash"))
                        || m.ends_with('v')
                        || m.contains("v-")
                }
                Kind::MiniMax => m.starts_with("minimax-m3") || m.starts_with("minimax-m4"),
            },
        };
        if vision {
            ImageSupport::InlineAndUrl
        } else {
            ImageSupport::None
        }
    }

    /// Turn the OpenAI request body into the one this vendor takes. `body` is what the OpenAI
    /// adapter built for `req`.
    pub fn adapt(&self, body: &mut Value, req: &NormalizedRequest) {
        let model = req.model.to_ascii_lowercase();
        let has_tools = !req.tools.is_empty();
        let Some(obj) = body.as_object_mut() else {
            return;
        };

        // The older name of the output limit.
        if matches!(self.kind, Kind::DeepSeek | Kind::Qwen | Kind::Zhipu)
            && let Some(limit) = obj.remove("max_completion_tokens")
        {
            obj.insert("max_tokens".into(), limit);
        }
        // Kimi refuses any sampling value but its own; MiniMax ignores them.
        if matches!(self.kind, Kind::Moonshot | Kind::MiniMax) {
            obj.remove("temperature");
            obj.remove("top_p");
        }
        // Only Model Studio documents these two.
        if self.kind != Kind::Qwen {
            obj.remove("seed");
            obj.remove("parallel_tool_calls");
        }
        // Z.ai takes one stop word.
        if self.kind == Kind::Zhipu
            && let Some(stop) = obj.get_mut("stop").and_then(Value::as_array_mut)
        {
            stop.truncate(1);
        }

        if has_tools {
            self.adapt_tool_choice(obj, req, &model);
        }
        self.adapt_thinking(obj, req, &model, has_tools);
        self.adapt_json(obj, req);
        strip_image_detail(obj);
    }

    /// `tool_choice` values the vendor refuses are sent as the nearest one it takes. A forced
    /// call becomes `auto`: the model may then answer in text, which the client already handles,
    /// where the vendor's 400 would have failed the request.
    fn adapt_tool_choice(
        &self,
        obj: &mut serde_json::Map<String, Value>,
        req: &NormalizedRequest,
        model: &str,
    ) {
        let forced = matches!(
            req.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Named(_))
        );
        let auto = || json!("auto");
        match self.kind {
            // Every value, as long as thinking is off (`adapt_thinking` sees to that).
            Kind::DeepSeek => {}
            // No `required`.
            Kind::Qwen => {
                if req.tool_choice == Some(ToolChoice::Required) {
                    obj.insert("tool_choice".into(), auto());
                }
            }
            // K3 takes `required`; the K2 models answer an error for it.
            Kind::Moonshot => {
                if req.tool_choice == Some(ToolChoice::Required) && !model.starts_with("kimi-k3") {
                    obj.insert("tool_choice".into(), auto());
                }
            }
            // Only `auto`. `none` means no tool may be called, so the tools are left out.
            Kind::Zhipu => {
                if req.tool_choice == Some(ToolChoice::None) {
                    obj.remove("tools");
                    obj.remove("tool_choice");
                } else if forced {
                    obj.insert("tool_choice".into(), auto());
                }
            }
            Kind::MiniMax => {
                if forced {
                    obj.insert("tool_choice".into(), auto());
                }
            }
        }
    }

    /// Reasoning. The client's `reasoning_effort` (`none`, `minimal`, `low`, `medium`, `high`)
    /// is mapped to what each vendor calls it. The router does not hand reasoning text to the
    /// client, so it cannot be sent back on the next turn either; where a vendor refuses a tool
    /// conversation without it (DeepSeek, a 400), thinking is switched off for requests with tools.
    fn adapt_thinking(
        &self,
        obj: &mut serde_json::Map<String, Value>,
        req: &NormalizedRequest,
        model: &str,
        has_tools: bool,
    ) {
        let effort = req.reasoning_effort.as_deref();
        let off = matches!(effort, Some("none" | "minimal"));
        match self.kind {
            Kind::DeepSeek => {
                if has_tools || off {
                    obj.insert("thinking".into(), json!({ "type": "disabled" }));
                } else if let Some(e) = effort {
                    // `medium` is taken and read as `high`.
                    obj.insert("reasoning_effort".into(), json!(e));
                }
            }
            // Thinking is on by default in the hybrid models (Qwen 3.5 and later), where JSON
            // output is refused while it is on. A model without the switch refuses the field.
            Kind::Qwen => {
                let hybrid = model.starts_with("qwen4") || model.starts_with("qwen3.");
                if hybrid && (off || req.response_format.is_some()) {
                    obj.insert("enable_thinking".into(), json!(false));
                }
            }
            // K3 always reasons; only its depth can be set (`low`, `high`, `max`).
            Kind::Moonshot => {
                if model.starts_with("kimi-k3")
                    && let Some(e) = effort
                {
                    let level = if matches!(e, "medium" | "high") {
                        "high"
                    } else {
                        "low"
                    };
                    obj.insert("reasoning_effort".into(), json!(level));
                }
            }
            // The Flash models cannot switch it off.
            Kind::Zhipu => {
                if off && !model.contains("flash") {
                    obj.insert("thinking".into(), json!({ "type": "disabled" }));
                }
            }
            Kind::MiniMax => {
                // Reasoning in its own field, never as `<think>` text inside the answer.
                obj.insert("reasoning_split".into(), json!(true));
                if let Some(e) = effort {
                    let level = if off { "low" } else { e };
                    obj.insert("reasoning_effort".into(), json!(level));
                }
            }
        }
    }

    /// JSON answers. Only Kimi documents `json_schema` with `strict`; the others get
    /// `json_object` and the schema as an instruction. DeepSeek and Model Studio also want the
    /// word "json" somewhere in the prompt, so the instruction is added when it is missing.
    fn adapt_json(&self, obj: &mut serde_json::Map<String, Value>, req: &NormalizedRequest) {
        let Some(format) = &req.response_format else {
            return;
        };
        let is_schema = matches!(format, super::ResponseFormat::JsonSchema { .. });
        let downgrade = is_schema && self.kind != Kind::Moonshot;
        if downgrade {
            obj.insert("response_format".into(), json!({ "type": "json_object" }));
        }
        if downgrade || !mentions_json(req) {
            add_system_text(obj, &format.instruction());
        }
    }

    /// An error answer (a status that is not 2xx) as the provider error it is.
    pub fn error(
        &self,
        status: StatusCode,
        retry_after_secs: Option<u64>,
        body: &Value,
    ) -> ProviderError {
        if let Some(e) = self.body_error(body) {
            tracing::warn!(
                target: "graphrt_router::provider",
                provider = self.id,
                status = status.as_u16(),
                "provider answered with an error"
            );
            return e;
        }
        let message = error_object(body)["message"]
            .as_str()
            .unwrap_or("the provider rejected the request");
        error_for_status(status, retry_after_secs, message.to_owned())
    }

    /// What the vendor's own error code says when the HTTP status alone would mislead: an
    /// account out of credit comes as a 429 (Kimi, Z.ai), a 400 or a 403 (Model Studio), and
    /// none of them is a rate limit or the caller's mistake.
    fn account_or_load(&self, code: &str, kind: &str, message: &str) -> Option<ProviderError> {
        let m = message.to_ascii_lowercase();
        let no_credit = m.contains("insufficient balance")
            || match self.kind {
                Kind::DeepSeek | Kind::MiniMax => false,
                Kind::Qwen => {
                    code == "Arrearage"
                        || kind == "Arrearage"
                        || code.contains("FreeTierOnly")
                        || m.contains("account is in good standing")
                        || m.contains("overdue payment")
                }
                Kind::Moonshot => kind == "exceeded_current_quota_error",
                // 1113 no balance; 1308 to 1321 a plan or its quota is used up or expired.
                Kind::Zhipu => matches!(
                    code,
                    "1113"
                        | "1308"
                        | "1309"
                        | "1310"
                        | "1314"
                        | "1316"
                        | "1317"
                        | "1318"
                        | "1319"
                        | "1320"
                        | "1321"
                ),
            };
        if no_credit {
            return Some(ProviderError::Unavailable("billing"));
        }
        let overloaded = match self.kind {
            Kind::Moonshot => kind == "engine_overloaded_error",
            Kind::Zhipu => code == "1305",
            _ => false,
        };
        overloaded.then_some(ProviderError::Unavailable("upstream"))
    }

    /// An error that came inside a body: `base_resp` of MiniMax (also with status 200), or the
    /// `error` object of a stream chunk. `None` when the body carries no such error.
    pub fn body_error(&self, body: &Value) -> Option<ProviderError> {
        if let Some(code) = body["base_resp"]["status_code"].as_i64()
            && code != 0
        {
            let message = body["base_resp"]["status_msg"]
                .as_str()
                .unwrap_or("the provider rejected the request")
                .to_owned();
            return Some(match code {
                1008 => ProviderError::Unavailable("billing"),
                1004 => ProviderError::Auth,
                1002 | 1039 | 1041 | 2045 | 2046 => ProviderError::RateLimited {
                    retry_after_secs: None,
                },
                1000 | 1001 | 1013 | 1024 | 1033 => ProviderError::Unavailable("upstream"),
                2022 => ProviderError::Rejected {
                    status: 404,
                    message,
                },
                _ => ProviderError::Rejected {
                    status: 400,
                    message,
                },
            });
        }
        let err = error_object(body);
        self.account_or_load(
            &as_code(&err["code"]),
            err["type"].as_str().unwrap_or(""),
            err["message"].as_str().unwrap_or(""),
        )
    }
}

/// Where a body keeps its error: the OpenAI `error` object, or the top level (Model Studio's own
/// shape, `{"code", "message"}`).
fn error_object(body: &Value) -> &Value {
    match body.get("error") {
        Some(e) if e.is_object() => e,
        _ => body,
    }
}

/// Whether the system prompt or a message says "json".
fn mentions_json(req: &NormalizedRequest) -> bool {
    let has = |t: &str| t.to_ascii_lowercase().contains("json");
    req.system.as_deref().is_some_and(has) || req.messages.iter().any(|m| has(&m.text))
}

/// Add a line to the system message of an OpenAI body, or start one.
fn add_system_text(obj: &mut serde_json::Map<String, Value>, text: &str) {
    let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let first_system = messages
        .first()
        .filter(|m| m["role"] == "system")
        .and_then(|m| m["content"].as_str())
        .map(str::to_owned);
    match first_system {
        Some(existing) => {
            messages[0]["content"] = json!(format!("{existing}\n\n{text}"));
        }
        None => messages.insert(0, json!({ "role": "system", "content": text })),
    }
}

/// `detail` of a picture is OpenAI's: only `low` and `high` mean the same everywhere.
fn strip_image_detail(obj: &mut serde_json::Map<String, Value>) {
    let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for part in messages
        .iter_mut()
        .filter_map(|m| m["content"].as_array_mut())
        .flatten()
    {
        if let Some(image) = part
            .get_mut("image_url")
            .and_then(Value::as_object_mut)
            .filter(|i| {
                !matches!(
                    i.get("detail").and_then(Value::as_str),
                    Some("low" | "high")
                )
            })
        {
            image.remove("detail");
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::provider::{NormMessage, ResponseFormat, Role, ToolDef};

    fn v(id: &str) -> &'static Vendor {
        vendor(id).expect("vendor")
    }

    fn req(model: &str) -> NormalizedRequest {
        NormalizedRequest {
            model: model.into(),
            system: Some("be brief".into()),
            messages: vec![NormMessage::text(Role::User, "hello")],
            max_tokens: 50,
            temperature: Some(0.5),
            top_p: Some(0.9),
            stop: vec!["A".into(), "B".into()],
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: Some(7),
            reasoning_effort: None,
            response_format: None,
            cache: Default::default(),
        }
    }

    fn with_tools(mut r: NormalizedRequest, choice: Option<ToolChoice>) -> NormalizedRequest {
        r.tools = vec![ToolDef {
            name: "lookup".into(),
            description: None,
            parameters: json!({"type": "object"}),
        }];
        r.tool_choice = choice;
        r.parallel_tool_calls = Some(false);
        r
    }

    /// The body the OpenAI adapter would build, cut down to what `adapt` touches.
    fn body(r: &NormalizedRequest) -> Value {
        let mut b = json!({
            "model": r.model,
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hello"}
            ],
            "max_completion_tokens": r.max_tokens,
            "temperature": 0.5, "top_p": 0.9, "stop": ["A", "B"], "seed": 7,
        });
        if !r.tools.is_empty() {
            b["tools"] = json!([{"type": "function", "function": {"name": "lookup"}}]);
            b["parallel_tool_calls"] = json!(false);
            b["tool_choice"] = match &r.tool_choice {
                Some(ToolChoice::Required) => json!("required"),
                Some(ToolChoice::None) => json!("none"),
                Some(ToolChoice::Named(n)) => {
                    json!({"type": "function", "function": {"name": n}})
                }
                _ => json!("auto"),
            };
        }
        if r.response_format.is_some() {
            b["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "x"}});
        }
        b
    }

    fn adapted(id: &str, r: &NormalizedRequest) -> Value {
        let mut b = body(r);
        v(id).adapt(&mut b, r);
        b
    }

    #[test]
    fn every_vendor_has_its_models_and_no_name_belongs_to_two() {
        for vendor in &VENDORS {
            assert!(!vendor.models.is_empty(), "{}", vendor.id);
            assert!(vendor.base_url.starts_with("https://"), "{}", vendor.id);
            for m in vendor.models {
                assert!(vendor.supports(m.id), "{} {}", vendor.id, m.id);
                let owners = VENDORS.iter().filter(|o| o.supports(m.id)).count();
                assert_eq!(owners, 1, "{}", m.id);
                assert!(valid_model_name(m.id), "{}", m.id);
            }
        }
        // Not the names of the other providers, nor a bare prefix.
        for other in [
            "gpt-5.6-luna",
            "claude-opus-5-5",
            "gemini-3.1-pro-preview",
            "azure/glm",
            "o3-mini",
            "glm-",
            "graphrt-auto",
        ] {
            assert!(vendor_of_model(other).is_none(), "{other}");
        }
        assert_eq!(vendor_of_model("GLM-5.4").map(|v| v.id), Some("zhipu"));
        assert_eq!(vendor_of_model("minimax-m4").map(|v| v.id), Some("minimax"));
        assert_eq!(vendor_of_model("kimi-k4").map(|v| v.id), Some("moonshot"));
        assert!(!valid_model_name("qwen4-max; drop"));
        assert!(!valid_model_name("deepseek-/../x"));
    }

    #[test]
    fn vision_follows_the_catalog_then_the_name() {
        let reads = |id: &str, m: &str| v(id).images(m) == ImageSupport::InlineAndUrl;
        assert!(reads("deepseek", "deepseek-flash"));
        assert!(!reads("deepseek", "deepseek-v4-pro"));
        assert!(reads("zhipu", "GLM-5.4"));
        assert!(!reads("zhipu", "glm-5.3"));
        assert!(reads("zhipu", "glm-4.6v"));
        assert!(reads("qwen", "qwen3-vl-plus"));
        assert!(!reads("qwen", "qwen3-coder-plus"));
        assert!(reads("moonshot", "kimi-k3.2"));
        assert!(!reads("moonshot", "kimi-k2.7-code"));
        assert!(reads("minimax", "MiniMax-M4"));
    }

    #[test]
    fn the_output_limit_and_sampling_fields_follow_each_vendor() {
        let d = adapted("deepseek", &req("deepseek-flash"));
        assert_eq!(d["max_tokens"], 50);
        assert!(d.get("max_completion_tokens").is_none());
        assert_eq!(d["temperature"], 0.5);
        assert!(d.get("seed").is_none());

        let q = adapted("qwen", &req("qwen4-max"));
        assert_eq!(q["max_tokens"], 50);
        assert_eq!(q["seed"], 7);

        let k = adapted("moonshot", &req("kimi-k3.1-pro"));
        assert_eq!(k["max_completion_tokens"], 50);
        assert!(k.get("temperature").is_none() && k.get("top_p").is_none());

        let z = adapted("zhipu", &req("glm-5.4"));
        assert_eq!(z["max_tokens"], 50);
        assert_eq!(z["stop"], json!(["A"]));

        let m = adapted("minimax", &req("MiniMax-M4"));
        assert_eq!(m["max_completion_tokens"], 50);
        assert!(m.get("temperature").is_none());
        assert_eq!(m["reasoning_split"], true);
    }

    #[test]
    fn deepseek_does_not_think_in_a_tool_conversation() {
        let plain = adapted("deepseek", &req("deepseek-v4-pro"));
        assert!(plain.get("thinking").is_none());
        let mut effort = req("deepseek-v4-pro");
        effort.reasoning_effort = Some("low".into());
        assert_eq!(adapted("deepseek", &effort)["reasoning_effort"], "low");
        effort.reasoning_effort = Some("none".into());
        assert_eq!(
            adapted("deepseek", &effort)["thinking"],
            json!({"type": "disabled"})
        );

        let mut tools = with_tools(req("deepseek-v4-pro"), Some(ToolChoice::Required));
        tools.reasoning_effort = Some("high".into());
        let t = adapted("deepseek", &tools);
        assert_eq!(t["thinking"], json!({"type": "disabled"}));
        assert!(t.get("reasoning_effort").is_none());
        assert_eq!(t["tool_choice"], "required");
        assert!(t.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn a_tool_choice_the_vendor_refuses_becomes_one_it_takes() {
        let required = |m: &str| with_tools(req(m), Some(ToolChoice::Required));
        assert_eq!(
            adapted("qwen", &required("qwen4-max"))["tool_choice"],
            "auto"
        );
        assert_eq!(
            adapted("qwen", &required("qwen4-max"))["parallel_tool_calls"],
            false
        );
        assert_eq!(
            adapted("moonshot", &required("kimi-k3"))["tool_choice"],
            "required"
        );
        assert_eq!(
            adapted("moonshot", &required("kimi-k2.6"))["tool_choice"],
            "auto"
        );
        assert_eq!(
            adapted("minimax", &required("MiniMax-M4"))["tool_choice"],
            "auto"
        );
        let named = with_tools(req("glm-5.4"), Some(ToolChoice::Named("lookup".into())));
        assert_eq!(adapted("zhipu", &named)["tool_choice"], "auto");
        let none = adapted("zhipu", &with_tools(req("glm-5.4"), Some(ToolChoice::None)));
        assert!(none.get("tools").is_none() && none.get("tool_choice").is_none());
        // A named call is kept where the vendor takes it.
        let named = with_tools(req("qwen4-max"), Some(ToolChoice::Named("lookup".into())));
        assert_eq!(
            adapted("qwen", &named)["tool_choice"]["function"]["name"],
            "lookup"
        );
    }

    #[test]
    fn reasoning_effort_is_said_in_the_words_of_each_vendor() {
        let effort = |m: &str, e: &str| {
            let mut r = req(m);
            r.reasoning_effort = Some(e.into());
            r
        };
        let q = adapted("qwen", &effort("qwen4-max", "none"));
        assert_eq!(q["enable_thinking"], false);
        // A model without the switch is not sent it.
        assert!(
            adapted("qwen", &effort("qwen3-coder-plus", "none"))
                .get("enable_thinking")
                .is_none()
        );
        assert!(
            adapted("qwen", &effort("qwen4-max", "high"))
                .get("enable_thinking")
                .is_none()
        );
        assert_eq!(
            adapted("moonshot", &effort("kimi-k3", "medium"))["reasoning_effort"],
            "high"
        );
        assert_eq!(
            adapted("moonshot", &effort("kimi-k3", "minimal"))["reasoning_effort"],
            "low"
        );
        assert!(
            adapted("moonshot", &effort("kimi-k2.6", "high"))
                .get("reasoning_effort")
                .is_none()
        );
        assert_eq!(
            adapted("zhipu", &effort("glm-5.4", "none"))["thinking"],
            json!({"type": "disabled"})
        );
        assert!(
            adapted("zhipu", &effort("glm-5.3-flash", "none"))
                .get("thinking")
                .is_none()
        );
        assert_eq!(
            adapted("minimax", &effort("MiniMax-M4", "none"))["reasoning_effort"],
            "low"
        );
    }

    #[test]
    fn a_json_schema_becomes_json_object_with_the_schema_as_an_instruction() {
        let mut r = req("deepseek-flash");
        r.response_format = Some(ResponseFormat::JsonSchema {
            name: "x".into(),
            schema: json!({"type": "object"}),
            strict: true,
        });
        let d = adapted("deepseek", &r);
        assert_eq!(d["response_format"], json!({"type": "json_object"}));
        let system = d["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with("be brief\n\n"), "{system}");
        assert!(system.contains("JSON schema"), "{system}");

        // Kimi takes the schema as it is, and still gets the word "json" in the prompt.
        r.model = "kimi-k3".into();
        let k = adapted("moonshot", &r);
        assert_eq!(k["response_format"]["type"], "json_schema");
        assert!(
            k["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("JSON")
        );

        // Model Studio refuses JSON output while thinking.
        r.model = "qwen4-max".into();
        assert_eq!(adapted("qwen", &r)["enable_thinking"], false);

        // A prompt that already says json is left alone.
        let mut said = req("deepseek-flash");
        said.system = Some("answer in json".into());
        said.response_format = Some(ResponseFormat::JsonObject);
        let mut b = body(&said);
        b["messages"][0]["content"] = json!("answer in json");
        v("deepseek").adapt(&mut b, &said);
        assert_eq!(b["messages"][0]["content"], "answer in json");
    }

    #[test]
    fn a_system_message_is_started_when_there_is_none() {
        let mut obj = json!({"messages": [{"role": "user", "content": "hi"}]});
        add_system_text(obj.as_object_mut().unwrap(), "say json");
        assert_eq!(
            obj["messages"][0],
            json!({"role": "system", "content": "say json"})
        );
        assert_eq!(obj["messages"][1]["role"], "user");
    }

    #[test]
    fn image_detail_is_kept_only_when_it_means_the_same() {
        let mut obj = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "what"},
            {"type": "image_url", "image_url": {"url": "https://x/a.png", "detail": "auto"}},
            {"type": "image_url", "image_url": {"url": "https://x/b.png", "detail": "low"}}
        ]}]});
        strip_image_detail(obj.as_object_mut().unwrap());
        let parts = &obj["messages"][0]["content"];
        assert!(parts[1]["image_url"].get("detail").is_none());
        assert_eq!(parts[1]["image_url"]["url"], "https://x/a.png");
        assert_eq!(parts[2]["image_url"]["detail"], "low");
    }

    #[test]
    fn an_account_out_of_credit_is_the_provider_unavailable_for_every_vendor() {
        let billing = |id: &str, status: u16, body: Value| {
            let status = StatusCode::from_u16(status).unwrap();
            let err = v(id).error(status, None, &body);
            assert!(
                matches!(err, ProviderError::Unavailable("billing")),
                "{id} {status} {body}: {err:?}"
            );
        };
        billing(
            "deepseek",
            402,
            json!({"error": {"message": "Insufficient Balance", "type": "unknown_error"}}),
        );
        billing(
            "qwen",
            400,
            json!({"error": {"code": "Arrearage", "type": "Arrearage",
                "message": "Access denied, please make sure your account is in good standing."}}),
        );
        billing(
            "qwen",
            403,
            json!({"error": {"code": "AllocationQuota.FreeTierOnly",
                "message": "The free tier of the model has been exhausted."}}),
        );
        billing(
            "moonshot",
            429,
            json!({"error": {"type": "exceeded_current_quota_error",
                "message": "Account balance is insufficient or the account has been disabled"}}),
        );
        billing(
            "zhipu",
            429,
            json!({"error": {"code": "1113",
                "message": "Insufficient balance or no resource package. Please recharge."}}),
        );
        billing(
            "zhipu",
            429,
            json!({"error": {"code": 1309, "message": "Your GLM Coding Plan package has expired"}}),
        );
        billing(
            "minimax",
            200,
            json!({"base_resp": {"status_code": 1008, "status_msg": "insufficient balance"}}),
        );
    }

    #[test]
    fn the_other_errors_keep_their_usual_meaning() {
        let of = |id: &str, status: u16, body: Value| {
            v(id).error(StatusCode::from_u16(status).unwrap(), Some(3), &body)
        };
        assert!(matches!(
            of(
                "moonshot",
                429,
                json!({"error": {"type": "rate_limit_reached_error", "message": "RPM"}})
            ),
            ProviderError::RateLimited {
                retry_after_secs: Some(3)
            }
        ));
        assert!(matches!(
            of(
                "moonshot",
                429,
                json!({"error": {"type": "engine_overloaded_error", "message": "busy"}})
            ),
            ProviderError::Unavailable("upstream")
        ));
        assert!(matches!(
            of(
                "zhipu",
                429,
                json!({"error": {"code": "1302", "message": "Rate limit reached"}})
            ),
            ProviderError::RateLimited { .. }
        ));
        assert!(matches!(
            of(
                "zhipu",
                429,
                json!({"error": {"code": "1305", "message": "overloaded"}})
            ),
            ProviderError::Unavailable("upstream")
        ));
        assert!(matches!(
            of(
                "deepseek",
                401,
                json!({"error": {"message": "Authentication Fails"}})
            ),
            ProviderError::Auth
        ));
        assert!(matches!(
            of(
                "qwen",
                400,
                json!({"error": {"code": "InvalidParameter", "message": "bad"}})
            ),
            ProviderError::Rejected { status: 400, .. }
        ));
        assert!(matches!(
            of("deepseek", 503, json!({})),
            ProviderError::Unavailable("upstream")
        ));
        // MiniMax says it in the body, whatever the status.
        let mm = |code: i64| {
            v("minimax").body_error(&json!({"base_resp": {"status_code": code, "status_msg": "x"}}))
        };
        assert!(mm(0).is_none());
        assert!(matches!(mm(1004), Some(ProviderError::Auth)));
        assert!(matches!(mm(1002), Some(ProviderError::RateLimited { .. })));
        assert!(matches!(
            mm(1033),
            Some(ProviderError::Unavailable("upstream"))
        ));
        assert!(matches!(
            mm(2013),
            Some(ProviderError::Rejected { status: 400, .. })
        ));
        assert!(v("minimax").body_error(&json!({"choices": []})).is_none());
        // Model Studio's own error shape, and an answer that is no error at all.
        assert!(matches!(
            of(
                "qwen",
                400,
                json!({"code": "Arrearage", "message": "Access denied"})
            ),
            ProviderError::Unavailable("billing")
        ));
        for id in ["deepseek", "qwen", "moonshot", "zhipu", "minimax"] {
            let fine = json!({"choices": [{"message": {"content": "insufficient balance"}}]});
            assert!(v(id).body_error(&fine).is_none(), "{id}");
        }
    }
}
