//! Exact Geyser subscriptions through Helius SDK replay or standard Triton Yellowstone.
//! https://docs.rs/helius-laserstream/2.0.0/helius_laserstream/
//! https://github.com/rpcpool/yellowstone-grpc
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
pub use helius_laserstream::grpc::SlotStatus;
use helius_laserstream::{
    ChannelOptions, LaserstreamConfig, LaserstreamError,
    grpc::{
        CommitmentLevel, SubscribeRequest, SubscribeRequestFilterAccounts,
        SubscribeRequestFilterSlots, SubscribeRequestPing, SubscribeUpdate,
        subscribe_update::UpdateOneof,
    },
    subscribe,
};
use http_body::{Body, Frame};
use laserstream_core_proto::{
    geyser::geyser_client::GeyserClient,
    tonic::{
        self, Code, Request, Status, Streaming,
        body::Body as TonicBody,
        codec::CompressionEncoding,
        codegen::{BoxFuture, Bytes, Service, http},
        metadata::{Ascii, MetadataValue},
        transport::{Channel, ClientTlsConfig, Endpoint},
    },
};
use prost::Message;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant as TokioInstant, sleep};

use crate::network::NetworkError;
use crate::state::{Account, Pubkey};


const ACCOUNT_FILTER: &str = "pool_accounts";
const SLOT_FILTER: &str = "slot_progress";
const STALL_AFTER: Duration = Duration::from_secs(3);
const MAX_TRACKED_SLOTS: usize = 16_384;
const TRITON_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const TRITON_RETRY_DELAY: Duration = Duration::from_secs(1);
const TRITON_REPLAY_REWIND_SLOTS: u64 = 31;
const TRITON_MAX_CONSECUTIVE_FAILURES: u32 = 8;
const TRITON_EGRESS_USD_PER_GB: f64 = 0.08;

pub const FRANKFURT_ENDPOINT: &str = "https://laserstream-mainnet-fra.helius-rpc.com";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamProvider {
    #[default]
    Helius,
    Triton,
}

/// Credentials are supplied by the process configuration.
#[derive(Clone)]
pub struct StreamConfig {
    pub endpoint: String,
    pub api_key: String,
    pub provider: StreamProvider,
}

#[derive(Debug, Default)]
pub struct StreamMetrics {
    triton: AtomicBool,
    updates: AtomicU64,
    uncompressed_protobuf_bytes: AtomicU64,
    received_grpc_body_bytes: AtomicU64,
    received_zstd_encoding: AtomicBool,
    reconnect_attempts: AtomicU64,
    replay_fallbacks: AtomicU64,
    stalls: AtomicU64,
    slot_continuity: Mutex<SlotContinuity>,
}

/// Decoded protobuf payload lengths are re-encoded in both paths and can omit
/// SDK control frames or unknown protobuf fields. Triton body metrics measure
/// actual inbound gRPC DATA bytes before decompression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct StreamUsage {
    pub provider: StreamProvider,
    pub updates: u64,
    pub uncompressed_protobuf_bytes: u64,
    /// Helius estimate, zero for Triton (not applicable).
    pub estimated_helius_credits: f64,
    /// Triton gRPC response bodies including the gRPC message envelopes and
    /// actual compression, excluding HTTP/2 framing, headers and TLS.
    pub received_grpc_body_bytes: Option<u64>,
    pub received_grpc_body_mb: Option<f64>,
    pub received_zstd_encoding: Option<bool>,
    /// Body-only estimate at $0.08 per decimal GB, not provider billing.
    pub estimated_triton_traffic_usd: Option<f64>,
    /// Periods without a locally relevant decoded update, including startup.
    pub stalls: u64,
    /// Triton attempts after the initial connection. Helius reconnects internally.
    pub reconnects: Option<u64>,
    /// Triton was unable to replay its cursor and retried live without replay.
    pub replay_fallbacks: Option<u64>,
    pub slot_continuity: SlotContinuityUsage,
}

/// Slot numbers follow finalized parent links, so protocol-skipped numbers are
/// excluded. The initial processed observation bounds the comparable window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SlotContinuityUsage {
    pub first_processed_slot: Option<u64>,
    pub last_finalized_slot: Option<u64>,
    pub processed_slots_observed: usize,
    pub finalized_slots_observed: usize,
    pub canonical_slots_checked: usize,
    /// Lower bound when the canonical chain is incomplete.
    pub known_canonical_slots_missing_processed: usize,
    pub missing_finalized_parent_notices: usize,
    pub unknown_finalized_parents: usize,
    pub conflicting_finalized_parents: usize,
    /// Finalized notices outside the checked ancestry when it reaches the boundary.
    pub off_chain_finalized_slots: Option<usize>,
    pub canonical_chain_complete: bool,
    pub history_truncated: bool,
}

impl StreamMetrics {
    fn record(&self, update: &SubscribeUpdate) {
        self.uncompressed_protobuf_bytes
            .fetch_add(update.encoded_len() as u64, Ordering::Relaxed);
        self.updates.fetch_add(1, Ordering::Relaxed);
    }

    fn record_slot(&self, slot: u64, parent: Option<u64>, status: SlotStatus) {
        if matches!(
            status,
            SlotStatus::SlotProcessed | SlotStatus::SlotFinalized
        ) && let Ok(mut continuity) = self.slot_continuity.lock()
        {
            continuity.record(slot, parent, status);
        }
    }

    pub fn bytes(&self) -> u64 {
        self.uncompressed_protobuf_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn record_managed_reconnect(&self) {
        self.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> StreamUsage {
        let uncompressed_protobuf_bytes = self.bytes();
        let triton = self.triton.load(Ordering::Relaxed);
        let received_grpc_body_bytes =
            triton.then(|| self.received_grpc_body_bytes.load(Ordering::Relaxed));
        StreamUsage {
            provider: if triton {
                StreamProvider::Triton
            } else {
                StreamProvider::Helius
            },
            updates: self.updates.load(Ordering::Relaxed),
            uncompressed_protobuf_bytes,
            // Helius bills 20 credits per decimal MB of uncompressed data.
            // https://www.helius.dev/pricing
            // https://github.com/helius-labs/core-ai/blob/main/helius-plugin/skills/build/references/laserstream.md
            estimated_helius_credits: if triton {
                0.0
            } else {
                uncompressed_protobuf_bytes as f64 * (20.0 / 1_000_000.0)
            },
            received_grpc_body_bytes,
            received_grpc_body_mb: received_grpc_body_bytes.map(|bytes| bytes as f64 / 1_000_000.0),
            received_zstd_encoding: triton
                .then(|| self.received_zstd_encoding.load(Ordering::Relaxed)),
            estimated_triton_traffic_usd: received_grpc_body_bytes
                .map(|bytes| bytes as f64 * (TRITON_EGRESS_USD_PER_GB / 1_000_000_000.0)),
            stalls: self.stalls.load(Ordering::Relaxed),
            reconnects: triton.then(|| self.reconnect_attempts.load(Ordering::Relaxed)),
            replay_fallbacks: triton.then(|| self.replay_fallbacks.load(Ordering::Relaxed)),
            slot_continuity: self
                .slot_continuity
                .lock()
                .map(|continuity| continuity.snapshot())
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Default)]
struct SlotEvidence {
    processed: bool,
    finalized: bool,
    finalized_parent: Option<u64>,
    conflicting_parent: bool,
}

#[derive(Debug, Default)]
struct SlotContinuity {
    first_processed: Option<u64>,
    slots: BTreeMap<u64, SlotEvidence>,
    history_truncated: bool,
}

impl SlotContinuity {
    fn record(&mut self, slot: u64, parent: Option<u64>, status: SlotStatus) {
        let evidence = self.slots.entry(slot).or_default();
        match status {
            SlotStatus::SlotProcessed => {
                self.first_processed.get_or_insert(slot);
                evidence.processed = true;
            }
            SlotStatus::SlotFinalized => {
                evidence.finalized = true;
                if let Some(parent) = parent {
                    evidence.conflicting_parent |= parent >= slot
                        || evidence
                            .finalized_parent
                            .is_some_and(|known| known != parent);
                    evidence.finalized_parent.get_or_insert(parent);
                }
            }
            _ => return,
        }
        if self.slots.len() > MAX_TRACKED_SLOTS {
            self.slots.pop_first();
            self.history_truncated = true;
        }
    }

    fn snapshot(&self) -> SlotContinuityUsage {
        let mut usage = SlotContinuityUsage {
            first_processed_slot: self.first_processed,
            last_finalized_slot: self
                .slots
                .iter()
                .rev()
                .find_map(|(&slot, e)| e.finalized.then_some(slot)),
            processed_slots_observed: self.slots.values().filter(|e| e.processed).count(),
            finalized_slots_observed: self.slots.values().filter(|e| e.finalized).count(),
            history_truncated: self.history_truncated,
            ..Default::default()
        };
        let (Some(first), Some(last)) = (self.first_processed, usage.last_finalized_slot) else {
            return usage;
        };
        if last < first {
            return usage;
        }

        let mut missing_parents = BTreeSet::new();
        let mut finalized_notices_in_range = 0;
        for (&slot, evidence) in self.slots.range(first..=last).filter(|(_, e)| e.finalized) {
            finalized_notices_in_range += 1;
            if evidence.conflicting_parent {
                usage.conflicting_finalized_parents += 1;
            } else if let Some(parent) = evidence.finalized_parent {
                if parent >= first && self.slots.get(&parent).is_none_or(|e| !e.finalized) {
                    missing_parents.insert(parent);
                }
            } else if slot > first {
                usage.unknown_finalized_parents += 1;
            }
        }
        usage.missing_finalized_parent_notices = missing_parents.len();

        let mut slot = last;
        loop {
            let evidence = self.slots.get(&slot);
            usage.canonical_slots_checked += 1;
            if evidence.is_none_or(|e| !e.processed) {
                usage.known_canonical_slots_missing_processed += 1;
            }
            let Some(evidence) = evidence.filter(|e| e.finalized && !e.conflicting_parent) else {
                break;
            };
            let parent = evidence.finalized_parent;
            if slot == first || parent.is_some_and(|parent| parent < first) {
                let off_chain = finalized_notices_in_range - usage.canonical_slots_checked;
                usage.off_chain_finalized_slots = Some(off_chain);
                usage.canonical_chain_complete = !self.history_truncated
                    && usage.canonical_slots_checked > 1
                    && usage.missing_finalized_parent_notices == 0
                    && usage.unknown_finalized_parents == 0
                    && usage.conflicting_finalized_parents == 0
                    && off_chain == 0;
                break;
            }
            let Some(parent) = parent else { break };
            slot = parent;
        }
        usage
    }
}

pub enum StreamEvent {
    Account {
        address: Pubkey,
        slot: u64,
        write_version: u64,
        account: Option<Account>,
        signature: Option<[u8; 64]>,
        bank_id: Option<u64>,
        is_startup: bool,
        received_at: Instant,
    },
    Slot {
        slot: u64,
        parent: Option<u64>,
        status: SlotStatus,
        bank_id: Option<u64>,
        received_at: Instant,
    },
    /// Silence is observed locally. The SDK can be reconnecting and replaying.
    Stalled {
        last_seen_slot: Option<u64>,
        received_at: Instant,
    },
    /// The provider emitted a slot with the new subscription's filter label.
    WatchApplied {
        addresses: Arc<[Pubkey]>,
        observed_through: u64,
    },
}

#[derive(Default)]
struct ExactSubscription {
    addresses: Vec<Pubkey>,
}

impl ExactSubscription {
    fn new(addresses: &[Pubkey]) -> Self {
        Self {
            addresses: Self::canonical(addresses),
        }
    }

    fn canonical(addresses: &[Pubkey]) -> Vec<Pubkey> {
        let mut keys = addresses.to_vec();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    fn request(&self) -> SubscribeRequest {
        let mut accounts = HashMap::new();
        // An empty account filter is a wildcard in Yellowstone. Omit it.
        if !self.addresses.is_empty() {
            accounts.insert(
                ACCOUNT_FILTER.into(),
                SubscribeRequestFilterAccounts {
                    account: self.addresses.iter().map(ToString::to_string).collect(),
                    ..Default::default()
                },
            );
        }
        SubscribeRequest {
            accounts,
            slots: HashMap::from([(
                SLOT_FILTER.into(),
                SubscribeRequestFilterSlots {
                    filter_by_commitment: Some(false),
                    interslot_updates: Some(true),
                },
            )]),
            commitment: Some(CommitmentLevel::Processed as i32),
            ..Default::default()
        }
    }

    fn replace(&mut self, addresses: &[Pubkey]) -> Option<SubscribeRequest> {
        let next = Self::canonical(addresses);
        if self.addresses == next {
            return None;
        }
        self.addresses = next;
        Some(self.request())
    }

    fn contains(&self, address: &Pubkey) -> bool {
        self.addresses.binary_search(address).is_ok()
    }
}

pub(crate) fn validate_config(config: &StreamConfig) -> Result<(), NetworkError> {
    let endpoint = Url::parse(&config.endpoint)
        .map_err(|_| NetworkError::Config("invalid gRPC endpoint URL"))?;
    if endpoint.scheme() != "https"
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(NetworkError::Config(
            "gRPC endpoint must use HTTPS without embedded credentials or query",
        ));
    }
    if config.api_key.is_empty() || !config.api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(NetworkError::Config(
            "gRPC token must be nonempty visible ASCII",
        ));
    }
    Ok(())
}

pub async fn run(
    config: StreamConfig,
    watch: watch::Receiver<Arc<[Pubkey]>>,
    events: mpsc::Sender<StreamEvent>,
) -> Result<(), NetworkError> {
    run_metered(config, watch, events, Arc::default()).await
}

pub async fn run_metered(
    config: StreamConfig,
    watch: watch::Receiver<Arc<[Pubkey]>>,
    events: mpsc::Sender<StreamEvent>,
    metrics: Arc<StreamMetrics>,
) -> Result<(), NetworkError> {
    validate_config(&config)?;
    match config.provider {
        StreamProvider::Helius => run_subscription(config, watch, events, metrics).await,
        StreamProvider::Triton => run_triton(config, watch, events, metrics, None, None).await,
    }
}

/// One managed connection. Its owner refreshes the entire baseline before reconnecting.
pub(crate) async fn run_seeded(
    config: StreamConfig,
    watch: watch::Receiver<Arc<[Pubkey]>>,
    events: mpsc::Sender<StreamEvent>,
    metrics: Arc<StreamMetrics>,
    from_slot: u64,
    on_overflow: Option<OverflowHook>,
) -> Result<(), NetworkError> {
    validate_config(&config)?;
    run_triton(config, watch, events, metrics, Some(from_slot), on_overflow).await
}

pub(crate) type OverflowHook = Arc<dyn Fn(&'static str) + Send + Sync>;

async fn forward_triton_event(
    sender: &mpsc::Sender<StreamEvent>,
    event: StreamEvent,
    on_overflow: Option<&OverflowHook>,
) -> bool {
    match sender.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(event)) => {
            if let Some(notify) = on_overflow {
                notify("market_grpc_events");
            }
            sender.send(event).await.is_ok()
        }
    }
}

async fn run_subscription(
    config: StreamConfig,
    mut watch: watch::Receiver<Arc<[Pubkey]>>,
    events: mpsc::Sender<StreamEvent>,
    metrics: Arc<StreamMetrics>,
) -> Result<(), NetworkError> {
    let mut keys = ExactSubscription::new(&watch.borrow_and_update());
    let channel_options = ChannelOptions::default().with_zstd_compression();
    let sdk_config = LaserstreamConfig::new(config.endpoint, config.api_key)
        .with_channel_options(channel_options)
        .with_replay(true);
    // The SDK handles rejoining and rewinds a processed subscription on reconnect.
    // It persists the most recent full replacement for both live and replay use.
    let (stream, handle) = subscribe(sdk_config, keys.request());
    tokio::pin!(stream);

    let idle = sleep(STALL_AFTER);
    tokio::pin!(idle);
    let mut stalled = false;
    let mut last_seen_slot: Option<u64> = None;
    loop {
        tokio::select! {
            _ = events.closed() => return Ok(()),
            changed = watch.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let replacement = keys.replace(&watch.borrow_and_update());
                if let Some(request) = replacement {
                    // This writes to the existing bidirectional SDK stream.
                    handle.write(request).await.map_err(stream_error)?;
                }
            },
            result = stream.next() => {
                let received_at = Instant::now();
                let update = result
                    .ok_or(NetworkError::Stream("subscription ended"))?
                    .map_err(stream_error)?;
                metrics.record(&update);
                let Some(event) = decode(update, &keys, received_at)? else { continue };
                match &event {
                    StreamEvent::Slot { slot, parent, status, .. } => {
                        metrics.record_slot(*slot, *parent, *status);
                        last_seen_slot = Some(last_seen_slot.map_or(*slot, |last| last.max(*slot)));
                    },
                    StreamEvent::Account { slot, .. } => {
                        last_seen_slot = Some(last_seen_slot.map_or(*slot, |last| last.max(*slot)));
                    },
                    StreamEvent::Stalled { .. } | StreamEvent::WatchApplied { .. } => {}
                }
                stalled = false;
                idle.as_mut().reset(TokioInstant::now() + STALL_AFTER);
                // The bounded channel propagates backpressure without silently losing writes.
                if events.send(event).await.is_err() {
                    return Ok(());
                }
            },
            _ = &mut idle, if !stalled => {
                stalled = true;
                metrics.stalls.fetch_add(1, Ordering::Relaxed);
                if events.send(StreamEvent::Stalled {
                    last_seen_slot,
                    received_at: Instant::now(),
                }).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

struct CountedChannel {
    inner: Channel,
    metrics: Arc<StreamMetrics>,
}

impl Service<http::Request<TonicBody>> for CountedChannel {
    type Response = http::Response<TonicBody>;
    type Error = tonic::transport::Error;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<TonicBody>) -> Self::Future {
        let response = self.inner.call(request);
        let metrics = self.metrics.clone();
        Box::pin(async move {
            let response = response.await?;
            if response
                .headers()
                .get("grpc-encoding")
                .is_some_and(|encoding| encoding == "zstd")
            {
                metrics
                    .received_zstd_encoding
                    .store(true, Ordering::Relaxed);
            }
            Ok(response.map(|inner| TonicBody::new(CountedBody { inner, metrics })))
        })
    }
}

struct CountedBody {
    inner: TonicBody,
    metrics: Arc<StreamMetrics>,
}

impl Body for CountedBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        let next = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &next
            && let Some(data) = frame.data_ref()
        {
            self.metrics
                .received_grpc_body_bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        next
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

async fn triton_subscribe(
    endpoint: Endpoint,
    token: MetadataValue<Ascii>,
    first: SubscribeRequest,
    metrics: Arc<StreamMetrics>,
) -> Result<(mpsc::Sender<SubscribeRequest>, Streaming<SubscribeUpdate>), Status> {
    let channel = endpoint
        .connect()
        .await
        .map_err(|_| Status::unavailable("connection failed"))?;
    let channel = CountedChannel {
        inner: channel,
        metrics,
    };
    let mut client = GeyserClient::new(channel)
        .max_decoding_message_size(16 * 1024 * 1024)
        .send_compressed(CompressionEncoding::Zstd)
        .accept_compressed(CompressionEncoding::Zstd);
    let (writer, pending) = mpsc::channel(8);
    writer
        .try_send(first)
        .map_err(|_| Status::internal("initial subscription queue unavailable"))?;
    let messages = futures_util::stream::unfold(pending, |mut pending| async move {
        pending.recv().await.map(|request| (request, pending))
    });
    let mut request = Request::new(messages);
    request.metadata_mut().insert("x-token", token);
    let response = client.subscribe(request).await?;
    Ok((writer, response.into_inner()))
}

async fn triton_stalled(
    already_reported: &mut bool,
    last_seen_slot: Option<u64>,
    events: &mpsc::Sender<StreamEvent>,
    metrics: &StreamMetrics,
) -> bool {
    if *already_reported {
        return true;
    }
    *already_reported = true;
    metrics.stalls.fetch_add(1, Ordering::Relaxed);
    events
        .send(StreamEvent::Stalled {
            last_seen_slot,
            received_at: Instant::now(),
        })
        .await
        .is_ok()
}

async fn run_triton(
    config: StreamConfig,
    mut watch: watch::Receiver<Arc<[Pubkey]>>,
    events: mpsc::Sender<StreamEvent>,
    metrics: Arc<StreamMetrics>,
    from_slot: Option<u64>,
    on_overflow: Option<OverflowHook>,
) -> Result<(), NetworkError> {
    metrics
        .triton
        .store(config.provider == StreamProvider::Triton, Ordering::Relaxed);
    let mut token: MetadataValue<Ascii> = config
        .api_key
        .parse()
        .map_err(|_| NetworkError::Config("invalid Triton x-token format"))?;
    token.set_sensitive(true);
    let mut endpoint = Endpoint::from_shared(config.endpoint)
        .map_err(|_| NetworkError::Config("invalid Triton endpoint URL"))?
        .connect_timeout(TRITON_CONNECT_TIMEOUT)
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(5))
        .keep_alive_while_idle(true)
        .http2_adaptive_window(true)
        .tcp_nodelay(true);
    if endpoint.uri().scheme_str() == Some("https") {
        endpoint = endpoint
            .tls_config(ClientTlsConfig::new().with_enabled_roots())
            .map_err(|_| NetworkError::Config("cannot configure Triton TLS"))?;
    }

    let mut replay_supported = true;
    let mut last_processed_slot: Option<u64> = None;
    let mut last_seen_slot: Option<u64> = None;
    let mut stalled = false;
    let mut failures = 0;
    let mut attempted = false;
    loop {
        if events.is_closed() || watch.has_changed().is_err() {
            return Ok(());
        }
        if attempted {
            metrics.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
        }
        attempted = true;
        let mut keys = ExactSubscription::new(&watch.borrow_and_update());
        let mut first = keys.request();
        if replay_supported {
            first.from_slot = from_slot.or_else(|| {
                last_processed_slot
                    .map(|slot| slot.saturating_sub(TRITON_REPLAY_REWIND_SLOTS).max(1))
            });
        }
        let requested_replay = first.from_slot.is_some();
        let connection = tokio::select! {
            _ = events.closed() => return Ok(()),
            connection = tokio::time::timeout(TRITON_CONNECT_TIMEOUT, triton_subscribe(endpoint.clone(), token.clone(), first, metrics.clone())) => connection,
        };
        let error = match connection {
            Ok(Ok((writer, mut stream))) => {
                let idle = sleep(STALL_AFTER);
                tokio::pin!(idle);
                let mut delivered = false;
                let mut revision = 0_u64;
                let mut pending_watch = None;
                let error = loop {
                    tokio::select! {
                        _ = events.closed() => return Ok(()),
                        changed = watch.changed() => {
                            if changed.is_err() {
                                return Ok(());
                            }
                            let next = watch.borrow_and_update().clone();
                            let replacement = keys.replace(&next);
                            if let Some(mut request) = replacement.or_else(|| from_slot.map(|_| keys.request())) {
                                if from_slot.is_some() {
                                    revision += 1;
                                    let label = format!("{SLOT_FILTER}_{revision}");
                                    if let Some(filter) = request.slots.remove(SLOT_FILTER) {
                                        request.slots.insert(label.clone(), filter);
                                    }
                                    pending_watch = Some((label, next));
                                }
                                if let Err(error) = writer.try_send(request) {
                                    if matches!(error, mpsc::error::TrySendError::Full(_)) && let Some(notify) = &on_overflow {
                                        notify("triton_subscription_requests");
                                    }
                                    break Status::unavailable("filter write unavailable");
                                }
                            }
                        }
                        update = stream.message() => {
                            let update = match update {
                                Ok(Some(update)) => update,
                                Ok(None) => break Status::unavailable("subscription ended"),
                                Err(error) => break error,
                            };
                            let received_at = Instant::now();
                            if matches!(update.update_oneof, Some(UpdateOneof::Ping(_))) {
                                let pong = SubscribeRequest { ping: Some(SubscribeRequestPing { id: 1 }), ..Default::default() };
                                if let Err(error) = writer.try_send(pong) {
                                    if matches!(error, mpsc::error::TrySendError::Full(_)) && let Some(notify) = &on_overflow {
                                        notify("triton_subscription_requests");
                                    }
                                    break Status::unavailable("ping reply unavailable");
                                }
                                continue;
                            }
                            if matches!(update.update_oneof, Some(UpdateOneof::Pong(_))) {
                                continue;
                            }
                            metrics.record(&update);
                            let watch_applied = pending_watch.as_ref().is_some_and(|(label, _)| update.filters.contains(label));
                            let Some(event) = decode(update, &keys, received_at)? else { continue };
                            let slot = match &event {
                                StreamEvent::Slot { slot, parent, status, .. } => {
                                    metrics.record_slot(*slot, *parent, *status);
                                    if *status == SlotStatus::SlotProcessed {
                                        last_processed_slot = Some(last_processed_slot.map_or(*slot, |last| last.max(*slot)));
                                    }
                                    *slot
                                }
                                StreamEvent::Account { slot, .. } => *slot,
                                StreamEvent::Stalled { .. } | StreamEvent::WatchApplied { .. } => unreachable!("decoded stream event is not a control event"),
                            };
                            last_seen_slot = Some(last_seen_slot.map_or(slot, |last| last.max(slot)));
                            if watch_applied && let Some((_, addresses)) = pending_watch.take() {
                                let applied = StreamEvent::WatchApplied {
                                    addresses,
                                    observed_through: last_seen_slot.unwrap_or(slot),
                                };
                                if !forward_triton_event(&events, applied, on_overflow.as_ref()).await { return Ok(()); }
                            }
                            delivered = true;
                            stalled = false;
                            idle.as_mut().reset(TokioInstant::now() + STALL_AFTER);
                            if !forward_triton_event(&events, event, on_overflow.as_ref()).await {
                                return Ok(());
                            }
                        }
                        _ = &mut idle => break Status::deadline_exceeded("subscription inactive"),
                    }
                };
                if delivered {
                    failures = 0;
                }
                error
            }
            Ok(Err(error)) => error,
            Err(_) => Status::deadline_exceeded("subscription handshake timed out"),
        };

        // Yellowstone's replay request can exceed retention or be unsupported.
        // Rejoin live explicitly and count this rather than implying continuity.
        let unsupported_replay =
            error.code() == Code::Internal && error.message() == "from_slot is not supported";
        if from_slot.is_some() {
            if matches!(error.code(), Code::OutOfRange | Code::InvalidArgument)
                || unsupported_replay
            {
                metrics.replay_fallbacks.fetch_add(1, Ordering::Relaxed);
                return Err(NetworkError::Stream(
                    "seeded account stream requires available slot replay",
                ));
            }
            if let Some(reason) = triton_terminal_error(error.code()) {
                return Err(NetworkError::Stream(reason));
            }
            triton_stalled(&mut stalled, last_seen_slot, &events, &metrics).await;
            return Ok(());
        }
        if requested_replay && (error.code() == Code::OutOfRange || unsupported_replay) {
            last_processed_slot = None;
            replay_supported = !unsupported_replay;
            metrics.replay_fallbacks.fetch_add(1, Ordering::Relaxed);
        } else if let Some(reason) = triton_terminal_error(error.code()) {
            return Err(NetworkError::Stream(reason));
        }
        failures += 1;
        if failures >= TRITON_MAX_CONSECUTIVE_FAILURES {
            return Err(NetworkError::Stream("Triton reconnect attempts exhausted"));
        }
        if !triton_stalled(&mut stalled, last_seen_slot, &events, &metrics).await {
            return Ok(());
        }
        tokio::select! {
            _ = events.closed() => return Ok(()),
            _ = sleep(TRITON_RETRY_DELAY) => {}
        }
    }
}

fn triton_terminal_error(code: Code) -> Option<&'static str> {
    match code {
        Code::Unauthenticated | Code::PermissionDenied => {
            Some("Triton authentication or access denied")
        }
        Code::Unimplemented => Some("Triton connection does not implement Yellowstone Subscribe"),
        Code::InvalidArgument | Code::OutOfRange | Code::FailedPrecondition => {
            Some("Triton rejected the subscription parameters")
        }
        _ => None,
    }
}

fn stream_error(error: LaserstreamError) -> NetworkError {
    let message = match error {
        LaserstreamError::InvalidApiKeyFormat => "invalid API key format",
        LaserstreamError::MaxReconnectAttempts(_) => "reconnect attempts exhausted",
        LaserstreamError::SubscriptionSendError(_) | LaserstreamError::ConnectionError(_) => {
            "subscription update channel closed"
        }
        LaserstreamError::Status(_) => "server ended the subscription",
        _ => "subscription transport failed",
    };
    NetworkError::Stream(message)
}

fn decode(
    update: SubscribeUpdate,
    keys: &ExactSubscription,
    received_at: Instant,
) -> Result<Option<StreamEvent>, NetworkError> {
    match update.update_oneof {
        Some(UpdateOneof::Account(message)) => {
            let raw = message
                .account
                .ok_or(NetworkError::Stream("account update has no data"))?;
            let address = pubkey(&raw.pubkey)?;
            // A just-replaced filter can still have frames buffered in-flight.
            if !keys.contains(&address) {
                return Ok(None);
            }
            let owner = pubkey(&raw.owner)?;
            let signature = raw
                .txn_signature
                .map(|bytes| {
                    bytes.try_into().map_err(|_| {
                        NetworkError::Stream("invalid account update signature length")
                    })
                })
                .transpose()?;
            let account = if raw.lamports == 0 {
                None
            } else {
                Some(Account::new(owner, raw.data, raw.lamports, raw.executable))
            };
            Ok(Some(StreamEvent::Account {
                address,
                slot: message.slot,
                write_version: raw.write_version,
                account,
                signature,
                bank_id: message.bank_id,
                is_startup: message.is_startup,
                received_at,
            }))
        }
        Some(UpdateOneof::Slot(message)) => {
            let status = SlotStatus::try_from(message.status)
                .map_err(|_| NetworkError::Stream("unknown slot status"))?;
            Ok(Some(StreamEvent::Slot {
                slot: message.slot,
                parent: message.parent,
                status,
                bank_id: message.bank_id,
                received_at,
            }))
        }
        _ => Ok(None),
    }
}

fn pubkey(bytes: &[u8]) -> Result<Pubkey, NetworkError> {
    let array = bytes
        .try_into()
        .map_err(|_| NetworkError::Stream("invalid account address length"))?;
    Ok(Pubkey::new_from_array(array))
}
