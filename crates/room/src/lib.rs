//! Listen-along rooms (ADR-0106, docs/context/listen-along.md): friends follow a host's queue and position.
//!
//! This crate holds the two server halves. The **room endpoint** (`relay`, the `lull-room-relay` program) is a
//! neutral relay of encrypted state that anyone can run behind their own HTTPS; lull does not operate one. The
//! **bridge** (`bridge`) is the hub's room-only route to the endpoint its listener configured. The rooms
//! themselves (invitations, encryption, the queue and the clock) are in the player, `web/room.js`.

mod bridge;
mod relay;

use std::sync::Arc;

use axum::Router;
use lull_core::{Ctx, Error, Result};

pub use relay::{Relay, router as relay_router};

/// Runs the room endpoint until the process ends: plain HTTP on `LULL_ROOM_RELAY_LISTEN` (default `127.0.0.1:8099`), for
/// the listener's own HTTPS in front. It keeps rooms in memory and writes no access log. Both `lull-room-relay` and
/// `lull room-relay` run it.
pub async fn serve_relay() -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listen: std::net::SocketAddr = std::env::var("LULL_ROOM_RELAY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8099".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("lull room endpoint listens on {listen}");
    axum::serve(listener, relay_router(Arc::new(Relay::default()))).await?;
    Ok(())
}

/// The hub's bridge, for a hub with the `listen-along` switch on.
pub fn router(ctx: &Ctx) -> Result<Router> {
    let bridge = bridge::Bridge::new(ctx.config.room_relay.clone(), ctx.config.room_proxy.clone())
        .map_err(|e| Error::internal(format!("room bridge: {e}")))?;
    Ok(bridge::router(Arc::new(bridge)))
}
