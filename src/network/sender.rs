//! Single-transaction delivery through reusable HTTPS clients.
//! https://www.helius.dev/docs/sending-transactions/sender
//! https://www.helius.dev/docs/sending-transactions/sender-swqos-only
//! https://docs.jito.wtf/lowlatencytxnsend/
//! https://docs.triton.one/solana/sending-transactions

use std::{
    collections::hash_map::RandomState,
    future::Future,
    hash::BuildHasher,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Url, Version};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use solana_pubkey::pubkey;
use solana_signature::Signature;
use thiserror::Error;

use crate::{state::Pubkey, tx::builder::HotPathDeadline};

use super::{
    NetworkError,
    rpc::{PreparedTrade, Rpc, TradePermit},
};

pub const GATEKEEPER_SENDER: &str = "https://beta.helius-rpc.com/fast";
pub const JITO_FRANKFURT_SENDER: &str =
    "https://frankfurt.mainnet.block-engine.jito.wtf/api/v1/transactions";
pub const OFFICIAL_TIP_ACCOUNTS: [Pubkey; 10] = [
    pubkey!("4ACfpUFoaSD9bfPdeu6DBt89gB6ENTeHBXCAi87NhDEE"),
    pubkey!("D2L6yPZ2FmmmTKPgzaMKdhu6EWZcTpLy1Vhx8uvZe7NZ"),
    pubkey!("9bnz4RShgq1hAnLnZbP8kbgBg1kEmcJBYQq3gQbmnSta"),
    pubkey!("5VY91ws6B2hMmBFRsXkoAAdsPHBJwRfBht4DXox3xkwn"),
    pubkey!("2nyhqdwKcJZR2vcqCyrYsaPVdAnFoJjiksCXJ7hfEYgD"),
    pubkey!("2q5pghRs6arqVjRvT5gfgWfWcHWmw1ZuCzphgd5KfWGJ"),
    pubkey!("wyvPkWjVZz1M8fHQnMMCDTQDbkManefNNhweYk5WkcF"),
    pubkey!("3KCKozbAaF75qEU33jtzozcJ29yJuaLJTy2jFdzUY8bT"),
    pubkey!("4vieeGHPYPG2MmyPRcYjdiDmmhN3ww7hsFNap8pVN3Ey"),
    pubkey!("4TQLFNWK8AovT1gFvda5jfw2oJeRMKEmw7aH6MGBJ3or"),
];
const JITO_TIP_ACCOUNTS: [Pubkey; 8] = [
    pubkey!("96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5"),
    pubkey!("HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe"),
    pubkey!("Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY"),
    pubkey!("ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49"),
    pubkey!("DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh"),
    pubkey!("ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt"),
    pubkey!("DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL"),
    pubkey!("3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT"),
];

pub fn is_official_tip_account(account: &Pubkey) -> bool {
    OFFICIAL_TIP_ACCOUNTS.contains(account) || JITO_TIP_ACCOUNTS.contains(account)
}

/// A separate randomized non-secret selection avoids repeatedly writing the same
/// tip account and does not depend on wallet keys or transaction contents.
pub fn select_tip_account() -> Pubkey {
    select_from(&OFFICIAL_TIP_ACCOUNTS)
}

fn select_from(accounts: &[Pubkey]) -> Pubkey {
    let random = RandomState::new().hash_one(0_u8);
    accounts[(random % accounts.len() as u64) as usize]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderProvider {
    #[default]
    Helius,
    JitoFrankfurt,
    TritonJet,
}

impl SenderProvider {
    pub const fn minimum_tip_lamports(self, helius_mode: SenderMode) -> u64 {
        match self {
            Self::Helius => helius_mode.minimum_tip_lamports(),
            Self::JitoFrankfurt => 1_000,
            Self::TritonJet => 0,
        }
    }

    pub fn select_tip_account(self) -> Option<Pubkey> {
        match self {
            Self::Helius => Some(select_tip_account()),
            Self::JitoFrankfurt => Some(select_from(&JITO_TIP_ACCOUNTS)),
            Self::TritonJet => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderMode {
    #[default]
    SwqosOnly,
    Max,
}

impl SenderMode {
    pub const fn minimum_tip_lamports(self) -> u64 {
        match self {
            Self::SwqosOnly => 5_000,
            Self::Max => 1_000_000,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SenderError {
    #[error("transport requires its official HTTPS endpoint without embedded credentials")]
    Endpoint,
    #[error("transport requires its explicitly configured API credential")]
    MissingKey,
    #[error("transport credential cannot be encoded as an HTTP header")]
    InvalidKey,
    #[error("cannot initialize the HTTPS client")]
    Client,
    #[error("tip {actual} is below mode minimum {required}")]
    TipBelowMinimum { actual: u64, required: u64 },
    #[error("Triton Jet uses priority fees and requires zero external tip")]
    UnexpectedTip,
    #[error("signed packet has invalid length, signature count, or signature")]
    InvalidWire,
    #[error("Sender timeout; delivery is unknown")]
    Timeout,
    #[error("Sender connection error; delivery is unknown")]
    Connection,
    #[error("Sender HTTP status {0}")]
    Http(u16),
    #[error("Sender did not negotiate HTTP/2")]
    HttpVersion,
    #[error("Sender returned invalid RPC response")]
    Response,
    #[error("Sender rejected RPC request with code {0}")]
    Rpc(i64),
    #[error("Sender ACK does not match local signature")]
    SignatureMismatch,
    #[error("local admission blocked the POST")]
    AdmissionBlocked,
    #[error("STALE_HOT_PATH_REJECTED")]
    StaleHotPath { elapsed: Duration },
    #[error("dual submission requires the Jito Frankfurt sender")]
    DualProvider,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendReceipt {
    DryRun {
        signature: Signature,
    },
    Acknowledged {
        signature: Signature,
        /// Returned only for Jito when the Block Engine supplies x-bundle-id.
        bundle_id: Option<String>,
        /// Timestamp immediately before handing the prepared request to reqwest.
        post_started: Instant,
        acknowledged: Instant,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DualSendReceipt {
    DryRun {
        signature: Signature,
    },
    Submitted {
        jito: Result<SendReceipt, SenderError>,
        triton: Option<Result<SendReceipt, SenderError>>,
        post_started: Instant,
    },
}

#[derive(Clone, Copy)]
pub(super) struct PostWindow {
    closes_at: Instant,
    frame: HotPathDeadline,
}

impl PostWindow {
    pub(super) fn new(closes_at: Instant, frame: HotPathDeadline) -> Self {
        Self { closes_at, frame }
    }

    fn cutoff(self) -> Instant {
        self.closes_at.min(self.frame.first_stale())
    }

    pub(super) fn check(self, now: Instant) -> Result<(), SenderError> {
        let frame_cutoff = self.frame.first_stale();
        if self.closes_at <= frame_cutoff && now >= self.closes_at {
            return Err(SenderError::AdmissionBlocked);
        }
        if now >= frame_cutoff {
            return Err(SenderError::StaleHotPath {
                elapsed: self.frame.elapsed_at(now),
            });
        }
        Ok(())
    }
}

struct LiveSender {
    client: Client,
    endpoint: Url,
    warm_endpoint: Url,
    id: AtomicU64,
}

/// Constructing a dry-run sender allocates no HTTP client, reads no credential,
/// and cannot open a socket. Credential-bearing URLs are never formatted.
pub struct Sender {
    provider: SenderProvider,
    mode: SenderMode,
    live: Option<LiveSender>,
}

impl Sender {
    pub fn new(
        dry_run: bool,
        endpoint: &str,
        api_key: Option<&str>,
        mode: SenderMode,
    ) -> Result<Self, SenderError> {
        Self::new_for_provider(dry_run, SenderProvider::Helius, endpoint, api_key, mode)
    }

    pub fn new_for_provider(
        dry_run: bool,
        provider: SenderProvider,
        endpoint: &str,
        api_key: Option<&str>,
        mode: SenderMode,
    ) -> Result<Self, SenderError> {
        if dry_run {
            return Ok(Self {
                provider,
                mode,
                live: None,
            });
        }
        let api_key = api_key.filter(|key| !key.trim().is_empty());
        let mut endpoint = validated_endpoint(provider, endpoint)?;
        let mut warm_endpoint = endpoint.clone();
        let mut headers = HeaderMap::new();
        match provider {
            SenderProvider::Helius => {
                let key = api_key.ok_or(SenderError::MissingKey)?;
                warm_endpoint.set_path("/");
                warm_endpoint.query_pairs_mut().append_pair("api-key", key);
                let mut query = endpoint.query_pairs_mut();
                query.append_pair("api-key", key);
                if mode == SenderMode::SwqosOnly {
                    query.append_pair("swqos_only", "true");
                }
            }
            SenderProvider::JitoFrankfurt => {
                if let Some(key) = api_key {
                    headers.insert("x-jito-auth", credential_header(key)?);
                }
                warm_endpoint.set_path("/api/v1/getTipAccounts");
                endpoint.query_pairs_mut().append_pair("bundleOnly", "true");
            }
            SenderProvider::TritonJet => {
                let key = api_key.ok_or(SenderError::MissingKey)?;
                headers.insert("x-token", credential_header(key)?);
            }
        }
        let client = Client::builder()
            .https_only(true)
            .default_headers(headers)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_timeout(Duration::from_secs(5))
            .http2_keep_alive_while_idle(true)
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(60))
            .pool_idle_timeout(None)
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3));
        let client = if provider == SenderProvider::Helius {
            client.http2_prior_knowledge()
        } else {
            client
        };
        Ok(Self {
            provider,
            mode,
            live: Some(LiveSender {
                client: client.build().map_err(|_| SenderError::Client)?,
                endpoint,
                warm_endpoint,
                id: AtomicU64::new(1),
            }),
        })
    }

    /// Connection warmup is a read on the selected provider outside the hot path.
    pub async fn warm(&self) -> Result<(), SenderError> {
        let Some(live) = &self.live else {
            return Ok(());
        };
        let id = live.id.fetch_add(1, Ordering::Relaxed);
        let method = match self.provider {
            SenderProvider::JitoFrankfurt => "getTipAccounts",
            _ => "getHealth",
        };
        let request =
            live.client
                .post(live.warm_endpoint.clone())
                .json(&rpc_body(id, method, json!([])));
        let raw = request.send().await.map_err(classify_http_error)?;
        let response = read_response(raw, self.provider).await?;
        let result = rpc_result(id, &response)?;
        if self.provider == SenderProvider::JitoFrankfurt {
            verify_jito_tip_accounts(result)?;
        } else if result.as_str() != Some("ok") {
            return Err(SenderError::Response);
        }
        Ok(())
    }

    pub async fn send(
        &self,
        wire: &[u8],
        signature: Signature,
        tip_lamports: u64,
    ) -> Result<SendReceipt, SenderError> {
        self.send_with_post_hook(wire, signature, tip_lamports, || Ok(Instant::now()))
            .await
    }

    pub async fn send_with_post_hook(
        &self,
        wire: &[u8],
        signature: Signature,
        tip_lamports: u64,
        before_post: impl FnOnce() -> Result<Instant, SenderError>,
    ) -> Result<SendReceipt, SenderError> {
        let Some(live) = &self.live else {
            return Ok(SendReceipt::DryRun { signature });
        };
        let (id, request) = self.prepare_post(live, wire, signature, tip_lamports)?;
        let post_started = before_post()?;
        self.execute_post(live, id, request, signature, post_started)
            .await
    }

    /// There is one financial admission and one locally signed transaction.
    /// An immediately available Triton turn joins the Jito request. The
    /// caller applies the same admission checks when Jito sends alone.
    pub(super) async fn send_dual_with_post_hook(
        &self,
        rpc: &Rpc,
        wire: &[u8],
        signature: Signature,
        tip_lamports: u64,
        window: PostWindow,
        before_post: impl FnOnce(Option<&mut TradePermit>) -> Result<(Instant, bool), SenderError>,
    ) -> Result<DualSendReceipt, SenderError> {
        let Some(live) = &self.live else {
            return Ok(DualSendReceipt::DryRun { signature });
        };
        if self.provider != SenderProvider::JitoFrankfurt {
            return Err(SenderError::DualProvider);
        }
        window.check(Instant::now())?;
        let (id, request) = self.prepare_post(live, wire, signature, tip_lamports)?;
        let triton = rpc
            .try_trade_permit(window.cutoff())
            .map_err(classify_triton_error)?
            .map(|permit| {
                rpc.prepare_trade_wire(wire)
                    .map(|prepared| (prepared, permit))
            })
            .transpose()
            .map_err(classify_triton_error)?;
        dispatch_dual(
            |triton| before_post(triton.map(|(_, permit)| permit)),
            triton,
            |started| self.execute_post(live, id, request, signature, started),
            |started, (prepared, permit)| send_triton(rpc, prepared, permit, signature, started),
        )
        .await
    }

    fn prepare_post(
        &self,
        live: &LiveSender,
        wire: &[u8],
        signature: Signature,
        tip_lamports: u64,
    ) -> Result<(u64, reqwest::Request), SenderError> {
        let required = self.provider.minimum_tip_lamports(self.mode);
        if tip_lamports < required {
            return Err(SenderError::TipBelowMinimum {
                actual: tip_lamports,
                required,
            });
        }
        if self.provider == SenderProvider::TritonJet && tip_lamports != 0 {
            return Err(SenderError::UnexpectedTip);
        }
        if !(66..=1232).contains(&wire.len())
            || wire[0] != 1
            || &wire[1..65] != signature.as_ref()
            || signature == Signature::default()
        {
            return Err(SenderError::InvalidWire);
        }
        let id = live.id.fetch_add(1, Ordering::Relaxed);
        let request =
            live.client
                .post(live.endpoint.clone())
                .json(&send_body(self.provider, id, wire));
        let request = request.build().map_err(|_| SenderError::Client)?;
        Ok((id, request))
    }

    async fn execute_post(
        &self,
        live: &LiveSender,
        id: u64,
        request: reqwest::Request,
        signature: Signature,
        post_started: Instant,
    ) -> Result<SendReceipt, SenderError> {
        let raw = live
            .client
            .execute(request)
            .await
            .map_err(classify_http_error)?;
        let bundle_header = if self.provider == SenderProvider::JitoFrankfurt {
            raw.headers().get("x-bundle-id").cloned()
        } else {
            None
        };
        let response = read_response(raw, self.provider).await?;
        verify_ack(id, &response, signature)?;
        Ok(SendReceipt::Acknowledged {
            signature,
            bundle_id: bundle_header.as_ref().map(parse_bundle_id).transpose()?,
            post_started,
            acknowledged: Instant::now(),
        })
    }
}

pub(super) fn try_start_triton_pair(
    permit: &mut TradePermit,
    now: Instant,
) -> Result<bool, SenderError> {
    permit.start_at(now).map_err(classify_triton_error)
}

async fn dispatch_dual<P, J, T>(
    before_post: impl FnOnce(Option<&mut P>) -> Result<(Instant, bool), SenderError>,
    mut triton_request: Option<P>,
    jito: impl FnOnce(Instant) -> J,
    triton: impl FnOnce(Instant, P) -> T,
) -> Result<DualSendReceipt, SenderError>
where
    J: Future<Output = Result<SendReceipt, SenderError>>,
    T: Future<Output = Result<SendReceipt, SenderError>>,
{
    let (post_started, use_triton) = before_post(triton_request.as_mut())?;
    let (jito, triton) = match triton_request.filter(|_| use_triton) {
        Some(request) => {
            let (jito, triton) = tokio::join!(jito(post_started), triton(post_started, request));
            (jito, Some(triton))
        }
        None => (jito(post_started).await, None),
    };
    Ok(DualSendReceipt::Submitted {
        jito,
        triton,
        post_started,
    })
}

async fn send_triton(
    rpc: &Rpc,
    prepared: PreparedTrade,
    permit: TradePermit,
    signature: Signature,
    post_started: Instant,
) -> Result<SendReceipt, SenderError> {
    let ack = rpc
        .execute_prepared_trade(prepared, permit)
        .await
        .map_err(classify_triton_error)?;
    if ack.parse::<Signature>().ok() != Some(signature) {
        return Err(SenderError::SignatureMismatch);
    }
    Ok(SendReceipt::Acknowledged {
        signature,
        bundle_id: None,
        post_started,
        acknowledged: Instant::now(),
    })
}

fn classify_triton_error(error: NetworkError) -> SenderError {
    match error {
        NetworkError::Config(_) => SenderError::Endpoint,
        NetworkError::HttpRateLimited { .. } => SenderError::Http(429),
        NetworkError::Rpc { code, .. } => SenderError::Rpc(code),
        NetworkError::Response(_) => SenderError::Response,
        NetworkError::Http("timeout") => SenderError::Timeout,
        _ => SenderError::Connection,
    }
}

fn credential_header(key: &str) -> Result<HeaderValue, SenderError> {
    let mut value = HeaderValue::from_str(key).map_err(|_| SenderError::InvalidKey)?;
    value.set_sensitive(true);
    Ok(value)
}

fn validated_endpoint(provider: SenderProvider, endpoint: &str) -> Result<Url, SenderError> {
    let url = Url::parse(endpoint).map_err(|_| SenderError::Endpoint)?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SenderError::Endpoint);
    }
    let host = url.host_str().ok_or(SenderError::Endpoint)?;
    let approved = match provider {
        SenderProvider::Helius => host == "beta.helius-rpc.com" && url.path() == "/fast",
        SenderProvider::JitoFrankfurt => {
            host == "frankfurt.mainnet.block-engine.jito.wtf"
                && url.path() == "/api/v1/transactions"
        }
        SenderProvider::TritonJet => {
            url.path() == "/"
                && (host == "fra.rpcpool.com"
                    || host
                        .strip_suffix(".mainnet.rpcpool.com")
                        .is_some_and(|name| !name.is_empty() && !name.contains('.')))
        }
    };
    approved.then_some(url).ok_or(SenderError::Endpoint)
}

fn rpc_body(id: u64, method: &'static str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

fn send_body(provider: SenderProvider, id: u64, wire: &[u8]) -> Value {
    let options = match provider {
        // Jito's transaction endpoint already forces skipPreflight. The request
        // uses the documented transaction proxy encoding argument.
        SenderProvider::JitoFrankfurt => json!({"encoding":"base64"}),
        _ => json!({"encoding":"base64", "skipPreflight":true, "maxRetries":0}),
    };
    rpc_body(
        id,
        "sendTransaction",
        json!([STANDARD.encode(wire), options]),
    )
}

fn classify_http_error(error: reqwest::Error) -> SenderError {
    if error.is_timeout() {
        SenderError::Timeout
    } else {
        SenderError::Connection
    }
}

async fn read_response(
    response: reqwest::Response,
    provider: SenderProvider,
) -> Result<Value, SenderError> {
    if !response.status().is_success() {
        return Err(SenderError::Http(response.status().as_u16()));
    }
    if provider == SenderProvider::Helius && response.version() != Version::HTTP_2 {
        return Err(SenderError::HttpVersion);
    }
    response.json().await.map_err(|error| {
        if error.is_timeout() {
            SenderError::Timeout
        } else {
            SenderError::Response
        }
    })
}

fn parse_bundle_id(header: &HeaderValue) -> Result<String, SenderError> {
    let id = header.to_str().map_err(|_| SenderError::Response)?;
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SenderError::Response);
    }
    Ok(id.to_owned())
}

fn verify_jito_tip_accounts(result: &Value) -> Result<(), SenderError> {
    let accounts = result.as_array().ok_or(SenderError::Response)?;
    if accounts.len() != JITO_TIP_ACCOUNTS.len()
        || !JITO_TIP_ACCOUNTS.iter().all(|account| {
            accounts.iter().any(|entry| {
                entry
                    .as_str()
                    .and_then(|value| value.parse::<Pubkey>().ok())
                    == Some(*account)
            })
        })
    {
        return Err(SenderError::Response);
    }
    Ok(())
}

fn rpc_result(id: u64, response: &Value) -> Result<&Value, SenderError> {
    if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || response.get("id").and_then(Value::as_u64) != Some(id)
    {
        return Err(SenderError::Response);
    }
    if let Some(error) = response.get("error") {
        return Err(SenderError::Rpc(
            error
                .get("code")
                .and_then(Value::as_i64)
                .ok_or(SenderError::Response)?,
        ));
    }
    response.get("result").ok_or(SenderError::Response)
}

fn verify_ack(id: u64, response: &Value, signature: Signature) -> Result<(), SenderError> {
    let value = rpc_result(id, response)?
        .as_str()
        .ok_or(SenderError::Response)?;
    if value.parse::<Signature>().ok() != Some(signature) {
        return Err(SenderError::SignatureMismatch);
    }
    Ok(())
}


