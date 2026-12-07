//! graphrt-router: an OpenAI compatible chat completions endpoint in front of model
//! providers, with usage metering behind the `Meter` trait.

pub mod app;
pub mod config;
pub mod error;
pub mod estimate;
pub mod log;
pub mod meter;
pub mod normalize;
pub mod openai;
pub mod provider;

use std::sync::Arc;

use anyhow::Context;

use crate::config::Config;
use crate::meter::{BillingMeter, BillingSettings, Meter, NoopMeter};
use crate::provider::Registry;
use crate::provider::anthropic::AnthropicProvider;
use crate::provider::mock::MockProvider;

/// Providers and meter described by the configuration.
pub fn build_state(config: &Config) -> anyhow::Result<app::AppState> {
    let anthropic = AnthropicProvider::new(
        config.anthropic_base_url.clone(),
        config.anthropic_api_key.clone(),
    )
    .context("could not build the anthropic client")?;
    let mut registry = Registry::new().with(Arc::new(anthropic));
    if config.enable_mock_provider {
        registry = registry.with(Arc::new(MockProvider::new()));
    }
    let meter: Arc<dyn Meter> = match &config.billing {
        None => Arc::new(NoopMeter),
        Some(b) => {
            let mut settings = BillingSettings::new(b.url.clone(), b.service_token.clone());
            settings.hold_ttl_secs = b.hold_ttl_secs;
            Arc::new(BillingMeter::new(settings).context("could not build the billing client")?)
        }
    };
    Ok(app::AppState::new(registry, meter, config))
}
