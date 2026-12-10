//! `lull-room-relay`: the room endpoint for listen-along rooms (docs/context/listen-along.md#the-room-endpoint). The
//! same endpoint is `lull room-relay` in the hub's binary and container image.

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    lull_room::serve_relay().await
}
