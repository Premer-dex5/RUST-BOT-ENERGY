use std::{
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant as StdInstant, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Request, StatusCode, Url,
    header::{HeaderValue, RETRY_AFTER},
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use tokio::time::{Instant, sleep_until};

use crate::state::{Account, BlockhashState, Pubkey};

use super::NetworkError;

pub const ACCOUNT_BATCH_LIMIT: usize = 100;
const REQUEST_START_INTERVAL: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(15));
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
const MIN_RETRY_AFTER: Duration = Duration::from_millis(250);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
static REQUEST_PACER: RequestPacer = RequestPacer::new();
const SEND_TRANSACTION: &str = "sendTransaction";

struct PacingState {
    next_start: Option<Instant>,
    cooldown_until: Option<Instant>,
}

struct RequestPacer {
    queue: tokio::sync::Mutex<()>,
    state: Mutex<PacingState>,
    rate_limit_hits: AtomicU64,
}

pub(super) type TradePermit = PacingPermit<'static>;

pub(super) struct PacingPermit<'a> {
    pacer: &'a RequestPacer,
    _turn: tokio::sync::MutexGuard<'a, ()>,
    cutoff: StdInstant,
    started: bool,
}

impl PacingPermit<'_> {
    /// Validate the turn at common transport admission. A new cooldown
    /// from an in-flight RPC may have appeared since the turn was taken.
    pub(super) fn start_at(&mut self, now: StdInstant) -> Result<bool, NetworkError> {
        if self.started || now >= self.cutoff {
            return Ok(false);
        }
        let Some(mut state) = self.pacer.try_lock_state()? else {
            return Ok(false);
        };
        let now = now.max(StdInstant::now());
        if now >= self.cutoff {
            return Ok(false);
        }
        let now = Instant::from_std(now);
        if state
            .next_start
            .max(state.cooldown_until)
            .is_some_and(|eligible| eligible > now)
        {
            return Ok(false);
        }
        state.next_start = Some(now + REQUEST_START_INTERVAL);
        self.started = true;
        Ok(true)
    }

    fn release_for_request(self) -> Result<(), NetworkError> {
        if !self.started {
            return Err(NetworkError::Config("trade request was not admitted"));
        }
        // The FIFO turn is still held. Space the next admission from the
        // actual client invocation even if the common dispatch was delayed.
        let mut state = self.pacer.lock_state()?;
        state.next_start = state
            .next_start
            .max(Some(Instant::now() + REQUEST_START_INTERVAL));
        Ok(())
    }
}

impl RequestPacer {
    const fn new() -> Self {
        Self {
            queue: tokio::sync::Mutex::const_new(()),
            state: Mutex::new(PacingState {
                next_start: None,
                cooldown_until: None,
            }),
            rate_limit_hits: AtomicU64::new(0),
        }
    }

    async fn admit(&self) -> Result<(), NetworkError> {
        // Hold one FIFO position while waiting. Cancellation releases the position
        // without reserving any future start; idle time never accumulates credits.
        let _turn = self.queue.lock().await;
        loop {
            let eligible_at = {
                let mut state = self.lock_state()?;
                let now = Instant::now();
                match state.next_start.max(state.cooldown_until) {
                    Some(eligible_at) if eligible_at > now => eligible_at,
                    _ => {
                        state.next_start = Some(now + REQUEST_START_INTERVAL);
                        return Ok(());
                    }
                }
            };
            sleep_until(eligible_at).await;
        }
    }

    fn try_trade_permit(
        &self,
        cutoff: StdInstant,
    ) -> Result<Option<PacingPermit<'_>>, NetworkError> {
        let Ok(turn) = self.queue.try_lock() else {
            return Ok(None);
        };
        let Some(state) = self.try_lock_state()? else {
            return Ok(None);
        };
        let now = Instant::now();
        if now >= Instant::from_std(cutoff)
            || state
                .next_start
                .max(state.cooldown_until)
                .is_some_and(|at| at > now)
        {
            return Ok(None);
        }
        Ok(Some(PacingPermit {
            pacer: self,
            _turn: turn,
            cutoff,
            started: false,
        }))
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, PacingState>, NetworkError> {
        self.state
            .lock()
            .map_err(|_| NetworkError::Http("request pacing unavailable"))
    }

    fn try_lock_state(
        &self,
    ) -> Result<Option<std::sync::MutexGuard<'_, PacingState>>, NetworkError> {
        match self.state.try_lock() {
            Ok(state) => Ok(Some(state)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(NetworkError::Http("request pacing unavailable")),
        }
    }

    fn rate_limited(&self, delay: Duration) -> Result<(), NetworkError> {
        self.rate_limit_hits.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock_state()?;
        state.cooldown_until = state.cooldown_until.max(Some(Instant::now() + delay));
        Ok(())
    }
}

fn retry_after(value: Option<&HeaderValue>, now: SystemTime) -> Duration {
    let delay = value.and_then(|value| {
        let value = value.to_str().ok()?.trim();
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(
                value
                    .parse::<u64>()
                    .map_or(MAX_RETRY_AFTER, Duration::from_secs),
            );
        }
        let date = httpdate::parse_http_date(value).ok()?;
        Some(date.duration_since(now).unwrap_or_default())
    });
    delay
        .unwrap_or(DEFAULT_RETRY_AFTER)
        .clamp(MIN_RETRY_AFTER, MAX_RETRY_AFTER)
}

pub struct AccountRead {
    pub slot: u64,
    pub rows: Vec<Option<Account>>,
}

pub struct AccountKeys {
    pub slot: u64,
    pub addresses: Vec<Pubkey>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulationValue {
    pub err: Option<Value>,
    pub logs: Option<Vec<String>>,
    pub units_consumed: Option<u64>,
    pub loaded_addresses: Option<Value>,
}

pub struct SimulationRead {
    pub slot: u64,
    pub value: SimulationValue,
}

pub struct Rpc {
    client: Client,
    endpoint: Url,
    request_id: AtomicU64,
    requests_started: AtomicU64,
}

pub(super) struct PreparedTrade {
    id: u64,
    request: Request,
}

#[derive(Deserialize)]
struct Response<T> {
    context: Context,
    value: T,
}

#[derive(Deserialize)]
struct Context {
    slot: u64,
}

#[derive(Deserialize)]
struct Row {
    lamports: u64,
    owner: String,
    executable: bool,
    data: (String, String),
}

impl Rpc {
    pub fn new(endpoint: &str) -> Result<Self, NetworkError> {
        let endpoint = Url::parse(endpoint).map_err(|_| NetworkError::Config("invalid RPC URL"))?;
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(NetworkError::Config("RPC must use HTTPS"));
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(4))
            .tcp_nodelay(true)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| NetworkError::Config("cannot create the RPC client"))?;
        Ok(Self {
            client,
            endpoint,
            request_id: AtomicU64::new(1),
            requests_started: AtomicU64::new(0),
        })
    }

    pub fn requests_started(&self) -> u64 {
        self.requests_started.load(Ordering::Relaxed)
    }

    pub fn rate_limit_hits(&self) -> u64 {
        REQUEST_PACER.rate_limit_hits.load(Ordering::Relaxed)
    }

    /// The trade tracker has only the ledger reads required for settlement proof.
    pub(crate) async fn tracker_call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
        deadline: Instant,
    ) -> Result<Option<T>, NetworkError> {
        if !matches!(
            method,
            "getSignatureStatuses" | "getTransaction" | "getEpochInfo" | "getVersion"
        ) {
            return Err(NetworkError::Config("unapproved tracking RPC method"));
        }
        REQUEST_PACER.admit().await?;
        if Instant::now() >= deadline {
            return Ok(None);
        }
        self.send_admitted(method, params).await.map(Some)
    }

    pub(crate) fn validate_triton_trade_endpoint(&self) -> Result<(), NetworkError> {
        let host = self.endpoint.host_str().unwrap_or_default();
        let triton = host == "fra.rpcpool.com"
            || host
                .strip_suffix(".mainnet.rpcpool.com")
                .is_some_and(|name| !name.is_empty() && !name.contains('.'));
        if !triton || self.endpoint.port_or_known_default() != Some(443) {
            return Err(NetworkError::Config(
                "dual submission requires the configured Triton Mainnet HTTPS RPC",
            ));
        }
        Ok(())
    }

    pub(super) fn prepare_trade_wire(&self, wire: &[u8]) -> Result<PreparedTrade, NetworkError> {
        self.validate_triton_trade_endpoint()?;
        let (id, request) = self.build_request(SEND_TRANSACTION, triton_trade_params(wire))?;
        Ok(PreparedTrade { id, request })
    }

    pub(super) fn try_trade_permit(
        &self,
        cutoff: StdInstant,
    ) -> Result<Option<TradePermit>, NetworkError> {
        REQUEST_PACER.try_trade_permit(cutoff)
    }

    pub(super) async fn execute_prepared_trade(
        &self,
        prepared: PreparedTrade,
        permit: TradePermit,
    ) -> Result<String, NetworkError> {
        permit.release_for_request()?;
        self.execute_request(SEND_TRANSACTION, prepared.id, prepared.request)
            .await
    }

    pub(super) async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<T, NetworkError> {
        REQUEST_PACER.admit().await?;
        self.send_admitted(method, params).await
    }

    async fn send_admitted<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<T, NetworkError> {
        let (id, request) = self.build_request(method, params)?;
        self.execute_request(method, id, request).await
    }

    fn build_request(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<(u64, Request), NetworkError> {
        let id = self.request_id.fetch_add(1, Ordering::Relaxed);
        let request = self
            .client
            .post(self.endpoint.clone())
            .json(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .build()
            .map_err(|_| NetworkError::Http("request build"))?;
        Ok((id, request))
    }

    async fn execute_request<T: DeserializeOwned>(
        &self,
        method: &'static str,
        id: u64,
        request: Request,
    ) -> Result<T, NetworkError> {
        self.requests_started.fetch_add(1, Ordering::Relaxed);
        let response = self.client.execute(request).await.map_err(|error| {
            NetworkError::Http(if error.is_timeout() {
                "timeout"
            } else {
                "connection"
            })
        })?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let delay = retry_after(response.headers().get(RETRY_AFTER), SystemTime::now());
            REQUEST_PACER.rate_limited(delay)?;
            eprintln!(
                "{}",
                json!({
                    "stage":"RPC_RATE_LIMITED", "method":method, "http_status":429,
                    "cooldown_ms":delay.as_millis()
                })
            );
            return Err(NetworkError::HttpRateLimited { method });
        }
        if !response.status().is_success() {
            return Err(NetworkError::Http("non-success response"));
        }
        let response: Value = response
            .json()
            .await
            .map_err(|_| NetworkError::Response(method))?;
        if response.get("id").and_then(Value::as_u64) != Some(id) {
            return Err(NetworkError::Response(method));
        }
        if let Some(error) = response.get("error") {
            return Err(NetworkError::Rpc {
                method,
                code: error["code"].as_i64().unwrap_or_default(),
            });
        }
        serde_json::from_value(
            response
                .get("result")
                .cloned()
                .ok_or(NetworkError::Response(method))?,
        )
        .map_err(|_| NetworkError::Response(method))
    }

    pub async fn get_multiple_accounts(
        &self,
        addresses: &[Pubkey],
        min_context_slot: Option<u64>,
    ) -> Result<AccountRead, NetworkError> {
        self.read_accounts(addresses, min_context_slot, "finalized")
            .await
    }

    pub async fn get_processed_accounts(
        &self,
        addresses: &[Pubkey],
    ) -> Result<AccountRead, NetworkError> {
        self.read_accounts(addresses, None, "processed").await
    }

    /// Only zero-signature, non-submittable v0 transactions can enter this method.
    pub async fn simulate_unsigned_v0(
        &self,
        transaction: &VersionedTransaction,
        min_context_slot: u64,
    ) -> Result<SimulationRead, NetworkError> {
        const METHOD: &str = "simulateTransaction";
        let VersionedMessage::V0(message) = &transaction.message else {
            return Err(NetworkError::Config("simulation needs a v0 message"));
        };
        if message.header.num_required_signatures != 1
            || transaction.signatures.as_slice() != [Signature::default()]
        {
            return Err(NetworkError::Config(
                "simulation requires one placeholder signature",
            ));
        }
        let wire = wincode::serialize(transaction)
            .map_err(|_| NetworkError::Config("cannot serialize simulation"))?;
        if wire.len() > crate::tx::builder::MAX_WIRE_BYTES {
            return Err(NetworkError::Config(
                "simulation transaction exceeds the packet limit",
            ));
        }
        let response: Response<SimulationValue> = self.call(METHOD, json!([
            STANDARD.encode(wire), {"encoding":"base64", "commitment":"finalized", "replaceRecentBlockhash":true,
             "sigVerify":false, "minContextSlot":min_context_slot}
        ])).await?;
        if response.context.slot < min_context_slot {
            return Err(NetworkError::Response(METHOD));
        }
        Ok(SimulationRead {
            slot: response.context.slot,
            value: response.value,
        })
    }

    async fn read_accounts(
        &self,
        addresses: &[Pubkey],
        min_context_slot: Option<u64>,
        commitment: &'static str,
    ) -> Result<AccountRead, NetworkError> {
        const METHOD: &str = "getMultipleAccounts";
        if addresses.is_empty() || addresses.len() > ACCOUNT_BATCH_LIMIT {
            return Err(NetworkError::Config(
                "getMultipleAccounts batch must be 1..=100 addresses",
            ));
        }
        let mut options = json!({"encoding":"base64", "commitment":commitment});
        if let Some(value) = min_context_slot {
            options["minContextSlot"] = json!(value);
        }
        let addresses: Vec<_> = addresses.iter().map(ToString::to_string).collect();
        let result: Response<Vec<Option<Row>>> =
            self.call(METHOD, json!([addresses, options])).await?;
        if result.value.len() != addresses.len()
            || min_context_slot.is_some_and(|min| result.context.slot < min)
        {
            return Err(NetworkError::Response(METHOD));
        }
        let rows = result
            .value
            .into_iter()
            .map(|value| {
                value
                    .map(|row| {
                        if row.data.1 != "base64" {
                            return Err(NetworkError::Response(METHOD));
                        }
                        let owner = row
                            .owner
                            .parse()
                            .map_err(|_| NetworkError::Response(METHOD))?;
                        let bytes = STANDARD
                            .decode(row.data.0)
                            .map_err(|_| NetworkError::Response(METHOD))?;
                        Ok(Account::new(owner, bytes, row.lamports, row.executable))
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(AccountRead {
            slot: result.context.slot,
            rows,
        })
    }

    pub async fn discover_accounts(
        &self,
        program: Pubkey,
        size: Option<u64>,
        mints: &[(usize, Pubkey)],
    ) -> Result<AccountKeys, NetworkError> {
        const METHOD: &str = "getProgramAccounts";
        if mints.is_empty() {
            return Err(NetworkError::Config("RPC discovery requires a pair filter"));
        }
        #[derive(Deserialize)]
        struct Address {
            pubkey: String,
        }
        let mut filters: Vec<_> = mints
            .iter()
            .map(|(offset, key)| json!({"memcmp":{"offset":offset,"bytes":key.to_string()}}))
            .collect();
        if let Some(size) = size {
            filters.push(json!({"dataSize":size}));
        }
        let result: Response<Vec<Address>> = self
            .call(
                METHOD,
                json!([program.to_string(),{
                    "withContext":true, "commitment":"finalized", "encoding":"base64",
                    "dataSlice":{"offset":0,"length":0},"filters":filters
                }]),
            )
            .await?;
        let addresses = result
            .value
            .into_iter()
            .map(|row| row.pubkey.parse())
            .collect::<Result<Vec<Pubkey>, _>>()
            .map_err(|_| NetworkError::Response(METHOD))?;
        Ok(AccountKeys {
            slot: result.context.slot,
            addresses,
        })
    }

    pub async fn latest_blockhash(&self) -> Result<BlockhashState, NetworkError> {
        const METHOD: &str = "getLatestBlockhash";
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Hash {
            blockhash: String,
            last_valid_block_height: u64,
        }
        let response: Response<Hash> = self
            .call(METHOD, json!([{"commitment":"confirmed"}]))
            .await?;
        let blockhash = response
            .value
            .blockhash
            .parse::<Pubkey>()
            .map_err(|_| NetworkError::Response(METHOD))?;
        Ok(BlockhashState {
            context_slot: response.context.slot,
            blockhash: blockhash.to_bytes(),
            last_valid_block_height: response.value.last_valid_block_height,
        })
    }
}

pub(super) fn triton_trade_params(wire: &[u8]) -> Value {
    json!([
        STANDARD.encode(wire),
        {
            "encoding":"base64",
            "skipPreflight":true,
            "maxRetries":0,
            "preflightCommitment":"confirmed"
        }
    ])
}


