//! graphrt-router: an OpenAI compatible chat completions endpoint in front of model
//! providers, with usage metering behind the `Meter` trait.

pub mod admin;
pub mod app;
pub mod auth;
pub mod build_info;
pub mod byok;
pub mod byok_console;
pub mod config;
pub mod confirm;
pub mod console;
pub mod error;
pub mod estimate;
pub mod fit;
pub mod image;
pub mod key_limit;
pub mod log;
pub mod messages;
pub mod meter;
pub mod normalize;
pub mod openai;
pub mod platform_keys;
pub mod provider;
pub mod ratelimit;
pub mod refusals;
pub mod routing;
pub mod savings;
pub mod shutdown;
pub mod topup;
pub mod wallet;

use std::sync::Arc;

use anyhow::Context;

use crate::config::Config;
use crate::meter::{BillingMeter, BillingSettings, Meter, NoopMeter};
use crate::provider::Registry;
use crate::provider::anthropic::{AnthropicProvider, CachePolicy};
use crate::provider::breaker::BreakerSettings;
use crate::provider::fallback::FallbackSettings;
use crate::provider::gemini::GeminiProvider;
use crate::provider::mock::MockProvider;
use crate::provider::openai::OpenAiProvider;
use crate::routing::{JevScorer, JevSettings, Planner, RoutingStore, Scorer};

/// Providers and meter described by the configuration.
pub fn build_state(config: &Config) -> anyhow::Result<app::AppState> {
    let anthropic = AnthropicProvider::new(
        config.anthropic_base_url.clone(),
        config.anthropic_api_key.clone(),
    )
    .context("could not build the anthropic client")?
    .with_workspace(config.anthropic_workspace_id.clone())
    .with_cache_policy(CachePolicy {
        auto: config.anthropic_auto_cache,
        min_tokens: config.anthropic_cache_min_tokens,
    });
    let openai = OpenAiProvider::new(
        config.openai_base_url.clone(),
        config.openai_api_key.clone(),
    )
    .context("could not build the openai client")?;
    let mut gemini = GeminiProvider::new(
        config.gemini_base_url.clone(),
        config.gemini_api_key.clone(),
    )
    .context("could not build the gemini client")?;
    if let Some(v) = &config.vertex {
        gemini = gemini.with_vertex(vertex(v));
        tracing::info!(
            target: "graphrt_router::provider",
            project = %v.project,
            location = %v.location,
            "the router's own gemini calls go to Vertex AI"
        );
    }
    // A provider with no key is still listed: it is skipped when its turn comes.
    let mut registry = Registry::new()
        .with(Arc::new(anthropic))
        .with(Arc::new(openai))
        .with(Arc::new(gemini));
    if let Some(endpoint) = &config.azure_openai_endpoint {
        let azure = OpenAiProvider::azure(
            endpoint.clone(),
            config.azure_openai_api_key.clone(),
            config.azure_openai_api_version.clone(),
        )
        .context("could not build the azure openai client")?;
        registry = registry.with(Arc::new(azure));
    }
    // After the others, so no name they serve changes hands. Their names share no prefix.
    for c in &config.compat {
        let provider = OpenAiProvider::compatible(c.vendor, c.base_url.clone(), c.api_key.clone())
            .with_context(|| format!("could not build the {} client", c.vendor.id))?;
        registry = registry.with(Arc::new(provider));
    }
    if let Some(b) = &config.bedrock {
        let credentials = b
            .task_role
            .clone()
            .map(provider::aws::AwsCredentials::task_role);
        let bedrock = OpenAiProvider::bedrock(b.region.clone(), credentials, b.base_url.clone())
            .context("could not build the bedrock client")?;
        registry = registry.with(Arc::new(bedrock));
    }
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
    let accounts: Option<Arc<dyn auth::AccountVerifier>> = match &config.collab {
        None => None,
        Some(c) => {
            let http = auth::CollabVerifier::new(
                &c.url,
                std::time::Duration::from_millis(c.timeout_ms),
                std::time::Duration::from_secs(c.max_token_secs),
            )
            .context("could not build the collab client")?;
            Some(Arc::new(auth::CachedVerifier::new(
                http,
                std::time::Duration::from_secs(c.cache_secs),
                std::time::Duration::from_secs(5),
            )))
        }
    };
    let r = config.resilience;
    let mut state = app::AppState::new(registry, meter, config);
    if let Some(verifier) = accounts {
        state = state.with_accounts(verifier);
    }
    let state = state
        .with_resilience(
            BreakerSettings {
                failure_threshold: r.breaker_failures,
                window: std::time::Duration::from_secs(r.breaker_window_secs),
                open_for: std::time::Duration::from_secs(r.breaker_open_secs),
            },
            FallbackSettings {
                retry_delay: std::time::Duration::from_millis(r.retry_delay_ms),
                first_token_timeout: std::time::Duration::from_secs(r.first_token_timeout_secs),
                attempt_timeout: std::time::Duration::from_secs(r.attempt_timeout_secs),
            },
        )
        .with_skip_slow_model(std::time::Duration::from_secs(r.skip_slow_model_secs));
    // The router's own Gemini calls go to Vertex AI with cloud credentials, so a Gemini platform
    // key from billing would move them to the Gemini API: it is not used.
    if config.vertex.is_some() {
        state.health().keys().set_cloud("gemini");
    }
    let registry = state.registry();
    let store = match &config.routing.config_path {
        Some(path) => RoutingStore::from_file(path, registry)
            .with_context(|| format!("routing config {} was not accepted", path.display()))?,
        None => RoutingStore::embedded(registry)
            .context("the routing config that ships with the router was not accepted")?,
    };
    let hosted: Option<Arc<dyn Scorer>> = match &config.routing.jev {
        None => None,
        Some(j) => {
            let mut settings = JevSettings::new(j.api_key.clone());
            settings.base_url.clone_from(&j.base_url);
            settings.model.clone_from(&j.model);
            settings.timeout = std::time::Duration::from_millis(j.timeout_ms);
            settings.excerpt_chars = j.excerpt_chars;
            Some(Arc::new(
                JevScorer::new(settings).context("could not build the jev client")?,
            ))
        }
    };
    let store = Arc::new(store);
    Ok(state.with_routing(Arc::new(Planner::new(store, hosted))))
}

/// Vertex AI as the configuration describes it.
fn vertex(v: &config::VertexEnv) -> provider::gemini::Vertex {
    use provider::google::{AwsFederation, GoogleTokens};
    let tokens = match &v.auth {
        config::VertexAuth::Token(token) => GoogleTokens::fixed(token.clone()),
        config::VertexAuth::Aws {
            audience,
            service_account,
            region,
            task_role,
        } => GoogleTokens::aws(AwsFederation::new(
            task_role
                .clone()
                .map(provider::aws::AwsCredentials::task_role),
            region.clone(),
            audience.clone(),
            service_account.clone(),
        )),
    };
    provider::gemini::Vertex::new(&v.project, &v.location, v.base_url.as_deref(), tokens)
}

/// Start the task that reads the platform keys from billing (`platform_keys.rs`), when billing is
/// set and the refresh is not turned off. Needs a running runtime.
pub fn start_platform_keys(
    state: &app::AppState,
    config: &Config,
) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    let Some(billing) = &config.billing else {
        return Ok(None);
    };
    if billing.platform_keys_refresh_secs == 0 {
        tracing::info!(
            target: "graphrt_router::platform_keys",
            "platform keys are off, every provider uses its environment key"
        );
        return Ok(None);
    }
    let source = platform_keys::BillingKeys::new(
        &billing.url,
        billing.service_token.clone(),
        std::time::Duration::from_secs(10),
    )
    .context("could not build the platform keys client")?;
    Ok(Some(platform_keys::spawn_refresh(
        Arc::clone(state.health().keys()),
        source,
        std::time::Duration::from_secs(billing.platform_keys_refresh_secs),
    )))
}

/// Start the task that writes the summary of refused requests once a minute (`refusals.rs`).
/// Needs a running runtime. Abort it at shutdown, then flush [`app::AppState::refusals`].
pub fn start_refusal_summary(state: &app::AppState) -> tokio::task::JoinHandle<()> {
    refusals::spawn_summary(state.refusals(), refusals::WINDOW)
}

/// Start the task that reads the routing file again when it changes. Needs a running runtime,
/// so it is separate from `build_state`.
pub fn start_routing_reload(state: &app::AppState, config: &Config) {
    if let Some(store) = state.routing_store() {
        store.spawn_reloader(std::time::Duration::from_secs(config.routing.reload_secs));
    }
}
