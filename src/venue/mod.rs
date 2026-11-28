//! Everything Hyperliquid-specific lives under `venue`.
//! Strategy, risk and execution code never touch raw JSON or wire formats.

pub mod exchange;
pub mod feed;
pub mod info;
pub mod meta;
pub mod wire;
pub mod ws;

use std::time::Duration;

use anyhow::Result;

pub const MAINNET_API: &str = "https://api.hyperliquid.xyz";
pub const MAINNET_WS: &str = "wss://api.hyperliquid.xyz/ws";
pub const TESTNET_API: &str = "https://api.hyperliquid-testnet.xyz";
pub const TESTNET_WS: &str = "wss://api.hyperliquid-testnet.xyz/ws";

/// One shared, warm, low-latency HTTP client for `/info` and `/exchange`.
pub fn http_client(timeout_ms: u64) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_while_idle(true)
        .connect_timeout(Duration::from_millis(timeout_ms.min(3000)))
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent(concat!("hip4-bot/", env!("CARGO_PKG_VERSION")))
        .build()?)
}
