//! The one request log line. It carries metadata only: ids, model, token counts, latency,
//! outcome. No message text, no answer text, no keys. Request types print sizes in `Debug`,
//! so nothing else in the crate can leak text by accident either.

use std::time::Duration;

use crate::provider::Usage;

pub struct RequestLog<'a> {
    pub request_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub owner: Option<&'a str>,
    pub actor: Option<&'a str>,
    pub stream: bool,
    pub byok: bool,
    pub outcome: &'a str,
    pub error_code: Option<&'a str>,
    pub usage: Usage,
    pub usage_estimated: bool,
    pub latency: Duration,
}

impl RequestLog<'_> {
    pub fn emit(&self) {
        let latency_ms = u64::try_from(self.latency.as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            target: "graphrt_router::request",
            request_id = self.request_id,
            provider = self.provider,
            model = self.model,
            owner = self.owner,
            actor = self.actor,
            stream = self.stream,
            byok = self.byok,
            outcome = self.outcome,
            error_code = self.error_code,
            input_tokens = self.usage.input,
            output_tokens = self.usage.output,
            cache_read_tokens = self.usage.cache_read,
            cache_write_tokens = self.usage.cache_write,
            reasoning_tokens = self.usage.reasoning,
            usage_estimated = self.usage_estimated,
            latency_ms,
            "request done"
        );
    }
}
