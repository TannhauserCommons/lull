//! `lull-room-relay`: the room endpoint for listen-along rooms (docs/context/listen-along.md#running-the-room-endpoint).
//! It speaks plain HTTP on `LULL_ROOM_RELAY_LISTEN` (default `127.0.0.1:8099`); put your own HTTPS in front of it.
//! It keeps rooms in memory and writes no access log.

use std::net::SocketAddr;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listen: SocketAddr = std::env::var("LULL_ROOM_RELAY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8099".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("lull-room-relay listens on {listen}");
    let app = lull_room::relay_router(Arc::new(lull_room::Relay::default()));
    axum::serve(listener, app).await?;
    Ok(())
}
