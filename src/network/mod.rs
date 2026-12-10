use thiserror::Error;

mod bridge_filter;
mod cpi_program;
pub mod discovery;
mod discovery_pairs;
pub mod engine;
pub mod indexer;
pub mod laserstream;
pub mod maintenance;
pub mod observe;
mod post_quote_snapshot;
pub mod probe_wallet;
pub mod rpc;
pub mod sender;
pub mod setup_transport;
pub mod shreds;
mod stream_bank;
mod stream_warmup;
pub mod wallet_prepare;

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("invalid network configuration: {0}")]
    Config(&'static str),
    #[error("RPC HTTP request failed ({0})")]
    Http(&'static str),
    #[error("RPC HTTP request {method} rate limited (429)")]
    HttpRateLimited { method: &'static str },
    #[error("DEX Screener lookup failed: {0}")]
    Discovery(&'static str),
    #[error("RPC request {method} failed with code {code}")]
    Rpc { method: &'static str, code: i64 },
    #[error("invalid RPC response for {0}")]
    Response(&'static str),
    #[error("LaserStream failed: {0}")]
    Stream(&'static str),
    #[error(transparent)]
    Quote(#[from] crate::dex::QuoteError),
}
