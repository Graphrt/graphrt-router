use anyhow::Context;
use graphrt_router::config::Config;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("--version" | "version")
    ) {
        println!("{}", graphrt_router::build_info::version_line());
        return Ok(());
    }
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_lookup(|k| std::env::var(k).ok())?;
    let state = graphrt_router::build_state(&config)?;
    graphrt_router::start_routing_reload(&state, &config);
    let platform_keys = graphrt_router::start_platform_keys(&state, &config)?;
    let refusals = state.refusals();
    let refusal_summary = graphrt_router::start_refusal_summary(&state);
    let drain = state.drain();
    // The admin API, on a port of its own, only when a key is set (`docs/admin-api.md`).
    let admin = match &config.admin {
        None => None,
        Some(admin) => {
            let listener = graphrt_router::admin::bind(admin).await?;
            tracing::info!(bind = %admin.bind, "admin API listening");
            let app = graphrt_router::admin::admin_app(state.clone(), admin);
            Some(tokio::spawn(graphrt_router::admin::serve(listener, app)))
        }
    };
    let app = graphrt_router::app::app(state);
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("could not listen on {}", config.bind))?;
    tracing::info!(bind = %config.bind, git_sha = graphrt_router::build_info::GIT_SHA, "router listening");
    let served = graphrt_router::shutdown::serve_until(
        listener,
        app,
        drain,
        async {
            if let Err(err) = graphrt_router::shutdown::termination_signal().await {
                tracing::error!(error = %err, "no signal handler, shutting down now");
            }
        },
        std::time::Duration::from_secs(config.drain_secs),
    )
    .await;
    if let Some(admin) = admin {
        admin.abort();
    }
    if let Some(task) = platform_keys {
        task.abort();
    }
    // The refusals of the last, unfinished minute are written too.
    refusal_summary.abort();
    refusals.flush();
    served
}
