//! Google Gemini adapter, for both of Google's addresses of the same models.
//!
//! - **Vertex AI** (Google Cloud, `aiplatform.googleapis.com`): where the router's own calls go
//!   when `VERTEX_PROJECT` is set. They are billed to that project and Google does not learn from
//!   them. The router signs in as a service account (`provider/google.rs`), there is no key.
//! - **Gemini API** (AI Studio, `generativelanguage.googleapis.com`): a caller's own key always
//!   goes here, and so does the router's own `GEMINI_API_KEY` when Vertex AI is not set up. Use
//!   a key from a paid project: Google reads and learns from prompts sent on the free tier.
//!
//! The request and the answer have the same shape on both.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::google::GoogleTokens;
use super::sse::SseDecoder;
use super::stream::{
    ToolIndexer, error_for_status, is_billing_message, retry_after, spawn_stream, transport_error,
};
use super::{
    Credentials, EventStream, FinishReason, ImageSource, ImageSupport, NormMessage,
    NormalizedRequest, NormalizedResponse, Provider, ProviderError, ResponseFormat, Role, Segment,
    StreamEvent, ToolCall, ToolCallDelta, ToolChoice, Usage,
};

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Vertex AI in one project and location, and how the router signs in there.
#[derive(Debug)]
pub struct Vertex {
    /// Up to and including `/publishers/google`.
    base_url: String,
    tokens: GoogleTokens,
}

impl Vertex {
    /// `location` is `global` or a region such as `asia-southeast1`. `origin` replaces
    /// `https://aiplatform.googleapis.com` (or the region's own host), for a test server.
    pub fn new(project: &str, location: &str, origin: Option<&str>, tokens: GoogleTokens) -> Self {
        let origin = match origin {
            Some(o) => o.trim_end_matches('/').to_owned(),
            None if location == "global" => "https://aiplatform.googleapis.com".to_owned(),
            None => format!("https://{location}-aiplatform.googleapis.com"),
        };
        Self {
            base_url: format!(
                "{origin}/v1/projects/{project}/locations/{location}/publishers/google"
            ),
            tokens,
        }
    }
}

pub struct GeminiProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
    vertex: Option<Vertex>,
}

/// Where one call goes and what signs it.
enum Target<'a> {
    /// The Gemini API with a key: the caller's, else the router's.
    Studio(&'a str),
    /// Vertex AI with the router's access token.
    Vertex(&'a Vertex, String),
}

impl GeminiProvider {
    /// `base_url` has no trailing path, for example `https://generativelanguage.googleapis.com`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
            vertex: None,
        })
    }

    /// The router's own calls go to Vertex AI instead of the Gemini API.
    #[must_use]
    pub fn with_vertex(mut self, vertex: Vertex) -> Self {
        self.vertex = Some(vertex);
        self
    }

    /// A caller's key is a Gemini API key, so it goes to the Gemini API. Without one the call
    /// is the router's: Vertex AI when it is set up, else the router's Gemini API key.
    async fn target<'a>(&'a self, creds: &'a Credentials) -> Result<Target<'a>, ProviderError> {
        if let Some(key) = creds.api_key.as_deref() {
            return Ok(Target::Studio(key));
        }
        if let Some(vertex) = &self.vertex {
            let token = vertex
                .tokens
                .token(&self.http)
                .await
                .ok_or(ProviderError::Unavailable("credentials"))?;
            return Ok(Target::Vertex(vertex, token));
        }
        self.api_key
            .as_deref()
            .map(Target::Studio)
            .ok_or(ProviderError::NotConfigured)
    }

    async fn send(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
        stream: bool,
    ) -> Result<reqwest::Response, ProviderError> {
        let target = self.target(creds).await?;
        let method = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let mut builder = match &target {
            Target::Studio(key) => self
                .http
                .post(format!(
                    "{}/v1beta/models/{}:{method}",
                    self.base_url, req.model
                ))
                // In a header, not the query string, so the key never lands in a URL log.
                .header("x-goog-api-key", *key),
            Target::Vertex(vertex, token) => self
                .http
                .post(format!("{}/models/{}:{method}", vertex.base_url, req.model))
                .bearer_auth(token),
        }
        .json(&request_body(req)?);
        if !stream {
            builder = builder.timeout(Duration::from_secs(300));
        }
        let res = builder.send().await.map_err(|e| transport_error(&e))?;
        if res.status().is_success() {
            return Ok(res);
        }
        let status = res.status();
        let retry = retry_after(&res);
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if let (Target::Vertex(vertex, _), 401) = (&target, status.as_u16()) {
            // The token was refused (revoked, or the clock): the next call asks for a new one.
            vertex.tokens.forget().await;
        }
        // Google answers a bad key with a 400, not a 401.
        let bad_key = body["error"]["details"]
            .as_array()
            .is_some_and(|d| d.iter().any(|x| x["reason"] == "API_KEY_INVALID"));
        if bad_key {
            return Err(ProviderError::Auth);
        }
        let message = body["error"]["message"]
            .as_str()
            .unwrap_or("the provider rejected the request")
            .to_owned();
        Err(error_for_status(status, retry, message))
    }
}

/// Gemini gives its calls no id. The router makes one (`gm_<uuid>`), and when Gemini sent a
/// `thoughtSignature` with the call, the signature rides in the id after a dot: Gemini 3
/// wants it back with the call in the next turn, and the OpenAI shape has no field for it.
pub(crate) const CALL_ID_PREFIX: &str = "gm_";

fn call_id(signature: Option<&str>) -> String {
    let base = format!("{CALL_ID_PREFIX}{}", uuid::Uuid::new_v4().simple());
    match signature.filter(|s| !s.is_empty()) {
        Some(sig) => format!("{base}.{sig}"),
        None => base,
    }
}

/// A call id made by `call_id` without the signature: `gm_<uuid>`, still unique. For every
/// provider but Gemini, which has no use for the signature and may refuse a long id. Applied to
/// a call and to its result alike, so they still match. Any other id is returned as it is.
#[must_use]
pub fn without_signature(id: &str) -> &str {
    match id
        .strip_prefix(CALL_ID_PREFIX)
        .and_then(|rest| rest.split_once('.'))
    {
        Some((uuid, _)) => &id[..CALL_ID_PREFIX.len() + uuid.len()],
        None => id,
    }
}

/// The signature carried in a call id made by `call_id`.
fn signature_of(id: &str) -> Option<&str> {
    id.strip_prefix(CALL_ID_PREFIX)?
        .split_once('.')
        .map(|(_, sig)| sig)
        .filter(|s| !s.is_empty())
}

/// A JSON Schema the router could not put in Gemini's shape. It reaches the caller as a 400
/// that names the place (`path`) and the keyword, instead of going to Gemini as it is.
#[derive(Debug, PartialEq, Eq)]
struct SchemaError {
    path: String,
    reason: String,
}

impl SchemaError {
    fn new(path: &str, reason: impl Into<String>) -> Self {
        Self {
            path: path.to_owned(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (at {})", self.reason, self.path)
    }
}

impl From<SchemaError> for ProviderError {
    fn from(e: SchemaError) -> Self {
        ProviderError::Rejected {
            status: 400,
            message: format!("the JSON schema cannot be sent to Gemini: {e}"),
        }
    }
}

/// Keys Gemini answers 400 to and that mean nothing for the answer: dropped.
const DROPPED_KEYS: &[&str] = &["$schema", "$id", "additionalProperties", "strict"];

/// Keywords with no Gemini form at all. Dropping them would loosen the schema without telling
/// the caller, and sending them gets a 400 from Gemini, so the router refuses first.
const UNSUPPORTED_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "not",
    "if",
    "then",
    "else",
    "patternProperties",
    "prefixItems",
    "propertyNames",
    "contains",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedProperties",
    "unevaluatedItems",
];

/// Keys that describe a schema without constraining a value. A union of several types may carry
/// these next to its `type` list.
const ANNOTATION_KEYS: &[&str] = &["description", "title", "default", "example", "examples"];

/// Gemini takes an OpenAPI subset of JSON schema (`Schema` of the Gemini API: one `type` name,
/// `nullable`, `anyOf`, no `oneOf`, `const` or `$ref`). A JSON Schema that is valid but written
/// another way is rewritten:
///
/// - `type: [x, "null"]` is `type: x` and `nullable: true`;
/// - `type: [x, y]` is `anyOf` of `{type: x}` and `{type: y}` (`nullable` on each with null);
/// - `anyOf` / `oneOf` with a `{type: "null"}` member loses that member and is `nullable`
///   (a single member left is merged into the schema, several stay an `anyOf`);
/// - `oneOf` is `anyOf`, `allOf` of one schema is that schema, a string `const` is a one value `enum`.
///
/// What cannot be written for Gemini (see `UNSUPPORTED_KEYS`, a `type` of only `null`, several
/// schemas in `allOf`, a key in both the schema and the member merged into it) is an error.
fn gemini_schema(schema: &Value) -> Result<Value, SchemaError> {
    translate_schema(schema, "$")
}

fn translate_schema(schema: &Value, path: &str) -> Result<Value, SchemaError> {
    let Value::Object(map) = schema else {
        // `true` / `false` and the like are valid JSON Schema, but nothing Gemini can use.
        return Err(SchemaError::new(path, "a schema must be an object"));
    };
    if let Some(key) = UNSUPPORTED_KEYS.iter().find(|k| map.contains_key(**k)) {
        return Err(SchemaError::new(
            path,
            format!("`{key}` has no form in Gemini's schema"),
        ));
    }
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        let key = key.as_str();
        if DROPPED_KEYS.contains(&key) {
            continue;
        }
        match key {
            // Handled below.
            "type" | "anyOf" | "oneOf" | "allOf" | "const" => {}
            "properties" => {
                let props = value
                    .as_object()
                    .ok_or_else(|| SchemaError::new(path, "`properties` must be an object"))?;
                let mut translated = serde_json::Map::new();
                // The names are the caller's: only the schemas under them are translated.
                for (name, sub) in props {
                    let sub_path = format!("{path}.properties.{name}");
                    translated.insert(name.clone(), translate_schema(sub, &sub_path)?);
                }
                out.insert(key.to_owned(), Value::Object(translated));
            }
            "items" => {
                if value.is_array() {
                    return Err(SchemaError::new(
                        path,
                        "`items` as a list (a tuple) has no form in Gemini's schema",
                    ));
                }
                out.insert(
                    key.to_owned(),
                    translate_schema(value, &format!("{path}.items"))?,
                );
            }
            _ => {
                out.insert(key.to_owned(), value.clone());
            }
        }
    }

    let mut nullable = false;
    if let Some(value) = map.get("type") {
        nullable |= apply_type(value, map, &mut out, path)?;
    }
    if let Some(value) = map.get("const") {
        let Value::String(_) = value else {
            return Err(SchemaError::new(
                path,
                "`const` is only supported for a string (Gemini's enum holds strings)",
            ));
        };
        if map.contains_key("enum") {
            return Err(SchemaError::new(path, "`const` together with `enum`"));
        }
        out.insert("enum".into(), Value::Array(vec![value.clone()]));
    }
    if let Some(value) = map.get("allOf") {
        let members = members(value, "allOf", path)?;
        let [only] = members else {
            return Err(SchemaError::new(
                path,
                "`allOf` of several schemas has no form in Gemini's schema",
            ));
        };
        let merged = translate_schema(only, &format!("{path}.allOf[0]"))?;
        merge_into(&mut out, merged, path)?;
    }
    let union_key = match (map.contains_key("anyOf"), map.contains_key("oneOf")) {
        (true, true) => {
            return Err(SchemaError::new(path, "both `anyOf` and `oneOf`"));
        }
        (true, false) => Some("anyOf"),
        (false, true) => Some("oneOf"),
        (false, false) => None,
    };
    if let Some(union_key) = union_key {
        let value = map.get(union_key).unwrap_or(&Value::Null);
        let mut kept = Vec::new();
        for (i, member) in members(value, union_key, path)?.iter().enumerate() {
            if is_null_schema(member) {
                nullable = true;
                continue;
            }
            kept.push(translate_schema(
                member,
                &format!("{path}.{union_key}[{i}]"),
            )?);
        }
        match kept.len() {
            0 => {
                return Err(SchemaError::new(
                    path,
                    format!("`{union_key}` of only null"),
                ));
            }
            1 => {
                if let Some(only) = kept.pop() {
                    merge_into(&mut out, only, path)?;
                }
            }
            _ => {
                if out.contains_key("anyOf") {
                    return Err(SchemaError::new(path, "a union next to another union"));
                }
                out.insert("anyOf".into(), Value::Array(kept));
            }
        }
    }
    if nullable {
        mark_nullable(&mut out);
    }
    Ok(Value::Object(out))
}

/// Writes the `type` of a schema into `out`. Returns whether null was one of the types.
fn apply_type(
    value: &Value,
    map: &serde_json::Map<String, Value>,
    out: &mut serde_json::Map<String, Value>,
    path: &str,
) -> Result<bool, SchemaError> {
    let names: Vec<&str> = match value {
        Value::String(s) => vec![s.as_str()],
        Value::Array(list) => list
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| SchemaError::new(path, "`type` holds something but names"))
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(SchemaError::new(
                path,
                "`type` must be a name or a list of names",
            ));
        }
    };
    let has_null = names.contains(&"null");
    let mut rest: Vec<&str> = Vec::new();
    for name in names.iter().filter(|n| **n != "null") {
        if !rest.contains(name) {
            rest.push(name);
        }
    }
    match rest.as_slice() {
        [] => Err(SchemaError::new(
            path,
            "`type` of only null has no form in Gemini's schema",
        )),
        [one] => {
            out.insert("type".into(), json!(one));
            Ok(has_null)
        }
        several => {
            // Which keyword belongs to which type is not known, so only a union that
            // constrains nothing else is translated.
            let constrained = out
                .keys()
                .find(|k| !ANNOTATION_KEYS.contains(&k.as_str()) && k.as_str() != "nullable");
            if let Some(key) = constrained {
                return Err(SchemaError::new(
                    path,
                    format!(
                        "`type` of several types together with `{key}` has no form in Gemini's schema"
                    ),
                ));
            }
            if map.contains_key("anyOf") || map.contains_key("oneOf") {
                return Err(SchemaError::new(path, "a `type` list next to a union"));
            }
            let branches: Vec<Value> = several
                .iter()
                .map(|t| {
                    let mut branch = serde_json::Map::new();
                    branch.insert("type".into(), json!(t));
                    if has_null {
                        branch.insert("nullable".into(), json!(true));
                    }
                    Value::Object(branch)
                })
                .collect();
            out.insert("anyOf".into(), Value::Array(branches));
            Ok(false)
        }
    }
}

fn members<'a>(value: &'a Value, key: &str, path: &str) -> Result<&'a [Value], SchemaError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| SchemaError::new(path, format!("`{key}` must be a list of schemas")))
}

/// `{type: "null"}`, or a `type` list of only null.
fn is_null_schema(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(s)) => s == "null",
        Some(Value::Array(list)) => !list.is_empty() && list.iter().all(|t| t == "null"),
        _ => false,
    }
}

/// Nullable on the schema, and on each member of its `anyOf` (a union with null is each member
/// or null, and Gemini has no null type to put in the list).
fn mark_nullable(out: &mut serde_json::Map<String, Value>) {
    out.insert("nullable".into(), json!(true));
    if let Some(Value::Array(branches)) = out.get_mut("anyOf") {
        for branch in branches {
            if let Some(b) = branch.as_object_mut() {
                b.insert("nullable".into(), json!(true));
            }
        }
    }
}

/// Puts the keys of `member` into `out`. A key both have is a conflict, except an annotation,
/// where the outer schema's own words stay.
fn merge_into(
    out: &mut serde_json::Map<String, Value>,
    member: Value,
    path: &str,
) -> Result<(), SchemaError> {
    let Value::Object(member) = member else {
        return Ok(());
    };
    for (key, value) in member {
        match out.get(&key) {
            None => {
                out.insert(key, value);
            }
            Some(existing) if *existing == value => {}
            Some(_) if ANNOTATION_KEYS.contains(&key.as_str()) => {}
            Some(_) => {
                return Err(SchemaError::new(
                    path,
                    format!("`{key}` is in the schema and in the member merged into it"),
                ));
            }
        }
    }
    Ok(())
}

/// A function result must be a JSON object. A result that is one is used as it is, any other
/// text goes under `result`.
fn response_object(content: &str) -> Value {
    match serde_json::from_str::<Value>(content) {
        Ok(v) if v.is_object() => v,
        _ => json!({ "result": content }),
    }
}

/// The value Google documents for a `functionCall` the API did not make (a history from another
/// model): docs.cloud.google.com/vertex-ai/generative-ai/docs/thought-signatures, read on
/// 30 December 2026. Google calls it a last resort that lowers quality, so it is only sent where
/// a signature is required and none is there.
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

/// Gemini 3 and later answer 400 when the first `functionCall` of a step has no signature.
/// Earlier models neither need nor know one.
fn needs_signature(model: &str) -> bool {
    model
        .strip_prefix("gemini-")
        .and_then(|rest| rest.split(['.', '-']).next())
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 3)
}

fn content_json(m: &NormMessage, needs_signature: bool) -> Value {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "model",
    };
    if m.tool_calls.is_empty() && m.tool_results.is_empty() && m.images.is_empty() {
        return json!({ "role": role, "parts": [{ "text": m.text }] });
    }
    let mut parts: Vec<Value> = Vec::new();
    for r in &m.tool_results {
        parts.push(json!({
            "functionResponse": { "name": r.name, "response": response_object(&r.content) }
        }));
    }
    for seg in m.segments() {
        match seg {
            Segment::Text(t) => parts.push(json!({ "text": t })),
            Segment::Image(i) => match &i.source {
                ImageSource::Data { mime, base64 } => {
                    parts.push(json!({ "inlineData": { "mimeType": mime, "data": base64 } }));
                }
                // The router only sends pictures inline to Gemini (see `images`), so this is not
                // reached; if it ever is, the address goes as a file reference.
                ImageSource::Url(u) => {
                    parts.push(json!({ "fileData": { "mimeType": "image/jpeg", "fileUri": u } }));
                }
            },
        }
    }
    for (i, c) in m.tool_calls.iter().enumerate() {
        let args: Value = serde_json::from_str(&c.arguments).unwrap_or_else(|_| json!({}));
        let mut part = json!({ "functionCall": { "name": c.name, "args": args } });
        // Gemini puts the signature on the first call of a step only, so only the first call of
        // a message without one (made by another model) gets Google's value instead.
        let signature =
            signature_of(&c.id).or((i == 0 && needs_signature).then_some(SKIP_SIGNATURE));
        if let (Some(o), Some(sig)) = (part.as_object_mut(), signature) {
            o.insert("thoughtSignature".into(), json!(sig));
        }
        parts.push(part);
    }
    json!({ "role": role, "parts": parts })
}

/// Below this many output tokens a Gemini 3 model left to think as long as it likes can spend
/// the whole limit on thoughts: `maxOutputTokens` counts them. Round 16 saw 7,866 of 8,188
/// tokens go to thinking, a 322 token answer cut off in the middle, and over a minute of wait.
const THINKING_DEFAULT_BELOW: u64 = 16_384;

/// The `thinkingLevel` to send: what the caller asked for (`reasoning_effort`), else `low` when
/// the output limit is small enough for thoughts to eat it, else the model's own default.
/// Only Gemini 3 models take the field (older ones answer 400 to it).
///
/// `none` and `minimal` are `minimal` (next to no thinking) for a Flash-Lite model only: Vertex
/// AI answered 400 "Thinking level is unsupported: THINKING_LEVEL_MINIMAL" for gemini-3.8-flash
/// and took it for gemini-3.5-flash-lite (2026-12-11). The others get their lowest, `low`.
fn thinking_level(req: &NormalizedRequest) -> Option<&'static str> {
    if !req.model.starts_with("gemini-3") {
        return None;
    }
    let lowest = if req.model.contains("flash-lite") {
        "minimal"
    } else {
        "low"
    };
    match req.reasoning_effort.as_deref() {
        Some("none" | "minimal") => Some(lowest),
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        _ => (req.max_tokens < THINKING_DEFAULT_BELOW).then_some("low"),
    }
}

fn request_body(req: &NormalizedRequest) -> Result<Value, ProviderError> {
    let signatures = needs_signature(&req.model);
    let contents: Vec<Value> = req
        .messages
        .iter()
        .map(|m| content_json(m, signatures))
        .collect();
    let mut config = json!({ "maxOutputTokens": req.max_tokens });
    if let Some(obj) = config.as_object_mut() {
        if let Some(t) = req.temperature {
            obj.insert("temperature".into(), json!(t));
        }
        if let Some(p) = req.top_p {
            obj.insert("topP".into(), json!(p));
        }
        if !req.stop.is_empty() {
            obj.insert("stopSequences".into(), json!(req.stop));
        }
        if let Some(seed) = req.seed {
            obj.insert("seed".into(), json!(seed));
        }
        if let Some(level) = thinking_level(req) {
            obj.insert("thinkingConfig".into(), json!({ "thinkingLevel": level }));
        }
        // Google refuses `functionCallingConfig.mode` `ANY` unless `responseMimeType` is
        // `text/plain` (Vertex, 31 December 2026: "Forced function calling (mode = ANY) is not
        // supported when 'response_mime_type' is not set to 'text/plain'"). A forced tool is
        // answered with a tool call, not text, so the JSON output settings are left out then.
        let json_output = if req.forces_tool() {
            None
        } else {
            req.response_format.as_ref()
        };
        match json_output {
            None => {}
            Some(ResponseFormat::JsonObject) => {
                obj.insert("responseMimeType".into(), json!("application/json"));
            }
            Some(ResponseFormat::JsonSchema { schema, .. }) => {
                obj.insert("responseMimeType".into(), json!("application/json"));
                obj.insert("responseSchema".into(), gemini_schema(schema)?);
            }
        }
    }
    let mut body = json!({ "contents": contents, "generationConfig": config });
    if let (Some(obj), Some(system)) = (body.as_object_mut(), &req.system) {
        obj.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": system }] }),
        );
    }
    if let (Some(obj), false) = (body.as_object_mut(), req.tools.is_empty()) {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|t| -> Result<Value, ProviderError> {
                let mut d = json!({ "name": t.name });
                if let Some(o) = d.as_object_mut() {
                    if let Some(desc) = &t.description {
                        o.insert("description".into(), json!(desc));
                    }
                    // A function without arguments has no `parameters` at all for Gemini.
                    let takes_args = t
                        .parameters
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|p| !p.is_empty());
                    if takes_args {
                        o.insert("parameters".into(), gemini_schema(&t.parameters)?);
                    }
                }
                Ok(d)
            })
            .collect::<Result<_, _>>()?;
        obj.insert(
            "tools".into(),
            json!([{ "functionDeclarations": declarations }]),
        );
        let config = match &req.tool_choice {
            None | Some(ToolChoice::Auto) => None,
            Some(ToolChoice::None) => Some(json!({ "mode": "NONE" })),
            Some(ToolChoice::Required) => Some(json!({ "mode": "ANY" })),
            Some(ToolChoice::Named(n)) => {
                Some(json!({ "mode": "ANY", "allowedFunctionNames": [n] }))
            }
        };
        if let Some(c) = config {
            obj.insert("toolConfig".into(), json!({ "functionCallingConfig": c }));
        }
    }
    Ok(body)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireUsage {
    #[serde(default)]
    prompt_token_count: u64,
    #[serde(default)]
    candidates_token_count: u64,
    #[serde(default)]
    cached_content_token_count: u64,
    #[serde(default)]
    thoughts_token_count: u64,
}

impl WireUsage {
    /// `promptTokenCount` includes the cached tokens, while thinking tokens are reported
    /// apart from `candidatesTokenCount`. Both are billed, each as its own kind.
    fn normalize(&self) -> Usage {
        let cached = self.cached_content_token_count.min(self.prompt_token_count);
        Usage {
            input: self.prompt_token_count - cached,
            output: self.candidates_token_count,
            cache_read: cached,
            cache_write: 0,
            reasoning: self.thoughts_token_count,
        }
    }
}

fn finish_reason(raw: &str) -> FinishReason {
    match raw {
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
        | "LANGUAGE" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    #[serde(default)]
    response_id: String,
    #[serde(default)]
    model_version: String,
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    usage_metadata: Option<WireUsage>,
    #[serde(default)]
    prompt_feedback: Option<PromptFeedback>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    content: Option<Content>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(default)]
    text: Option<String>,
    #[serde(default, rename = "functionCall")]
    function_call: Option<FunctionCall>,
    /// Sent with a function call by Gemini 3; it must come back with the call.
    #[serde(default, rename = "thoughtSignature")]
    thought_signature: Option<String>,
    /// A summary of the model's thinking. Not part of the answer.
    #[serde(default)]
    thought: bool,
}

#[derive(Deserialize)]
struct FunctionCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Option<Value>,
}

fn function_args(raw: Option<&Value>) -> String {
    raw.filter(|v| !v.is_null())
        .map_or_else(|| "{}".to_owned(), Value::to_string)
}

/// The calls in a candidate, in order, each with an id made here.
fn answer_calls(c: &Candidate) -> Vec<ToolCall> {
    c.content
        .iter()
        .flat_map(|c| &c.parts)
        .filter_map(|p| {
            let call = p.function_call.as_ref().filter(|f| !f.name.is_empty())?;
            Some(ToolCall {
                id: call_id(p.thought_signature.as_deref()),
                name: call.name.clone(),
                arguments: function_args(call.args.as_ref()),
            })
        })
        .collect()
}

fn answer_text(c: &Candidate) -> String {
    c.content
        .iter()
        .flat_map(|c| &c.parts)
        .filter(|p| !p.thought)
        .filter_map(|p| p.text.as_deref())
        .collect()
}

#[async_trait]
impl Provider for GeminiProvider {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with("gemini-")
    }

    fn configured(&self) -> bool {
        self.vertex.is_some() || self.api_key.is_some()
    }

    fn images(&self, model: &str) -> ImageSupport {
        // Inline pictures only: the Gemini API documents public https addresses, but they fail
        // in practice for some models (403, 429), and the router does not download pictures.
        let text_only = model.contains("embedding")
            || model == "gemini-pro"
            || model.starts_with("gemini-1.0-pro") && !model.contains("vision");
        if text_only {
            ImageSupport::None
        } else {
            ImageSupport::Inline
        }
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        let res = self.send(req, creds, false).await?;
        let body: Response = res.json().await.map_err(|_| ProviderError::Protocol)?;
        let blocked = body
            .prompt_feedback
            .as_ref()
            .and_then(|f| f.block_reason.as_deref())
            .is_some();
        let usage = body.usage_metadata.unwrap_or_default().normalize();
        let model = if body.model_version.is_empty() {
            req.model.clone()
        } else {
            body.model_version
        };
        let Some(candidate) = body.candidates.first() else {
            // Nothing came back and Google said why: the prompt was blocked.
            return if blocked {
                Ok(NormalizedResponse {
                    id: body.response_id,
                    model,
                    text: String::new(),
                    tool_calls: Vec::new(),
                    finish: FinishReason::ContentFilter,
                    usage,
                })
            } else {
                Err(ProviderError::Protocol)
            };
        };
        let tool_calls = answer_calls(candidate);
        let finish = candidate
            .finish_reason
            .as_deref()
            .map_or(FinishReason::Stop, finish_reason);
        Ok(NormalizedResponse {
            id: body.response_id,
            model,
            text: answer_text(candidate),
            // Gemini ends such an answer with STOP; the OpenAI shape says tool_calls.
            finish: if !tool_calls.is_empty() && finish == FinishReason::Stop {
                FinishReason::ToolCalls
            } else {
                finish
            },
            tool_calls,
            usage,
        })
    }

    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError> {
        let res = self.send(req, creds, true).await?;
        let mut bytes = res.bytes_stream();
        Ok(spawn_stream(move |tx| async move {
            let mut decoder = SseDecoder::new();
            let mut tools = ToolIndexer::default();
            loop {
                let next = tokio::select! {
                    () = tx.closed() => return,
                    next = bytes.next() => next,
                };
                let Some(chunk) = next else { break };
                let Ok(chunk) = chunk else {
                    let _ = tx.send(Err(ProviderError::Unavailable("stream"))).await;
                    return;
                };
                let Ok(events) = decoder.push(&chunk) else {
                    let _ = tx.send(Err(ProviderError::Protocol)).await;
                    return;
                };
                for ev in events {
                    match translate(&ev.data, &mut tools) {
                        Ok(items) => {
                            for item in items {
                                if tx.send(Ok(item)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return;
                        }
                    }
                }
            }
        }))
    }
}

/// One chunk of a Gemini stream (a whole `GenerateContentResponse`) as normalized events.
fn translate(data: &str, tools: &mut ToolIndexer) -> Result<Vec<StreamEvent>, ProviderError> {
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    if value.get("error").is_some() {
        return Err(match value["error"]["status"].as_str() {
            Some("UNAVAILABLE" | "INTERNAL" | "DEADLINE_EXCEEDED") => {
                ProviderError::Unavailable("upstream")
            }
            Some("RESOURCE_EXHAUSTED") => ProviderError::RateLimited {
                retry_after_secs: None,
            },
            Some("UNAUTHENTICATED" | "PERMISSION_DENIED") => ProviderError::Auth,
            _ if value["error"]["message"]
                .as_str()
                .is_some_and(is_billing_message) =>
            {
                ProviderError::Unavailable("billing")
            }
            _ => ProviderError::Rejected {
                status: 400,
                message: value["error"]["message"]
                    .as_str()
                    .unwrap_or("the provider rejected the request")
                    .to_owned(),
            },
        });
    }
    let chunk: Response = serde_json::from_value(value).map_err(|_| ProviderError::Protocol)?;
    let mut out = Vec::new();
    if let Some(u) = chunk.usage_metadata {
        out.push(StreamEvent::Usage(u.normalize()));
    }
    if let Some(c) = chunk.candidates.first() {
        let text = answer_text(c);
        if !text.is_empty() {
            out.push(StreamEvent::Delta(text));
        }
        // Gemini sends each call whole, in one chunk.
        for call in answer_calls(c) {
            let index = tools.index(None, true);
            out.push(StreamEvent::ToolCall(ToolCallDelta {
                index,
                id: Some(call.id),
                name: Some(call.name),
                arguments: call.arguments,
            }));
        }
        if let Some(reason) = c.finish_reason.as_deref() {
            let finish = finish_reason(reason);
            out.push(StreamEvent::Finish(
                if tools.seen() > 0 && finish == FinishReason::Stop {
                    FinishReason::ToolCalls
                } else {
                    finish
                },
            ));
        }
    } else if chunk.prompt_feedback.and_then(|f| f.block_reason).is_some() {
        out.push(StreamEvent::Finish(FinishReason::ContentFilter));
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_call_id_loses_only_the_routers_own_signature() {
        assert_eq!(without_signature("gm_0123abcd.SIG+/=="), "gm_0123abcd");
        assert_eq!(without_signature("gm_0123abcd"), "gm_0123abcd");
        assert_eq!(without_signature("toolu_01.x"), "toolu_01.x");
        assert_eq!(without_signature("call_abc"), "call_abc");
    }

    #[test]
    fn gemini_3_and_later_need_a_signature() {
        for m in [
            "gemini-3.1-pro-preview",
            "gemini-3.5-flash-lite",
            "gemini-3-pro",
            "gemini-4.0-pro",
        ] {
            assert!(needs_signature(m), "{m}");
        }
        for m in [
            "gemini-2.5-flash",
            "gemini-1.5-pro",
            "gemini-exp",
            "gemma-3",
        ] {
            assert!(!needs_signature(m), "{m}");
        }
    }

    #[test]
    fn usage_splits_cached_prompt_tokens_and_keeps_thoughts_apart() {
        let u: WireUsage = serde_json::from_value(json!({
            "promptTokenCount": 1000, "candidatesTokenCount": 200,
            "cachedContentTokenCount": 300, "thoughtsTokenCount": 50
        }))
        .expect("usage");
        assert_eq!(
            u.normalize(),
            Usage {
                input: 700,
                output: 200,
                cache_read: 300,
                cache_write: 0,
                reasoning: 50
            }
        );
    }

    #[test]
    fn thought_parts_are_not_part_of_the_answer() {
        let events = translate(
            r#"{"candidates":[{"content":{"parts":[{"text":"thinking","thought":true},{"text":"Hi"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}}"#,
            &mut ToolIndexer::default(),
        )
        .expect("ok");
        assert!(matches!(
            &events[0],
            StreamEvent::Usage(Usage {
                input: 3,
                output: 1,
                ..
            })
        ));
        assert!(matches!(&events[1], StreamEvent::Delta(t) if t == "Hi"));
        assert!(matches!(
            &events[2],
            StreamEvent::Finish(FinishReason::Stop)
        ));
    }

    #[test]
    fn finish_reasons_map() {
        assert_eq!(finish_reason("MAX_TOKENS"), FinishReason::Length);
        assert_eq!(finish_reason("SAFETY"), FinishReason::ContentFilter);
        assert_eq!(finish_reason("STOP"), FinishReason::Stop);
    }

    #[test]
    fn the_request_has_roles_system_and_limits_in_geminis_shape() {
        use crate::provider::NormMessage;
        let req = NormalizedRequest {
            model: "gemini-x".into(),
            system: Some("be brief".into()),
            messages: vec![
                NormMessage::text(Role::User, "a"),
                NormMessage::text(Role::Assistant, "b"),
            ],
            max_tokens: 77,
            temperature: Some(0.2),
            top_p: None,
            stop: vec!["END".into()],
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: None,
            reasoning_effort: None,
            response_format: None,
            cache: Default::default(),
        };
        let body = request_body(&req).expect("body");
        assert_eq!(
            body["contents"][1],
            json!({"role": "model", "parts": [{"text": "b"}]})
        );
        assert_eq!(
            body["systemInstruction"],
            json!({"parts": [{"text": "be brief"}]})
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 77);
        assert_eq!(body["generationConfig"]["stopSequences"], json!(["END"]));
        assert!(body["generationConfig"].get("topP").is_none());
    }

    #[test]
    fn gemini_3_thinks_low_when_thoughts_could_eat_the_output_limit() {
        let mut req = NormalizedRequest {
            model: "gemini-3.1-pro-preview".into(),
            system: None,
            messages: vec![NormMessage::text(Role::User, "a")],
            max_tokens: 8192,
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
        };
        let level = |r: &NormalizedRequest| {
            request_body(r).expect("body")["generationConfig"]["thinkingConfig"]["thinkingLevel"]
                .clone()
        };
        assert_eq!(
            level(&req),
            json!("low"),
            "round 16: 7,866 of 8,188 tokens were thoughts"
        );
        req.max_tokens = 32_000;
        assert_eq!(
            level(&req),
            Value::Null,
            "room enough: the model's own default"
        );
        req.reasoning_effort = Some("high".into());
        assert_eq!(level(&req), json!("high"), "what the caller asks for wins");
        req.max_tokens = 100;
        req.reasoning_effort = Some("minimal".into());
        assert_eq!(level(&req), json!("low"));
        // Flash-Lite can think next to nothing; a Flash or Pro model's lowest level is low.
        req.model = "gemini-3.5-flash-lite".into();
        for (asked, said) in [
            ("none", "minimal"),
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
        ] {
            req.reasoning_effort = Some(asked.into());
            assert_eq!(level(&req), json!(said), "flash-lite {asked}");
        }
        req.model = "gemini-3.8-flash".into();
        req.reasoning_effort = Some("none".into());
        assert_eq!(level(&req), json!("low"), "3.8 Flash refuses minimal");
        req.reasoning_effort = None;
        req.max_tokens = 4_000;
        assert_eq!(
            level(&req),
            json!("low"),
            "item 373: a grader thought 4,000 tokens away"
        );
        // Older models do not take the field.
        req.model = "gemini-2.5-flash".into();
        req.reasoning_effort = Some("minimal".into());
        assert_eq!(level(&req), Value::Null);
    }

    #[test]
    fn stream_errors_map_to_causes() {
        let err = |status: &str| {
            translate(
                &format!(r#"{{"error":{{"status":"{status}","message":"m"}}}}"#),
                &mut ToolIndexer::default(),
            )
        };
        assert!(matches!(
            err("UNAVAILABLE"),
            Err(ProviderError::Unavailable(_))
        ));
        assert!(matches!(
            err("RESOURCE_EXHAUSTED"),
            Err(ProviderError::RateLimited { .. })
        ));
        assert!(matches!(err("PERMISSION_DENIED"), Err(ProviderError::Auth)));
        assert!(matches!(
            err("INVALID_ARGUMENT"),
            Err(ProviderError::Rejected { .. })
        ));
    }

    fn translated(schema: Value) -> Value {
        gemini_schema(&schema).expect("translates")
    }

    fn refused(schema: Value) -> String {
        gemini_schema(&schema).expect_err("refused").to_string()
    }

    #[test]
    fn a_type_list_with_null_is_the_type_and_nullable() {
        // The builder's schema of round 20 (competitor prices): Gemini answered
        // `Unknown name "type" at 'generation_config.response_schema.properties[0].value'`.
        assert_eq!(
            translated(json!({
                "type": "object",
                "properties": { "price": { "type": ["number", "null"] } },
                "required": ["price"],
                "additionalProperties": false
            })),
            json!({
                "type": "object",
                "properties": { "price": { "type": "number", "nullable": true } },
                "required": ["price"]
            })
        );
        assert_eq!(
            translated(json!({"type": ["null", "string"], "description": "d"})),
            json!({"type": "string", "nullable": true, "description": "d"})
        );
        assert_eq!(
            translated(json!({"type": ["string"]})),
            json!({"type": "string"})
        );
    }

    #[test]
    fn any_of_and_one_of_with_null_are_nullable() {
        for key in ["anyOf", "oneOf"] {
            assert_eq!(
                translated(json!({ key: [{"type": "integer"}, {"type": "null"}] })),
                json!({"type": "integer", "nullable": true})
            );
        }
        // A member that is an object keeps its own shape, the null is only a flag.
        assert_eq!(
            translated(json!({
                "description": "d",
                "anyOf": [
                    {"type": "object", "properties": {"a": {"type": "string"}}},
                    {"type": "null"}
                ]
            })),
            json!({
                "description": "d", "type": "object", "nullable": true,
                "properties": {"a": {"type": "string"}}
            })
        );
    }

    #[test]
    fn a_union_of_several_types_stays_an_any_of() {
        assert_eq!(
            translated(json!({"oneOf": [{"type": "string"}, {"type": "number"}]})),
            json!({"anyOf": [{"type": "string"}, {"type": "number"}]})
        );
        assert_eq!(
            translated(
                json!({"anyOf": [{"type": "string"}, {"type": "number"}, {"type": "null"}]})
            ),
            json!({"anyOf": [
                {"type": "string", "nullable": true},
                {"type": "number", "nullable": true}
            ], "nullable": true})
        );
        assert_eq!(
            translated(json!({"type": ["string", "number"], "description": "d"})),
            json!({"anyOf": [{"type": "string"}, {"type": "number"}], "description": "d"})
        );
        assert_eq!(
            translated(json!({"type": ["string", "number", "null"]})),
            json!({"anyOf": [
                {"type": "string", "nullable": true},
                {"type": "number", "nullable": true}
            ]})
        );
    }

    #[test]
    fn nested_schemas_are_translated_and_property_names_are_left_alone() {
        assert_eq!(
            translated(json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    // Names that are also keywords.
                    "type": { "type": ["string", "null"] },
                    "strict": { "type": "boolean" },
                    "rows": {
                        "type": ["array", "null"],
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": { "n": { "anyOf": [{"type": "number"}, {"type": "null"}] } }
                        }
                    }
                }
            })),
            json!({
                "type": "object",
                "properties": {
                    "type": { "type": "string", "nullable": true },
                    "strict": { "type": "boolean" },
                    "rows": {
                        "type": "array", "nullable": true,
                        "items": {
                            "type": "object",
                            "properties": { "n": { "type": "number", "nullable": true } }
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn all_of_of_one_and_a_string_const_are_translated() {
        assert_eq!(
            translated(json!({"allOf": [{"type": "string"}], "description": "d"})),
            json!({"type": "string", "description": "d"})
        );
        assert_eq!(
            translated(json!({"type": "string", "const": "x"})),
            json!({"type": "string", "enum": ["x"]})
        );
    }

    #[test]
    fn a_schema_that_is_already_gemini_shaped_is_not_changed() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "nullable": true, "enum": ["x", "y"]},
                "b": {"type": "array", "items": {"type": "integer"}, "minItems": "1"}
            },
            "required": ["a"],
            "propertyOrdering": ["a", "b"]
        });
        assert_eq!(translated(schema.clone()), schema);
    }

    #[test]
    fn what_has_no_gemini_form_is_refused_with_its_place() {
        for (schema, needle) in [
            (json!({"$ref": "#/$defs/x"}), "`$ref`"),
            (
                json!({"type": "object", "properties": {"a": {"not": {}}}}),
                "`not`",
            ),
            (json!({"type": "null"}), "only null"),
            (json!({"type": ["null"]}), "only null"),
            (json!({"anyOf": [{"type": "null"}]}), "only null"),
            (json!({"type": []}), "only null"),
            (
                json!({"allOf": [{"type": "string"}, {"minLength": 1}]}),
                "`allOf`",
            ),
            (json!({"const": 3}), "`const`"),
            (
                json!({"type": "array", "items": [{"type": "string"}]}),
                "tuple",
            ),
            (
                json!({"type": ["string", "number"], "minimum": 1}),
                "`minimum`",
            ),
            (json!({"anyOf": [], "type": "string"}), "list of schemas"),
            (
                json!({"anyOf": [{"type": "string"}], "oneOf": [{"type": "string"}]}),
                "both",
            ),
            (
                json!({"type": "object", "properties": {"a": true}}),
                "must be an object",
            ),
            (
                json!({"type": "string", "anyOf": [{"type": "number"}, {"type": "null"}]}),
                "`type`",
            ),
        ] {
            let message = refused(schema);
            assert!(message.contains(needle), "{needle} not in {message}");
        }
        let nested = refused(json!({"type": "object", "properties": {"a": {"$ref": "#/x"}}}));
        assert!(nested.contains("$.properties.a"), "{nested}");
    }

    #[test]
    fn a_schema_without_a_gemini_form_is_a_400_and_no_call() {
        let mut req = NormalizedRequest {
            model: "gemini-x".into(),
            system: None,
            messages: vec![NormMessage::text(Role::User, "a")],
            max_tokens: 100,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: None,
            reasoning_effort: None,
            response_format: Some(ResponseFormat::JsonSchema {
                name: "x".into(),
                strict: false,
                schema: json!({"type": "object", "properties": {"a": {"$ref": "#/x"}}}),
            }),
            cache: Default::default(),
        };
        assert!(matches!(
            request_body(&req),
            Err(ProviderError::Rejected { status: 400, .. })
        ));
        req.response_format = Some(ResponseFormat::JsonSchema {
            name: "x".into(),
            strict: false,
            schema: json!({"type": "object", "properties": {"p": {"type": ["number", "null"]}}}),
        });
        let body = request_body(&req).expect("body");
        assert_eq!(
            body["generationConfig"]["responseSchema"]["properties"]["p"],
            json!({"type": "number", "nullable": true})
        );
    }
}
