//! The lull hub: start-up, wiring and in-process restarts. Domain logic lives in the domain
//! crates; this crate builds them in dependency order and merges their routes
//! (docs/context/workspace.md, docs/context/hub.md). The `lull` binary and the desktop app both
//! start the hub through `run` (ADR-0002).

mod admin;
#[cfg(unix)]
pub mod cli;
mod compress;
mod conditional;
mod config;
mod devices;
mod events;
mod gate;
mod hub;
mod kit;
pub mod launch;
pub mod managed;
mod pairing;
#[cfg(test)]
mod secrets_tests;
#[cfg(test)]
mod tests;
pub mod updates;
mod web;

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use lull_core::db::{self, Db};
use lull_core::{Ctx, Error};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::hub::Hub;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Runs the hub until `shutdown` resolves. `env` holds the `LULL_*` settings from the
/// environment (`lull_core::config::env_vars`) or from the desktop app; they win over the
/// settings stored in the app.
pub async fn run(
    env: BTreeMap<String, String>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    run_with(env, None, None, shutdown).await
}

/// `run`, for a hub that runs its own slskd (`managed`): slskd follows the settings each restart
/// brings and is restarted when the hub finds it wedged. `keyring`: the system's, which the desktop
/// app offers for the listener's credentials (ADR-0091); a server has none and keeps them in its file.
pub async fn run_with(
    env: BTreeMap<String, String>,
    sidecar: Option<managed::Sidecar>,
    keyring: Option<Arc<dyn lull_core::secrets::Vault>>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    // The data directory comes from `env` alone: it holds the database the stored settings live in.
    let data = std::path::PathBuf::from(env.get("LULL_DATA_DIR").map_or("/data", String::as_str));
    let db = match keyring {
        Some(keyring) => Db::open(&data)?.with_keyring(keyring),
        None => Db::open(&data)?,
    };
    launch::restrict_backups(&data);
    db.migrate(&db::CORE)?;
    let config = hub::configure(&env, &db).await?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(listen = %config.listen, version = %lull_core::build::version(), "lull is up");
    let hub = Hub::open(env, db, config).await?;
    let mut tasks = Vec::new();
    if let Some(s) = sidecar.clone() {
        tasks.push(tokio::spawn(managed::restart_when_wedged(hub.clone(), s)));
    }
    if lull_core::secrets::on(&hub.db) {
        warn_if_config_file_is_open(&hub.env);
        let kit = hub.env.get("LULL_KIT").map(std::path::PathBuf::from);
        tasks.push(tokio::spawn(launch::clean_backups_when_settled(
            data.to_path_buf(),
            kit,
        )));
    }
    // A data folder that can't hold a socket (some network shares) only loses lull's commands.
    #[cfg(unix)]
    match admin::listen(hub.clone()).await {
        Ok(task) => tasks.push(task),
        Err(e) => tracing::warn!("lull's commands can't reach this hub: {e}"),
    }
    let served = serve(listener, hub, sidecar, shutdown).await;
    for task in tasks {
        task.abort();
    }
    served
}

/// A `LULL_CONFIG` file that holds a secret and that every user of the computer can read is the admin's to
/// close (ADR-0091): lull says so at start, and Settings beside the secret. It never changes the file itself.
fn warn_if_config_file_is_open(env: &BTreeMap<String, String>) {
    let Some(file) = lull_core::config::config_file() else {
        return;
    };
    let secret = lull_core::settings::KEYS
        .iter()
        .any(|k| k.secret && file.keys.contains(k.name) && env.get(k.name).is_some_and(|v| !v.is_empty()));
    if secret && file.readable_by_others {
        tracing::warn!(
            "{} holds a password or key and every user of this computer can read it: chmod 640 (or 600) it",
            file.path.display()
        );
    }
}

/// Serves the hub until `shutdown`, restarting its crates in place whenever one publishes
/// `hub.restart`. The listener stays bound throughout.
async fn serve(
    listener: tokio::net::TcpListener,
    hub: Arc<Hub>,
    sidecar: Option<managed::Sidecar>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    let closed = CancellationToken::new();
    let server = axum::serve(listener, router(hub.clone())).with_graceful_shutdown(closed.clone().cancelled_owned());
    let restarts = async {
        let outcome = restart_until(&hub, sidecar.as_ref(), shutdown).await;
        // Stopping the crates also ends the SSE streams, which graceful shutdown waits for.
        hub.stop().await;
        closed.cancel();
        outcome
    };
    let (served, restarted) = tokio::join!(server.into_future(), restarts);
    restarted?;
    Ok(served?)
}

async fn restart_until(
    hub: &Hub,
    sidecar: Option<&managed::Sidecar>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => return Ok(()),
            Some(reason) = hub.restart_requested() => {
                hub.restart(&reason).await?;
                // What slskd shares may be among the changed settings; it restarts if so.
                if let Some(s) = sidecar {
                    s.apply(managed::launch_of(&hub.ctx().await.config));
                }
            }
        }
    }
}

/// The hub's own routes, then the crates' (swapped on restart), all behind the pairing gate.
fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/ping", get(|| async { StatusCode::NO_CONTENT }))
        .merge(events::router())
        .merge(pairing::router())
        .merge(devices::router())
        .merge(config::router())
        .merge(updates::router())
        .merge(admin::router())
        .fallback(crates)
        .layer(axum::middleware::from_fn_with_state(hub.clone(), gate::require))
        .layer(axum::middleware::from_fn(conditional::not_modified))
        .layer(compress::layer())
        .with_state(hub)
}

/// Builds every crate (seam providers first) and merges their routes. The only place crates meet.
async fn wire(ctx: &Ctx) -> Result<Router, Error> {
    for m in [
        &db::CORE,
        &lull_core::catalog::MIGRATIONS,
        &lull_soulseek::MIGRATIONS,
        &lull_library::MIGRATIONS,
        &lull_discovery::MIGRATIONS,
        &lull_lastfm::MIGRATIONS,
        &lull_lyrics::MIGRATIONS,
        &lull_collection::MIGRATIONS,
        &lull_skins::MIGRATIONS,
        &lull_subsonic::MIGRATIONS,
        &lull_themes::MIGRATIONS,
        &lull_youtube::MIGRATIONS,
    ] {
        ctx.db.migrate(m)?;
    }
    // ADR-0035's tables exist only while its switch is on, so with it off the database is what it was.
    if ctx.config.flags.on(&lull_core::flags::NAMESAKES) {
        ctx.db.migrate(&lull_core::identity::MIGRATIONS)?;
    }

    let youtube = lull_youtube::start(ctx).await?;
    let soulseek = lull_soulseek::start(ctx, youtube.clone()).await?;
    let library = lull_library::start(ctx, soulseek.clone()).await?;
    let discovery = lull_discovery::start(ctx, library.clone(), soulseek.clone(), youtube.clone()).await?;
    // YouTube checks a copy's sound against the catalog's previews (ADR-0016).
    youtube.use_previews(discovery.clone());
    youtube.use_library(library.clone());
    youtube.use_copies(soulseek.clone());
    let lastfm = lull_lastfm::start(ctx).await?;
    let lyrics = lull_lyrics::start(ctx).await?;
    let collection =
        lull_collection::start(ctx, library.clone(), lastfm.clone(), discovery.clone(), youtube.clone()).await?;
    // Library mirrors likes and playlists into Jellyfin; collection starts after it (ADR-0003).
    lull_library::attach_collection(&library, collection.clone());
    // Discovery's search index reads the playlists through it.
    lull_discovery::attach_collection(&discovery, collection.clone());
    let subsonic = lull_subsonic::start(ctx, library.clone(), collection.clone(), lyrics.clone()).await?;
    let skins = lull_skins::start(ctx).await?;
    let themes = lull_themes::start(ctx).await?;

    // Listen along (ADR-0106): the bridge to the room endpoint exists only while its switch is on.
    let rooms = if ctx.config.flags.on(&lull_core::flags::LISTEN_ALONG) {
        lull_room::router(ctx)?
    } else {
        Router::new()
    };

    Ok(Router::new()
        .merge(rooms)
        .merge(lull_soulseek::router(soulseek, library.clone()))
        .merge(lull_youtube::router(youtube))
        .merge(lull_library::router(library))
        .merge(lull_discovery::router(discovery))
        .merge(lull_lastfm::router(lastfm))
        .merge(lull_lyrics::router(lyrics))
        .merge(lull_collection::router(collection))
        .merge(lull_skins::router(skins))
        .merge(lull_themes::router(themes))
        .merge(lull_core::pictures::router(ctx.pictures.clone()))
        // Subsonic apps sign in with an app password or API key; the gate leaves /rest to it.
        .merge(lull_subsonic::router(subsonic))
        .fallback(web::serve))
}

/// The running crates' routes and the web UI. Waits while the crates restart.
async fn crates(State(hub): State<Arc<Hub>>, req: Request) -> Response {
    hub.router().await.oneshot(req).await.into_response()
}

/// Always 200 while the process serves: a dependency being down is reported, not fatal.
async fn health(State(hub): State<Arc<Hub>>) -> Json<serde_json::Value> {
    let ctx = hub.ctx().await;
    let flags: Vec<&str> = ctx.config.flags.names().collect();
    Json(serde_json::json!({
        "version": lull_core::build::version(),
        "build": lull_core::build::build(),
        "services": ctx.status.snapshot(),
        "flags": flags,
    }))
}
